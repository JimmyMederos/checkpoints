//! APFS directory snapshots witnessed across enumeration. A local
//! namespace operation invalidates the changed directory's snapshot.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::sync::{Arc, Mutex, RwLock};

use checkpoint_format::CheckpointError;
use checkpoint_fs::apfs::ApfsNamePolicy;
use checkpoint_fs::backend::{DirHandle, StatFacts};
use checkpoint_fs::{EntryKind, PlatformDir, PlatformRootedDir};

use crate::apfs::{join, unproven, Names};

use super::{index_directory, LIST_BUDGET};

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
pub(super) struct Siblings {
    directories: Mutex<BTreeMap<String, Arc<Mutex<Option<Snapshot>>>>>,
    // A missing parent can require mkdirs at several levels. Keep that
    // single operation apart from publications in any of those directories.
    pub(super) mkdirs: RwLock<()>,
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    scans: Arc<AtomicUsize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DirectoryStamp {
    facts: StatFacts,
    len: u64,
}

struct Snapshot {
    stamp: DirectoryStamp,
    names: Names,
}

pub(super) struct LockedDirectory<'a> {
    path: &'a str,
    snapshot: &'a mut Option<Snapshot>,
}

fn open_parent(root: &PlatformRootedDir, parent: &str) -> Result<PlatformDir, CheckpointError> {
    // Reopen through the held root so a rebound parent cannot reuse an
    // old snapshot. Stat and list the same directory handle.
    let mut dir = root.walk_root()?;
    let mut prefix = String::new();
    for part in parent.split('/').filter(|_| !parent.is_empty()) {
        prefix = join(&prefix, part);
        dir = root
            .walk_open_dir(&dir, part, &prefix)?
            .ok_or_else(|| unproven(&prefix))?;
    }
    Ok(dir)
}

fn stamp(dir: &PlatformDir, parent: &str) -> Result<DirectoryStamp, CheckpointError> {
    let meta = dir
        .symlink_metadata(OsStr::new("."))
        .map_err(|e| checkpoint_fs::error::io(e, "metadata", parent))?;
    if meta.kind != EntryKind::Dir {
        return Err(unproven(parent));
    }
    let facts = meta
        .facts
        .filter(|facts| facts.device.is_some() && facts.inode.is_some() && facts.ctime_ns.is_some())
        .ok_or_else(|| unproven(parent))?;
    Ok(DirectoryStamp {
        facts,
        len: meta.len,
    })
}

fn is_listed(
    names: &Names,
    policy: ApfsNamePolicy,
    parent: &str,
    name: &str,
) -> Result<bool, CheckpointError> {
    match names.find(policy, name) {
        Ok(None) => Ok(false),
        Ok(Some(listed)) if listed == name => Ok(true),
        _ => Err(unproven(&join(parent, name))),
    }
}

impl Siblings {
    pub(super) fn with_directory<T>(
        &self,
        parent: &str,
        work: impl FnOnce(&mut LockedDirectory<'_>) -> Result<T, CheckpointError>,
    ) -> Result<T, CheckpointError> {
        let directory = {
            let mut directories = self.directories.lock().map_err(|_| unproven(parent))?;
            directories
                .get(parent)
                .cloned()
                .unwrap_or_else(|| directories.entry(parent.to_string()).or_default().clone())
        };
        let mut snapshot = directory.lock().map_err(|_| unproven(parent))?;
        work(&mut LockedDirectory {
            path: parent,
            snapshot: &mut snapshot,
        })
    }

    pub(super) fn is_listed(
        &self,
        root: &PlatformRootedDir,
        policy: ApfsNamePolicy,
        parent: &str,
        name: &str,
        held: Option<&mut LockedDirectory<'_>>,
    ) -> Result<bool, CheckpointError> {
        let check = |directory: &mut LockedDirectory<'_>| {
            let dir = open_parent(root, parent)?;
            self.is_listed_at(directory, root, &dir, policy, name, None)
        };
        if let Some(held) = held.filter(|dir| dir.path == parent) {
            return check(held);
        }
        self.with_directory(parent, check)
    }

    pub(super) fn is_listed_at(
        &self,
        locked: &mut LockedDirectory<'_>,
        root: &PlatformRootedDir,
        dir: &PlatformDir,
        policy: ApfsNamePolicy,
        name: &str,
        staging: Option<&str>,
    ) -> Result<bool, CheckpointError> {
        let parent = locked.path;
        let before = stamp(dir, parent)?;
        if let Some(snapshot) = locked.snapshot.as_ref().filter(|_| staging.is_none()) {
            if snapshot.stamp == before {
                let listed = is_listed(&snapshot.names, policy, parent, name)?;
                if stamp(dir, parent)? == before {
                    return Ok(listed);
                }
                *locked.snapshot = None;
                return Err(unproven(&join(parent, name)));
            }
        }
        *locked.snapshot = None;
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        self.scans.fetch_add(1, Ordering::Relaxed);
        let mut listing = root.walk_list(dir, parent, LIST_BUDGET)?;
        if let Some(staging) = staging {
            listing.retain(|entry| entry.name != staging);
        }
        let names = index_directory(listing, policy);
        let listed = is_listed(&names, policy, parent, name);
        checkpoint_format::seam::pause_point("restore:apfs-siblings-listed");
        if stamp(dir, parent)? != before {
            return Err(unproven(&join(parent, name)));
        }
        if staging.is_none() {
            *locked.snapshot = Some(Snapshot {
                stamp: before,
                names,
            });
        }
        listed
    }

    pub(super) fn ensure_dir_all(
        &self,
        root: &PlatformRootedDir,
        policy: ApfsNamePolicy,
        rel: &str,
    ) -> Result<(), CheckpointError> {
        let _mkdirs = self.mkdirs.write().map_err(|_| unproven(rel))?;
        root.ensure_dir_all_with(
            rel,
            |dir, path| {
                let (name, parents) = path.split_last().expect("mkdir has a child name");
                self.with_directory(&parents.join("/"), |locked| {
                    let listed = self.is_listed_at(locked, root, dir, policy, name, None);
                    // mkdir can lose a race after the check. Discard the
                    // snapshot whether this process or its competitor creates it.
                    locked.invalidate();
                    listed.map(drop)
                })
            },
            |_, path| {
                let (_, parents) = path.split_last().expect("mkdir has a child name");
                self.invalidate(&parents.join("/"));
            },
        )
    }

    pub(super) fn invalidate(&self, parent: &str) {
        let _ = self.with_directory(parent, |locked| {
            locked.invalidate();
            Ok(())
        });
    }

    pub(super) fn forget_subtree(&self, path: &str) {
        if let Ok(mut directories) = self.directories.lock() {
            directories.remove(path);
            let prefix = format!("{path}/");
            let descendants: Vec<_> = directories
                .range(prefix.clone()..)
                .take_while(|(rel, _)| rel.starts_with(&prefix))
                .map(|(rel, _)| rel.clone())
                .collect();
            for rel in descendants {
                directories.remove(&rel);
            }
        }
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn with_scan_counter(mut self, scans: Arc<AtomicUsize>) -> Self {
        self.scans = scans;
        self
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn scans(&self) -> usize {
        self.scans.load(Ordering::Relaxed)
    }
}

impl LockedDirectory<'_> {
    pub(super) fn invalidate(&mut self) {
        *self.snapshot = None;
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::super::{Bindings, EffectPaths, Target};
    use super::*;
    use crate::engine::{DestinationCheckPoint, MaterializeEffect};

    #[test]
    fn failed_staged_write_leaves_no_filtered_snapshot_for_a_sibling() {
        let tree =
            std::env::temp_dir().join(format!("ckpt-apfs-failed-staging-{}", std::process::id()));
        std::fs::create_dir(&tree).unwrap();
        let _tree_guard = checkpoint_testdir::TestDir::adopt(&tree);
        let root = PlatformRootedDir::open(&tree).unwrap();
        let dir = root.walk_root().unwrap();
        let policy = ApfsNamePolicy::CONSERVATIVE;
        let staging = "staged-file";
        let bindings = Bindings {
            policy,
            writes: [(
                "wanted".into(),
                Target {
                    path: "wanted".into(),
                    components: Vec::new(),
                    existing_leaf: None,
                    vacant: Some("wanted".into()),
                },
            )]
            .into(),
            deletes: Default::default(),
        };
        let effects = EffectPaths::new(&root, Some(&bindings));
        let siblings = effects.siblings.as_ref().unwrap();
        let effect = MaterializeEffect::PublishFile {
            path: "wanted".into(),
            hash: None,
            claimed_size: None,
            claimed_mode: None,
        };
        let result = effects.apply_write("wanted", &effect, |check| {
            let check = check.unwrap();
            std::fs::write(tree.join(staging), b"staged bytes").unwrap();
            check(DestinationCheckPoint::Staging(
                &dir,
                staging,
                checkpoint_fs::WriteStagingPhase::Created,
            ))?;
            check(DestinationCheckPoint::Staging(
                &dir,
                staging,
                checkpoint_fs::WriteStagingPhase::BeforeReplace,
            ))?;
            Err(unproven("simulated failure that keeps the staging file"))
        });
        assert!(result.is_err());
        assert!(siblings
            .is_listed(&root, policy, "", staging, None)
            .unwrap());

        // Neither reading from nor writing to the cache is valid for a
        // filtered listing, even with a stamp that has not changed.
        siblings
            .with_directory("", |held| {
                assert!(!siblings.is_listed_at(
                    held,
                    &root,
                    &dir,
                    policy,
                    staging,
                    Some(staging)
                )?);
                assert!(held.snapshot.is_none());
                Ok(())
            })
            .unwrap();
        std::fs::remove_dir_all(tree).unwrap();
    }

    #[test]
    fn forgetting_a_husk_drops_only_its_subtree() {
        let siblings = Siblings::default();
        for path in ["", "docs", "docs/child", "docs/child/nested", "docs-old"] {
            siblings.with_directory(path, |_| Ok(())).unwrap();
        }
        siblings.forget_subtree("docs");
        let directories = siblings.directories.lock().unwrap();
        let paths: Vec<_> = directories.keys().map(String::as_str).collect();
        assert_eq!(paths, ["", "docs-old"]);
    }
}

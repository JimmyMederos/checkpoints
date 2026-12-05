//! Bind a conservative comparison to the names the live filesystem opens.
//! Keep the manifest spelling for reporting and the listed spelling for I/O.

mod siblings;

use std::collections::{HashMap, HashSet};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::apfs::ApfsNamePolicy;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind, PlatformRootedDir};

use super::RestorePlan;
use crate::apfs::{collision, join, unproven, validate_path, validate_paths, Names, ObservedPaths};
use crate::LiveTreeAuthority;
use siblings::{LockedDirectory, Siblings};

const LIST_BUDGET: ByteBudget = ByteBudget::custom("dir-entries", 1024 * 1024);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    birth: Option<i128>,
    kind: EntryKind,
}

fn identity(root: &PlatformRootedDir, path: &str) -> Result<Option<Identity>, CheckpointError> {
    let Some(meta) = root.metadata(path)? else {
        return Ok(None);
    };
    let facts = meta.facts.ok_or_else(|| unproven(path))?;
    Ok(Some(Identity {
        device: facts.device.ok_or_else(|| unproven(path))?,
        inode: facts.inode.ok_or_else(|| unproven(path))?,
        birth: facts.birth_ns,
        kind: meta.kind,
    }))
}

fn list(
    root: &PlatformRootedDir,
    parent: &str,
    policy: ApfsNamePolicy,
) -> Result<Names, CheckpointError> {
    let listing = if parent.is_empty() {
        root.walk_list(&root.walk_root()?, ".", LIST_BUDGET)?
    } else {
        root.read_dir_bounded(parent, LIST_BUDGET)?
            .ok_or_else(|| unproven(parent))?
    };
    Ok(index_directory(listing, policy))
}

fn index_directory(listing: Vec<DirEntryInfo>, policy: ApfsNamePolicy) -> Names {
    let mut names = Names::default();
    for item in listing {
        // This comparison never invents a UTF-8 spelling for an undecodable
        // name. If a valid request nevertheless opens it, lookup and listing
        // below disagree and the binding is refused.
        if let Some(name) = item.name.to_str() {
            names.insert(policy, name);
        }
    }
    names
}

#[derive(Debug, PartialEq, Eq)]
struct ComponentBinding {
    alias: Option<String>,
    listed: String,
    identity: Identity,
}

#[derive(Debug, PartialEq, Eq)]
struct Target {
    path: String,
    components: Vec<ComponentBinding>,
    existing_leaf: Option<Identity>,
    /// First prefix that may be created in the write pass.
    vacant: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Bindings {
    policy: ApfsNamePolicy,
    writes: HashMap<String, Target>,
    deletes: HashMap<String, Target>,
}

struct Probe<'a> {
    authority: &'a LiveTreeAuthority,
    plan: &'a RestorePlan,
    policy: ApfsNamePolicy,
    directories: HashMap<String, Names>,
}

impl Probe<'_> {
    fn check_boundary(&self, path: &str, write: bool) -> Result<(), CheckpointError> {
        let root = self.authority.root_real();
        let check = if write {
            crate::resolve::write_boundary_for
        } else {
            crate::resolve::boundary_for
        };
        let boundary = check(
            &root.join(path),
            root,
            self.plan.store_root_real.as_deref(),
            &self.plan.floor_paths,
            self.authority.name_semantics(),
            Some(self.policy),
            &|_| false,
        );
        if let Some(boundary) = boundary {
            let (code, action) = if write {
                ("restore/write-boundary-escape", "write")
            } else {
                ("restore/boundary-escape", "unlink")
            };
            return Err(super::refuse(
                code,
                format!("refusing to {action} {path}: it resolves inside a protected boundary ({boundary})"),
                JsonObject::from([("path", JsonValue::from(path))]),
            ));
        }
        Ok(())
    }

    fn dest(
        &mut self,
        path: &str,
        write: bool,
        doomed: &HashSet<&str>,
    ) -> Result<Target, CheckpointError> {
        self.check_boundary(path, write)?;
        let root = self.authority.rooted();
        let mut parent = String::new();
        let mut parts = path.split('/').peekable();
        let mut components = Vec::new();
        let mut vacant = None;
        let mut existing_leaf = None;
        while let Some(name) = parts.next() {
            if !self.directories.contains_key(&parent) {
                let names = list(root, &parent, self.policy)?;
                self.directories.insert(parent.clone(), names);
            }
            let requested = join(&parent, name);
            let native = identity(root, &requested)?;
            let listed = self.directories[&parent]
                .find(self.policy, name)
                .map_err(|()| unproven(&requested))?;
            let Some(listed) = listed else {
                if native.is_some() {
                    return Err(unproven(&requested));
                }
                vacant = Some(requested.clone());
                parent = requested;
                break;
            };
            let listed = join(&parent, listed);
            let Some(witness) = native else {
                return Err(unproven(&requested));
            };
            if requested != listed && identity(root, &listed)? != Some(witness) {
                return Err(unproven(&requested));
            }
            let before_leaf = parts.peek().is_some();
            if !before_leaf {
                existing_leaf = Some(witness);
            }
            if before_leaf && witness.kind != EntryKind::Dir {
                // The ordinary structural preflight decides whether this
                // blocker is permitted. A scheduled delete consumes its
                // binding before the write pass creates a new directory.
                if write && doomed.contains(listed.as_str()) {
                    vacant = Some(listed.clone());
                } else {
                    components.push(ComponentBinding {
                        alias: (requested != listed).then_some(requested),
                        listed: listed.clone(),
                        identity: witness,
                    });
                }
                parent = listed;
                break;
            }
            components.push(ComponentBinding {
                alias: (requested != listed).then_some(requested),
                listed: listed.clone(),
                identity: witness,
            });
            parent = listed;
        }
        for part in parts {
            parent = join(&parent, part);
        }
        self.check_boundary(&parent, write)?;
        if write {
            validate_path(self.policy, &parent)?;
        }
        Ok(Target {
            path: parent,
            components,
            existing_leaf,
            vacant,
        })
    }
}

impl Bindings {
    pub(super) fn probe(
        authority: &LiveTreeAuthority,
        plan: &RestorePlan,
    ) -> Result<Option<Self>, CheckpointError> {
        let Some(policy) = authority.apfs_names() else {
            return Ok(None);
        };
        let writes = || {
            plan.entries
                .iter()
                .map(|entry| entry.path())
                .filter(|path| !plan.skips_write(path))
        };
        validate_paths(policy, writes())?;
        validate_paths(policy, plan.delete_paths.iter().map(String::as_str))?;
        let mut probe = Probe {
            authority,
            plan,
            policy,
            directories: HashMap::new(),
        };
        let mut deletes = HashMap::new();
        let empty = HashSet::new();
        for path in &plan.delete_paths {
            deletes.insert(path.clone(), probe.dest(path, false, &empty)?);
        }
        let doomed: HashSet<_> = deletes
            .values()
            .map(|target| target.path.as_str())
            .collect();
        let delete_names = ObservedPaths::new(policy, doomed.iter().copied());
        let mut bound_writes = HashMap::new();
        for path in writes() {
            let target = probe.dest(path, true, &doomed)?;
            if let Some(deleted) = delete_names.find(&target.path)? {
                if doomed.contains(deleted.as_str()) {
                    return Err(collision(path, &deleted));
                }
            }
            bound_writes.insert(path.to_string(), target);
        }
        Ok(Some(Self {
            policy,
            writes: bound_writes,
            deletes,
        }))
    }

    /// Listed spelling from admission, usable even after the leaf is gone.
    pub(super) fn delete_spelling<'a>(&'a self, path: &'a str) -> &'a str {
        self.deletes
            .get(path)
            .map_or(path, |target| target.path.as_str())
    }

    /// Existing files and links exposed to the write and delete passes.
    pub(super) fn required_rescue_paths(&self) -> Vec<&str> {
        let mut paths: Vec<_> = self
            .writes
            .values()
            .chain(self.deletes.values())
            .filter(|target| {
                target
                    .existing_leaf
                    .is_some_and(|leaf| matches!(leaf.kind, EntryKind::File | EntryKind::Symlink))
            })
            .map(|target| target.path.as_str())
            .collect();
        paths.sort_unstable();
        paths.dedup();
        paths
    }
}

/// Reusable sibling listings for one execution pass. Plan and rescue
/// witnesses stay separate from the listings used to recheck their names.
pub(super) struct EffectPaths<'a> {
    root: &'a PlatformRootedDir,
    bindings: Option<&'a Bindings>,
    siblings: Option<Siblings>,
}

impl<'a> EffectPaths<'a> {
    pub(super) fn new(root: &'a PlatformRootedDir, bindings: Option<&'a Bindings>) -> Self {
        #[cfg(target_os = "macos")]
        let siblings =
            (bindings.is_some() && root.apfs_name_policy().is_some()).then(Siblings::default);
        #[cfg(not(target_os = "macos"))]
        let siblings = None;
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        let siblings = SIBLING_SCAN_COUNTER.with(|counter| match counter.borrow().clone() {
            Some(counter) => Some(Siblings::counted(counter)),
            None => siblings,
        });
        Self {
            root,
            bindings,
            siblings,
        }
    }

    pub(super) fn path<'p>(
        &'p self,
        path: &'p str,
        write: bool,
    ) -> Result<&'p str, CheckpointError> {
        self.check_path(path, write, None).map(|(path, _)| path)
    }

    fn check_path<'p>(
        &'p self,
        path: &'p str,
        write: bool,
        mut held: Option<&mut LockedDirectory<'_>>,
    ) -> Result<(&'p str, Option<&'p str>), CheckpointError> {
        let Some(bindings) = self.bindings else {
            return Ok((path, None));
        };
        let root = self.root;
        let target = if write {
            bindings.writes.get(path)
        } else {
            bindings.deletes.get(path)
        }
        .ok_or_else(|| unproven(path))?;
        for binding in &target.components {
            let (parent, name) = binding
                .listed
                .rsplit_once('/')
                .unwrap_or(("", &binding.listed));
            if identity(root, &binding.listed)? != Some(binding.identity)
                || !self.is_listed(bindings.policy, parent, name, held.as_deref_mut())?
            {
                return Err(unproven(&binding.listed));
            }
            if let Some(alias) = &binding.alias {
                if identity(root, alias)? != Some(binding.identity) {
                    return Err(unproven(alias));
                }
            }
        }
        if let Some(vacant) = &target.vacant {
            // A previously absent part can now be a directory created by an
            // earlier write. Expect its exact spelling before descending.
            let start = vacant.len();
            for (end, _) in target
                .path
                .match_indices('/')
                .filter(|(at, _)| *at >= start)
                .chain(std::iter::once((target.path.len(), "")))
            {
                let prefix = &target.path[..end];
                let (parent, name) = prefix.rsplit_once('/').unwrap_or(("", prefix));
                let listed = self.is_listed(bindings.policy, parent, name, held.as_deref_mut())?;
                match (identity(root, prefix)?, listed) {
                    (None, false) => return Ok((&target.path, Some(prefix))),
                    (Some(found), true)
                        if write && end != target.path.len() && found.kind == EntryKind::Dir => {}
                    (Some(directory), false)
                        if write
                            && end != target.path.len()
                            && directory.kind == EntryKind::Dir
                            // Another writer in this run can create a shared
                            // parent between the listing and the lookup.
                            && self.is_listed(bindings.policy, parent, name, held.as_deref_mut())? =>
                        {}
                    _ => return Err(unproven(prefix)),
                }
            }
        }
        Ok((&target.path, None))
    }

    fn is_listed(
        &self,
        policy: ApfsNamePolicy,
        parent: &str,
        name: &str,
        held: Option<&mut LockedDirectory<'_>>,
    ) -> Result<bool, CheckpointError> {
        Siblings::is_listed(
            self.siblings.as_ref(),
            self.root,
            policy,
            parent,
            name,
            held,
        )
    }

    pub(super) fn prepare_write<'p>(
        &'p self,
        planned: &'p str,
        guard: impl FnOnce(&str) -> Result<(), CheckpointError>,
    ) -> Result<&'p str, CheckpointError> {
        let Some(siblings) = &self.siblings else {
            let path = self.path(planned, true)?;
            guard(path)?;
            return Ok(path);
        };
        {
            let _mkdirs = siblings.mkdirs.read().map_err(|_| unproven(planned))?;
            let (path, missing) = self.check_path(planned, true, None)?;
            if missing.is_none_or(|prefix| prefix == path) {
                guard(path)?;
                return Ok(path);
            }
        }
        let _mkdirs = siblings.mkdirs.write().map_err(|_| unproven(planned))?;
        let (path, _) = self.check_path(planned, true, None)?;
        // An ensure-dir can also open a concurrently created directory.
        // Let the changed stamp trigger a listing to prove its spelling.
        guard(path)?;
        Ok(path)
    }

    pub(super) fn publish(
        &self,
        planned: &str,
        destination: &str,
        effect: impl FnOnce(&str) -> Result<(), CheckpointError>,
    ) -> Result<(), CheckpointError> {
        let (Some(siblings), Some(bindings)) = (&self.siblings, self.bindings) else {
            return effect(destination);
        };
        let _mkdirs = siblings.mkdirs.read().map_err(|_| unproven(planned))?;
        let (parent, name) = destination.rsplit_once('/').unwrap_or(("", destination));
        // Keep same-parent publications and listings apart so a snapshot
        // cannot include temporary names from another writer's staging.
        // Rechecking the path only locks strict ancestors of this parent.
        siblings.with_directory(parent, |held| {
            let (destination, _) = self.check_path(planned, true, Some(held))?;
            effect(destination)?;
            held.record_effect(self.root, |names| names.insert(bindings.policy, name));
            Ok(())
        })
    }

    pub(super) fn record_removal(&self, path: &str) {
        if let (Some(siblings), Some(bindings)) = (&self.siblings, self.bindings) {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            let _ = siblings.with_directory(parent, |held| {
                held.record_effect(self.root, |names| names.remove(bindings.policy, name));
                Ok(())
            });
        }
    }

    pub(super) fn check_husk(&self, path: &str) -> Result<(), CheckpointError> {
        let Some(bindings) = self.bindings else {
            return Ok(());
        };
        let mut parent = String::new();
        for name in path.split('/') {
            if !self.is_listed(bindings.policy, &parent, name, None)? {
                return Err(unproven(path));
            }
            parent = join(&parent, name);
        }
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
thread_local! {
    // Each executor pass shares this probe with its workers. The test
    // calling the executor opts in, including on a Linux test filesystem.
    static SIBLING_SCAN_COUNTER: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>>
        = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::fs::{self, File, FileTimes};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use checkpoint_format::sha256_hex;

    use super::*;
    use crate::announce::{ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
    use crate::execute::{confirm_plan, execute_restore, ExecuteArgs};
    use crate::{RescueDigests, RescueRef, RescueSink};

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        let temp = std::env::temp_dir();
        fs::create_dir_all(&temp).unwrap();
        let path = temp.join(format!(
            "ckpt-apfs-index-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir(&path).unwrap();
        Scratch(path)
    }

    fn authority(root: &Path) -> LiveTreeAuthority {
        let rooted = PlatformRootedDir::open(root).unwrap();
        let mut authority = LiveTreeAuthority::from_rooted(rooted, root).unwrap();
        authority.apfs_names = Some(ApfsNamePolicy::CONSERVATIVE);
        authority
    }

    #[test]
    fn unchanged_sibling_indexes_are_built_once_per_directory_per_pass() {
        let scratch = scratch();
        let mut entries = Vec::new();
        for dir in ["a", "b"] {
            fs::create_dir(scratch.0.join(dir)).unwrap();
            for index in 0..64 {
                let path = format!("{dir}/{index}");
                fs::write(scratch.0.join(&path), b"x").unwrap();
                entries.push(ManifestEntry::File {
                    path,
                    digest: sha256_hex(b"x"),
                    size: 1,
                    mode: None,
                });
            }
        }
        let vacant = "a/widget";
        entries.push(ManifestEntry::File {
            path: vacant.into(),
            digest: sha256_hex(b"x"),
            size: 1,
            mode: None,
        });
        let authority = authority(&scratch.0);
        let plan = RestorePlan {
            delete_paths: Vec::new(),
            source_tip: None,
            entries,
            store_root_real: None,
            floor_paths: Vec::new(),
            protected_by_boundary: Vec::new(),
            inert_by_boundary: Vec::new(),
            root_override: None,
        };
        let bindings = Bindings::probe(&authority, &plan).unwrap().unwrap();
        let new_pass = || {
            // Exercise the cache on Linux using its real directory stamps as
            // well. Live Linux restore does not use APFS names.
            EffectPaths {
                siblings: Some(Siblings::default()),
                ..EffectPaths::new(authority.rooted(), Some(&bindings))
            }
        };
        let paths = new_pass();
        let scans = || paths.siblings.as_ref().unwrap().scans();
        for entry in &plan.entries {
            assert_eq!(paths.path(entry.path(), true).unwrap(), entry.path());
        }
        assert_eq!(scans(), 3, "one scan each for the root, a, and b");

        // A new sibling invalidates even a warm snapshot. Set a different
        // mtime explicitly so this test does not depend on clock resolution.
        fs::write(scratch.0.join("a/Widget"), b"late").unwrap();
        File::open(scratch.0.join("a"))
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(60)))
            .unwrap();
        // Verify a still-exact sibling to show that the stamp refreshes
        // independently of where the binding for the new alias refuses.
        assert_eq!(paths.path("a/0", true).unwrap(), "a/0");
        assert_eq!(scans(), 4, "only the changed directory was rescanned");
        assert_eq!(
            paths.path(vacant, true).unwrap_err().code,
            "restore/apfs-name-unproven"
        );

        let next_pass = new_pass();
        assert_eq!(next_pass.path("b/1", true).unwrap(), "b/1");
        assert_eq!(
            next_pass.siblings.as_ref().unwrap().scans(),
            2,
            "a new pass starts with fresh snapshots"
        );
    }

    struct ScanRescue;

    impl RescueSink for ScanRescue {
        fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
            Ok(RescueRef {
                ref_: "pre-restore@1".into(),
                head: Some("pre-restore".into()),
                id: None,
                digests: Some(RescueDigests::scan(root)?),
            })
        }
    }

    #[test]
    fn mutating_restore_passes_keep_sibling_scans_bounded() {
        let scratch = scratch();
        let tree = scratch.0.join("tree");
        let wide = tree.join("wide");
        let store = scratch.0.join("store");
        let control = store.join("restore");
        fs::create_dir_all(&wide).unwrap();
        fs::create_dir_all(&control).unwrap();
        let bytes = b"restored";
        let digest = sha256_hex(bytes);
        let shard = store.join("objects").join(&digest[..2]);
        fs::create_dir_all(&shard).unwrap();
        fs::write(shard.join(&digest), bytes).unwrap();
        let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store));
        let delete_paths: Vec<_> = (0..200).map(|index| format!("wide/old-{index}")).collect();
        for path in &delete_paths {
            fs::write(tree.join(path), b"old").unwrap();
        }
        let entries = (0..100)
            .map(|index| ManifestEntry::File {
                path: format!("wide/new-{index}"),
                digest: digest.clone(),
                size: bytes.len() as u64,
                mode: None,
            })
            .collect();
        let plan = RestorePlan {
            delete_paths,
            entries,
            source_tip: None,
            store_root_real: None,
            floor_paths: Vec::new(),
            protected_by_boundary: Vec::new(),
            inert_by_boundary: Vec::new(),
            root_override: None,
        };
        let authority = authority(&tree);
        let consent =
            confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
        let scans = Arc::new(AtomicUsize::new(0));
        SIBLING_SCAN_COUNTER.with(|counter| *counter.borrow_mut() = Some(scans.clone()));
        let outcome = execute_restore(
            &authority,
            &plan,
            &ExecuteArgs {
                control_dir: control,
                control: None,
                dry_run: false,
            },
            Some(&consent),
            Some(&ScanRescue),
            Some(&blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
        );
        SIBLING_SCAN_COUNTER.with(|counter| counter.borrow_mut().take());
        let outcome = outcome.unwrap();
        assert_eq!(outcome.deleted, plan.delete_paths);
        assert_eq!(outcome.written.len(), plan.entries.len());
        assert_eq!(fs::read_dir(&wide).unwrap().count(), plan.entries.len());
        for entry in &plan.entries {
            assert_eq!(fs::read(tree.join(entry.path())).unwrap(), bytes);
        }
        let scans = scans.load(Ordering::Relaxed);
        assert!(
            (4..=6).contains(&scans),
            "expected a constant number of scans for the root and wide directory, got {scans}"
        );
    }
}

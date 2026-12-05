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
use siblings::Siblings;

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
        let Some(bindings) = self.bindings else {
            return Ok(path);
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
                || !self.is_listed(bindings.policy, parent, name)?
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
                let listed = self.is_listed(bindings.policy, parent, name)?;
                match (identity(root, prefix)?, listed) {
                    (None, false) => break,
                    (Some(found), true)
                        if write && end != target.path.len() && found.kind == EntryKind::Dir => {}
                    (Some(directory), false)
                        if write
                            && end != target.path.len()
                            && directory.kind == EntryKind::Dir
                            // Another writer in this run can create a shared
                            // parent between the listing and the lookup.
                            && self.is_listed(bindings.policy, parent, name)? => {}
                    _ => return Err(unproven(prefix)),
                }
            }
        }
        Ok(&target.path)
    }

    fn is_listed(
        &self,
        policy: ApfsNamePolicy,
        parent: &str,
        name: &str,
    ) -> Result<bool, CheckpointError> {
        Siblings::is_listed(self.siblings.as_ref(), self.root, policy, parent, name)
    }

    pub(super) fn invalidate_parent(&self, path: &str) {
        if let Some(siblings) = &self.siblings {
            siblings.invalidate_parent(path);
        }
    }

    pub(super) fn check_husk(&self, path: &str) -> Result<(), CheckpointError> {
        let Some(bindings) = self.bindings else {
            return Ok(());
        };
        let mut parent = String::new();
        for name in path.split('/') {
            if !self.is_listed(bindings.policy, &parent, name)? {
                return Err(unproven(path));
            }
            parent = join(&parent, name);
        }
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::fs::{self, File, FileTimes};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use checkpoint_format::sha256_hex;

    use super::*;
    use crate::announce::ManifestEntry;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unchanged_sibling_indexes_are_built_once_per_directory_per_pass() {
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
        let scratch = Scratch(path);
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
        let rooted = PlatformRootedDir::open(&scratch.0).unwrap();
        let mut authority = LiveTreeAuthority::from_rooted(rooted, &scratch.0).unwrap();
        authority.apfs_names = Some(ApfsNamePolicy::CONSERVATIVE);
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
            let paths = EffectPaths::new(authority.rooted(), Some(&bindings));
            // Exercise the cache on Linux using its real directory stamps as
            // well. Live Linux restore does not use APFS names.
            #[cfg(target_os = "linux")]
            let paths = EffectPaths {
                siblings: Some(Siblings::default()),
                ..paths
            };
            paths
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
            .set_times(FileTimes::new().set_modified(UNIX_EPOCH))
            .unwrap();
        assert_eq!(
            paths.path(vacant, true).unwrap_err().code,
            "restore/apfs-name-unproven"
        );
        assert_eq!(scans(), 4, "only the changed directory was rescanned");

        paths.invalidate_parent("b/0");
        assert_eq!(paths.path("b/1", true).unwrap(), "b/1");
        assert_eq!(
            scans(),
            5,
            "a pass's own namespace change invalidates its parent"
        );

        let next_pass = new_pass();
        assert_eq!(next_pass.path("b/1", true).unwrap(), "b/1");
        assert_eq!(
            next_pass.siblings.as_ref().unwrap().scans(),
            2,
            "a new pass starts with fresh snapshots"
        );
    }
}

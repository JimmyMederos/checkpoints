//! Bind a conservative comparison to the names the live filesystem opens.
//! Keep the manifest spelling for reporting and the listed spelling for I/O.

use std::collections::{HashMap, HashSet};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::apfs::ApfsNamePolicy;
use checkpoint_fs::{ByteBudget, EntryKind, PlatformRootedDir};

use super::RestorePlan;
use crate::apfs::{collision, join, unproven, validate_path, validate_paths, Names, ObservedPaths};
use crate::LiveTreeAuthority;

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
    let budget = ByteBudget::custom("dir-entries", 1024 * 1024);
    let listing = if parent.is_empty() {
        root.walk_list(&root.walk_root()?, ".", budget)?
    } else {
        root.read_dir_bounded(parent, budget)?
            .ok_or_else(|| unproven(parent))?
    };
    let mut names = Names::default();
    for item in listing {
        // This comparison never invents a UTF-8 spelling for an undecodable
        // name. If a valid request nevertheless opens it, lookup and listing
        // below disagree and the binding is refused.
        if let Some(name) = item.name.to_str() {
            names.insert(policy, name);
        }
    }
    Ok(names)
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

    pub(super) fn path<'a>(
        &'a self,
        root: &PlatformRootedDir,
        path: &'a str,
        write: bool,
    ) -> Result<&'a str, CheckpointError> {
        let target = if write {
            self.writes.get(path)
        } else {
            self.deletes.get(path)
        }
        .ok_or_else(|| unproven(path))?;
        for binding in &target.components {
            let (parent, name) = binding
                .listed
                .rsplit_once('/')
                .unwrap_or(("", &binding.listed));
            if identity(root, &binding.listed)? != Some(binding.identity)
                || list(root, parent, self.policy)?.find(self.policy, name) != Ok(Some(name))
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
                let names = list(root, parent, self.policy)?;
                let found = names.find(self.policy, name);
                match (identity(root, prefix)?, found) {
                    (None, Ok(None)) => break,
                    (Some(found), Ok(Some(listed)))
                        if write
                            && end != target.path.len()
                            && found.kind == EntryKind::Dir
                            && listed == name => {}
                    (Some(directory), Ok(None))
                        if write
                            && end != target.path.len()
                            && directory.kind == EntryKind::Dir
                            // Another writer in this run can create a shared
                            // parent between the listing and the lookup.
                            && list(root, parent, self.policy)?.find(self.policy, name)
                                == Ok(Some(name)) => {}
                    _ => return Err(unproven(prefix)),
                }
            }
        }
        Ok(&target.path)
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

    pub(super) fn check_husk(
        &self,
        root: &PlatformRootedDir,
        path: &str,
    ) -> Result<(), CheckpointError> {
        let mut parent = String::new();
        for name in path.split('/') {
            if list(root, &parent, self.policy)?.find(self.policy, name) != Ok(Some(name)) {
                return Err(unproven(path));
            }
            parent = join(&parent, name);
        }
        Ok(())
    }
}

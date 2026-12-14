//! Measure ignored paths through the same authority as the capture walk.
//!
//! Each entry reflects when the walk visited it. A held directory moved away
//! and returned between binding checks still contributes its own children.
//! A mount attached over an already visited local directory leaves that earlier
//! observation valid. A move that persists at a binding check discards
//! observations below that directory and yields `cannot_tell`. A foreign
//! device seen during the walk that was absent from the starting mount census
//! also yields `cannot_tell`.

use std::path::{Path, PathBuf};

use checkpoint_format::os_code;
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::mounts::DarwinMounts;
use checkpoint_fs::{
    ByteBudget, EntryKind, EntryMeta, HandleIdentity, PlatformDir, PlatformRootedDir,
};

use super::{
    is_aside_name, is_metadata_name, looks_like_bare_repo, looks_like_store, CannotTell,
    IgnoredRoot, Measured, PrunedRow, WalkBudgets,
};

pub(super) struct MountObservation {
    canonical: PathBuf,
    initial: DarwinMounts,
}

impl MountObservation {
    pub(super) fn start(root: &PlatformRootedDir, path: &Path) -> Result<Self, String> {
        // real-path: macOS only; compared with the mount table's own paths.
        let canonical = std::fs::canonicalize(path).map_err(|e| os_code(&e))?;
        root.assert_path_binding(&canonical)
            .map_err(|e| e.code.to_string())?;
        let initial =
            DarwinMounts::snapshot().map_err(|e| format!("mount-table-unreadable: {e}"))?;
        Ok(Self { canonical, initial })
    }

    pub(super) fn check_mounts(&self, mounts: &[String], cannot_tell: &mut Vec<CannotTell>) {
        if mounts.is_empty() {
            return;
        }
        let later = DarwinMounts::snapshot();
        if let Err(err) = &later {
            cannot_tell.push(CannotTell {
                path: ".".into(),
                code: format!("mount-table-unreadable: {err}"),
            });
        }
        let already_uncertain: std::collections::HashSet<_> = cannot_tell
            .iter()
            .filter(|row| row.code == "fs/mount-boundary")
            .map(|row| row.path.as_str())
            .collect();
        let newly_uncertain: Vec<_> = mounts
            .iter()
            .filter(|path| {
                !already_uncertain.contains(path.as_str())
                    && !later.as_ref().is_ok_and(|later| {
                        self.initial
                            .same_mount_at(later, &self.canonical.join(path))
                    })
            })
            .map(|path| CannotTell {
                path: path.clone(),
                code: "fs/mount-boundary".into(),
            })
            .collect();
        cannot_tell.extend(newly_uncertain);
    }
}

pub(super) fn measure_ignored(
    root: &PlatformRootedDir,
    path: &Path,
    pruned: &[PrunedRow],
) -> Measured {
    if pruned.is_empty() {
        return Measured::default();
    }
    let (dir, device) = match root
        .walk_root()
        .map_err(|e| e.code.to_string())
        .and_then(|dir| {
            let device = dir.identity().map_err(|e| os_code(&e))?.device;
            Ok((dir, device))
        }) {
        Ok(opened) => opened,
        Err(code) => {
            return Measured {
                cannot_tell: vec![CannotTell {
                    path: ".".into(),
                    code,
                }],
                ..Measured::default()
            };
        }
    };

    let mut walk = IgnoredWalk {
        root,
        device,
        remaining: WalkBudgets::default().max_entries,
        out: Measured::default(),
    };
    for row in pruned {
        let mut totals = IgnoredRoot {
            path: row.path.clone(),
            files: 0,
            bytes: 0,
        };
        walk.measure_path(&dir, &row.path, 0, 0, row.kind, &mut totals);
        walk.out.roots.push(totals);
    }
    if let Err(err) = root.assert_path_binding(path) {
        return Measured {
            cannot_tell: vec![CannotTell {
                path: ".".into(),
                code: err.code.into(),
            }],
            ..Measured::default()
        };
    }
    let by_path = |a: &String, b: &String| checkpoint_capture::utf16_code_unit_cmp(a, b);
    walk.out.metadata.sort_by(by_path);
    walk.out.metadata.dedup();
    walk.out.aside.sort_by(by_path);
    walk.out
        .cannot_tell
        .sort_by(|a, b| by_path(&a.path, &b.path));
    walk.out
}

enum Entry {
    Directory(PlatformDir, HandleIdentity),
    Leaf(EntryMeta),
}

struct IgnoredWalk<'a> {
    root: &'a PlatformRootedDir,
    device: u64,
    remaining: u64,
    out: Measured,
}

impl IgnoredWalk<'_> {
    fn fail(&mut self, rel: &str, code: impl Into<String>) {
        self.out.cannot_tell.push(CannotTell {
            path: rel.into(),
            code: code.into(),
        });
    }

    fn measure_path(
        &mut self,
        parent: &PlatformDir,
        path: &str,
        offset: usize,
        depth: usize,
        kind: EntryKind,
        totals: &mut IgnoredRoot,
    ) {
        let remaining = &path[offset..];
        let name = remaining.split('/').next().expect("one component");
        let end = offset + name.len();
        let rel = &path[..end];
        let at_pruned_root = end == path.len();
        let expected = if at_pruned_root { kind } else { EntryKind::Dir };
        match self.inspect(parent, name, rel, expected, false) {
            Some(Entry::Directory(child, identity)) => {
                self.with_bound_dir(parent, name, rel, identity, totals, |walk, totals| {
                    if at_pruned_root {
                        walk.scan(&child, rel, depth + 1, totals);
                    } else {
                        walk.measure_path(&child, path, end + 1, depth + 1, kind, totals);
                    }
                });
            }
            Some(Entry::Leaf(meta)) => self.count_leaf(meta, rel, totals),
            None => {}
        }
    }

    /// Leave observations in the report only while each directory is still
    /// bound to its held parent. The recursion checks the chain back to the
    /// root and rolls back everything below the first unbound component.
    fn with_bound_dir(
        &mut self,
        parent: &PlatformDir,
        name: &str,
        rel: &str,
        identity: HandleIdentity,
        totals: &mut IgnoredRoot,
        visit: impl FnOnce(&mut Self, &mut IgnoredRoot),
    ) -> bool {
        let (files, bytes) = (totals.files, totals.bytes);
        let (metadata, aside, mounts, errors) = (
            self.out.metadata.len(),
            self.out.aside.len(),
            self.out.mounts.len(),
            self.out.cannot_tell.len(),
        );
        visit(self, totals);
        let bound = match self.root.walk_metadata(parent, name, rel) {
            Ok(Some(meta)) if meta.kind == EntryKind::Dir => meta.facts.is_some_and(|facts| {
                facts.device == Some(identity.device) && facts.inode == Some(identity.inode)
            }),
            _ => false,
        };
        if !bound {
            totals.files = files;
            totals.bytes = bytes;
            self.out.metadata.truncate(metadata);
            self.out.aside.truncate(aside);
            self.out.mounts.truncate(mounts);
            self.out.cannot_tell.truncate(errors);
            self.fail(rel, "entry-changed");
        }
        bound
    }

    fn inspect(
        &mut self,
        parent: &PlatformDir,
        name: &str,
        rel: &str,
        expected: EntryKind,
        inside_ignored: bool,
    ) -> Option<Entry> {
        let result = self.inspect_entry(parent, name, rel, expected, inside_ignored);
        match result {
            Ok(entry) => entry,
            Err(code) => {
                if code == "fs/mount-boundary" {
                    // The earlier lstat saw our own device. Report the refused
                    // boundary and the uncertainty about what was listed there.
                    self.out.mounts.push(rel.into());
                }
                self.fail(rel, code);
                None
            }
        }
    }

    fn inspect_entry(
        &mut self,
        parent: &PlatformDir,
        name: &str,
        rel: &str,
        expected: EntryKind,
        inside_ignored: bool,
    ) -> Result<Option<Entry>, String> {
        let meta = self
            .root
            .walk_metadata(parent, name, rel)
            .map_err(|e| e.code.to_string())?
            .ok_or("ENOENT")?;
        let (device, inode) = meta
            .facts
            .and_then(|facts| facts.device.zip(facts.inode))
            .ok_or("identity-unavailable")?;
        if device != self.device {
            self.out.mounts.push(rel.into());
            return Ok(None);
        }
        if expected != EntryKind::Unknown && meta.kind != expected {
            return Err("entry-changed".into());
        }
        if meta.kind != EntryKind::Dir {
            return Ok(Some(Entry::Leaf(meta)));
        }
        if inside_ignored {
            checkpoint_format::seam::pause_point("ws-status:ignored-child-before-open");
        }
        let child = self
            .root
            .walk_open_dir_no_xdev(parent, name, rel)
            .map_err(|e| e.code.to_string())?
            .ok_or("ENOENT")?;
        let opened = child.identity().map_err(|e| os_code(&e))?;
        if (opened.device, opened.inode) != (device, inode) {
            return Err("entry-changed".into());
        }
        Ok(Some(Entry::Directory(child, opened)))
    }

    fn scan(&mut self, dir: &PlatformDir, rel: &str, depth: usize, totals: &mut IgnoredRoot) {
        if depth > checkpoint_fs::MAX_PATH_COMPONENTS {
            self.fail(rel, "files/walk-budget-exceeded");
            return;
        }
        let listing = match self.root.walk_list(
            dir,
            rel,
            ByteBudget {
                role: "ignored-dir-entries",
                bytes: self.remaining.min(1024 * 1024),
            },
        ) {
            Ok(listing) => listing,
            Err(err) => {
                self.fail(rel, err.code);
                return;
            }
        };
        checkpoint_format::seam::pause_point("ws-status:ignored-listed-before-stat");
        self.remaining -= listing.len() as u64;
        let mut names = Vec::new();
        for info in &listing {
            let Some(name) = info.name.to_str() else {
                self.fail(
                    &format!("{rel}/{}", info.name.to_string_lossy()),
                    "invalid-name",
                );
                continue;
            };
            let path = format!("{rel}/{name}");
            let Some(entry) = self.inspect(dir, name, &path, info.kind, true) else {
                continue;
            };
            // Remember only names whose entry is still bound after visiting.
            let listed = match entry {
                Entry::Directory(child, identity) => {
                    let bound =
                        self.with_bound_dir(dir, name, &path, identity, totals, |walk, totals| {
                            walk.scan(&child, &path, depth + 1, totals);
                        });
                    if bound {
                        names.push((name, true));
                    }
                    bound
                }
                Entry::Leaf(meta) => {
                    names.push((name, false));
                    self.count_leaf(meta, &path, totals);
                    true
                }
            };
            if listed && is_metadata_name(name) {
                self.out.metadata.push(path.clone());
            }
            if listed && is_aside_name(name) {
                self.out.aside.push(path);
            }
        }
        if looks_like_store(names.iter().copied()) || looks_like_bare_repo(names.into_iter()) {
            self.out.metadata.push(rel.into());
        }
    }

    fn count_leaf(&mut self, meta: EntryMeta, rel: &str, totals: &mut IgnoredRoot) {
        match meta.kind {
            EntryKind::File => {
                totals.files += 1;
                totals.bytes = totals.bytes.saturating_add(meta.len);
            }
            EntryKind::Symlink => totals.files += 1,
            _ => self.fail(rel, meta.special.map_or("unknown", |kind| kind.describe())),
        }
    }
}

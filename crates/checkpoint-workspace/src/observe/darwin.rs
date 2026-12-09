//! Measure ignored paths through the same authority as the capture walk.

use checkpoint_format::os_code;
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{ByteBudget, EntryKind, EntryMeta, PlatformDir, PlatformRootedDir};

use super::{
    is_aside_name, is_metadata_name, looks_like_bare_repo, looks_like_store, CannotTell,
    IgnoredRoot, Measured, PrunedRow, WalkBudgets,
};

pub(super) fn measure_ignored(root: &PlatformRootedDir, pruned: &[PrunedRow]) -> Measured {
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
        walk.measure_path(&dir, row, &mut totals);
        walk.out.roots.push(totals);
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
    Directory(PlatformDir),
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

    fn measure_path(&mut self, dir: &PlatformDir, row: &PrunedRow, totals: &mut IgnoredRoot) {
        let mut parent = None;
        let mut end = 0;
        for (depth, name) in row.path.split('/').enumerate() {
            end += name.len();
            let rel = &row.path[..end];
            let is_root = end == row.path.len();
            let expected = if is_root { row.kind } else { EntryKind::Dir };
            let Some(entry) =
                self.inspect(parent.as_ref().unwrap_or(dir), name, rel, expected, false)
            else {
                return;
            };
            match entry {
                Entry::Directory(child) if !is_root => parent = Some(child),
                Entry::Directory(child) => self.scan(&child, rel, depth + 1, totals),
                Entry::Leaf(meta) => self.count_leaf(meta, rel, totals),
            }
            end += 1; // the separator before the next component
        }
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
        Ok(Some(Entry::Directory(child)))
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
            if is_metadata_name(name) {
                self.out.metadata.push(path.clone());
            }
            if is_aside_name(name) {
                self.out.aside.push(path.clone());
            }
            names.push((name, matches!(entry, Entry::Directory(_))));
            match entry {
                Entry::Directory(child) => self.scan(&child, &path, depth + 1, totals),
                Entry::Leaf(meta) => self.count_leaf(meta, &path, totals),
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

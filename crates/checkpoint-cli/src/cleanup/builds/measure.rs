//! A read-only walk. No file contents, links, nested repositories or mounts.
//! Count hard-linked files once in their own bucket, never as exclusive bytes.
use super::*;
use checkpoint_capture::walk::WalkBudgets;
use checkpoint_fs::EntryKind;
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;

#[derive(Default)]
pub(super) struct Size {
    pub allocated: u64,
    pub linked: u64,
    pub latest_ns: i128,
    pub mixed: bool,
    seen: HashSet<(u64, u64)>,
    budget: WalkBudgets,
}

fn changed() -> CliError {
    error(
        "builds/changed",
        "target changed or crossed a filesystem during inspection",
    )
}

fn timestamp(meta: &fs::Metadata) -> i128 {
    let ns = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
    ns(meta.mtime(), meta.mtime_nsec()).max(ns(meta.ctime(), meta.ctime_nsec()))
}

pub(super) fn cargo(dir: &PlatformRootedDir) -> Result<bool, CliError> {
    let regular = |name: &str| -> Result<bool, CliError> {
        Ok(dir
            .metadata(name)?
            .is_some_and(|m| m.kind == EntryKind::File))
    };
    if regular(".rustc_info.json")? {
        return Ok(true);
    }
    if regular("CACHEDIR.TAG")? {
        for name in ["debug", "release"] {
            if dir
                .metadata(name)?
                .is_some_and(|m| m.kind == EntryKind::Dir)
                && dir
                    .open_child_root_no_xdev(name)?
                    .metadata(".cargo-lock")?
                    .is_some_and(|m| m.kind == EntryKind::File)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

impl Size {
    pub fn walk(
        &mut self,
        dir: &PlatformRootedDir,
        path: &Path,
        depth: usize,
    ) -> Result<(), CliError> {
        self.visit(dir, path, depth, &mut |_, _| Ok(()))
    }

    pub fn visit(
        &mut self,
        dir: &PlatformRootedDir,
        path: &Path,
        depth: usize,
        observe: &mut impl FnMut(&Path, &fs::Metadata) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        if depth > self.budget.max_depth.min(128) {
            return Err(error("builds/depth", "target exceeds scan depth"));
        }
        dir.assert_path_binding(path)?;
        let start = fs::symlink_metadata(path)?;
        if !start.is_dir() {
            return Err(changed());
        }
        self.latest_ns = self.latest_ns.max(timestamp(&start));
        let entries = dir.walk_list(
            &dir.walk_root()?,
            "",
            checkpoint_fs::ByteBudget::custom("external build entries", self.budget.max_entries),
        )?;
        self.budget.max_entries = self
            .budget
            .max_entries
            .checked_sub(entries.len() as u64)
            .ok_or_else(|| error("builds/budget", "target exceeds entry budget"))?;
        let has = |name: &str| entries.iter().any(|e| e.name == name);
        if has(".git")
            || has(".checkpoints")
            || has(".hg")
            || has(".svn")
            || (has("HEAD") && has("objects") && has("refs"))
            || (has("store.json") && has("objects") && has("records"))
        {
            return Err(error(
                "builds/nested",
                "repository or checkpoint metadata inside target",
            ));
        }
        for entry in entries {
            let name = entry
                .name
                .to_str()
                .ok_or_else(|| error("builds/path", "non-UTF-8 entry"))?;
            let full = path.join(name);
            let meta = fs::symlink_metadata(&full)?;
            if meta.dev() != start.dev() {
                return Err(changed());
            }
            self.latest_ns = self.latest_ns.max(timestamp(&meta));
            if depth == 0
                && !matches!(
                    (name, meta.is_dir()),
                    (".rustc_info.json" | "CACHEDIR.TAG" | ".cargo-lock", false)
                        | (
                            "debug" | "release" | "tmp" | "doc" | "package" | "criterion",
                            true
                        )
                )
            {
                self.mixed = true;
            }
            if meta.is_dir() {
                let child = dir.open_child_root_no_xdev(name)?;
                observe(&full, &meta)?;
                self.visit(&child, &full, depth + 1, observe)?;
            } else if meta.is_file() {
                observe(&full, &meta)?;
                let bytes = meta.blocks().saturating_mul(512);
                if meta.nlink() == 1 {
                    self.allocated = self.allocated.saturating_add(bytes);
                } else if self.seen.insert((meta.dev(), meta.ino())) {
                    self.linked = self.linked.saturating_add(bytes);
                }
            } else {
                return Err(error(
                    "builds/special",
                    "target contains a symlink or special file",
                ));
            }
        }
        dir.assert_path_binding(path)?;
        if timestamp(&start) != timestamp(&fs::symlink_metadata(path)?) {
            return Err(changed());
        }
        Ok(())
    }
}

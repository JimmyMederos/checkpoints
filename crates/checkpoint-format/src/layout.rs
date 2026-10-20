//! The store layout on disk — `layout(root)` from `store.mjs`, pinned in
//! `rust-campaign/INTERFACES.md`. Pure path joining, no I/O: callers (the
//! cas/history lanes) own containment discipline (no symlink following, no
//! `..`, no upward search).

use std::path::{Path, PathBuf};

pub const CURRENT_HEAD_FILE: &str = "current-head.json";

/// Version-control metadata directories (or files, for a git worktree's
/// `.git` pointer) that other tools own. Any path segment with one of these
/// names is protected at any depth: never captured, never written or deleted
/// by a restore, never selected by `take`.
pub const VCS_METADATA_NAMES: [&str; 3] = [".git", ".jj", ".sl"];

/// The workspace marker `ckpt ws adopt` writes at the ROOT of a tree. It is
/// metadata about the tree, never part of it, so it is protected like the
/// VCS directories, but only at the root: a file of that name deeper in the
/// tree is ordinary project data.
pub const WORKSPACE_MARKER: &str = ".checkpoint-workspace";

/// Is the root-relative, `/`-separated path `rel` (or something under it)
/// protected metadata? Returns the protecting name.
pub fn protected_metadata_name(rel: &str) -> Option<&'static str> {
    if rel == WORKSPACE_MARKER {
        return Some(WORKSPACE_MARKER);
    }
    rel.split('/').find_map(|segment| {
        VCS_METADATA_NAMES
            .iter()
            .copied()
            .find(|name| *name == segment)
    })
}

/// The seven pinned paths of a store rooted at `root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePaths {
    pub root: PathBuf,
    pub objects_dir: PathBuf,
    pub records_dir: PathBuf,
    pub heads_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub quarantine_dir: PathBuf,
    pub store_file: PathBuf,
    pub current_file: PathBuf,
}

pub fn layout(root: impl AsRef<Path>) -> StorePaths {
    let root = root.as_ref();
    StorePaths {
        root: root.to_path_buf(),
        objects_dir: root.join("objects"),
        records_dir: root.join("records"),
        heads_dir: root.join("heads"),
        tmp_dir: root.join("tmp"),
        quarantine_dir: root.join("quarantine"),
        store_file: root.join(crate::config::STORE_FILE),
        current_file: root.join(CURRENT_HEAD_FILE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_the_pinned_shape() {
        let paths = layout("/store");
        assert_eq!(paths.objects_dir, Path::new("/store/objects"));
        assert_eq!(paths.records_dir, Path::new("/store/records"));
        assert_eq!(paths.heads_dir, Path::new("/store/heads"));
        assert_eq!(paths.tmp_dir, Path::new("/store/tmp"));
        assert_eq!(paths.quarantine_dir, Path::new("/store/quarantine"));
        assert_eq!(paths.store_file, Path::new("/store/store.json"));
        assert_eq!(paths.current_file, Path::new("/store/current-head.json"));
    }
}

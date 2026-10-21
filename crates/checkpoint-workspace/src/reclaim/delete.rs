//! Deleting a tree through its open directory handle.
//!
//! Never `rm -rf` by path string. The tree to delete is held as a
//! [`PlatformRootedDir`] (its identity witnessed when it was opened), and
//! every removal is a single-component, handle-relative, no-follow call
//! through the `checkpoint-fs` authority: each subdirectory is entered with
//! `open_child_root` (no-follow on its name, identity pinned) and its
//! entries are unlinked by name, so a directory swapped for a symlink while
//! the delete runs refuses instead of redirecting the delete, and a symlink
//! is removed as a link and its target is never entered. A directory is
//! removed only when empty (`rmdir`), so the kernel's refusal is the last
//! guard against deleting anything that was not looked at.
//!
//! Directories the owner made read-only (Go's module cache is the common
//! case) cannot have their entries removed; the owner bits are restored
//! through the parent's no-follow chmod first. Names that are not UTF-8
//! cannot be spelled to the authority and fail the delete loudly: the tree
//! stays in the trash area, the record says so, and nothing is silently
//! skipped.

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{EntryKind, PlatformRootedDir};

/// What a deletion removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Removed {
    pub files: u64,
    pub dirs: u64,
    /// Bytes of regular files unlinked.
    pub bytes: u64,
}

fn failure(why: String, path: &str) -> CheckpointError {
    refusal(
        "ws/delete-failed",
        why,
        JsonObject::from([("path", JsonValue::from(path))]),
    )
}

/// Remove everything beneath `dir` (not `dir` itself). `after_each` is
/// called with the running count of removed entries after every removal; it
/// is where the crash seam sits.
pub fn remove_contents(
    dir: &PlatformRootedDir,
    after_each: &mut dyn FnMut(u64),
) -> Result<Removed, CheckpointError> {
    let mut removed = Removed::default();
    remove_into(dir, "", &mut removed, after_each)?;
    Ok(removed)
}

fn remove_into(
    dir: &PlatformRootedDir,
    shown: &str,
    removed: &mut Removed,
    after_each: &mut dyn FnMut(u64),
) -> Result<(), CheckpointError> {
    for entry in dir.root_entries()? {
        let Some(name) = entry.name.to_str() else {
            return Err(failure(
                format!(
                    "{shown}/{} is not a UTF-8 name and cannot be removed by the rooted \
                     authority",
                    entry.name.to_string_lossy()
                ),
                shown,
            ));
        };
        let here = format!("{shown}/{name}");
        let kind = match entry.kind {
            EntryKind::Unknown => match dir.metadata(name)? {
                Some(meta) => meta.kind,
                // Gone since the listing: that is the goal.
                None => continue,
            },
            other => other,
        };
        if kind == EntryKind::Dir {
            let child = match dir.open_child_root(name) {
                Ok(child) => child,
                Err(first) => {
                    // A directory without owner rwx cannot be opened or
                    // emptied: restore the owner bits through the parent's
                    // no-follow chmod, then try once more.
                    let mode = dir.metadata(name)?.and_then(|meta| meta.mode);
                    match mode {
                        Some(mode) => {
                            dir.chmod_dir(name, mode | 0o700)?;
                            dir.open_child_root(name).map_err(|_| first)?
                        }
                        None => return Err(first),
                    }
                }
            };
            if let Some(mode) = dir.metadata(name)?.and_then(|meta| meta.mode) {
                if mode & 0o700 != 0o700 {
                    dir.chmod_dir(name, mode | 0o700)?;
                }
            }
            remove_into(&child, &here, removed, after_each)?;
            drop(child);
            dir.remove_empty_dir(name)
                .map_err(|err| failure(format!("{here}: {}", err.message), &here))?;
            removed.dirs += 1;
        } else {
            let len = match dir.metadata(name)? {
                Some(meta) if meta.kind == EntryKind::File => meta.len,
                _ => 0,
            };
            dir.remove_entry(name)
                .map_err(|err| failure(format!("{here}: {}", err.message), &here))?;
            removed.files += 1;
            removed.bytes = removed.bytes.saturating_add(len);
        }
        after_each(removed.files + removed.dirs);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Temp {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-ws-delete-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Temp(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn it_empties_a_tree_counts_what_it_removed_and_leaves_the_root() {
        let temp = Temp::new("tree");
        let root = temp.path().join("tree");
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::write(root.join("a/b/c/deep.txt"), b"12345").unwrap();
        std::fs::write(root.join("a/top.txt"), b"123").unwrap();
        std::fs::write(root.join("root.txt"), b"1").unwrap();
        std::fs::create_dir(root.join("empty")).unwrap();
        let dir = PlatformRootedDir::open(&root).unwrap();
        let mut seen = Vec::new();
        let removed = remove_contents(&dir, &mut |n| seen.push(n)).unwrap();
        assert_eq!(removed.files, 3);
        assert_eq!(removed.dirs, 4);
        assert_eq!(removed.bytes, 9);
        assert_eq!(seen.first(), Some(&1));
        assert_eq!(seen.last(), Some(&7));
        assert!(root.is_dir());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn a_symlink_is_removed_as_a_link_and_its_target_is_never_entered() {
        let temp = Temp::new("links");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious"), b"keep me").unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("to-dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("precious"), root.join("to-file")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();
        let dir = PlatformRootedDir::open(&root).unwrap();
        let removed = remove_contents(&dir, &mut |_| {}).unwrap();
        assert_eq!(removed.files, 3);
        assert_eq!(removed.bytes, 0, "a link weighs nothing");
        assert_eq!(std::fs::read(outside.join("precious")).unwrap(), b"keep me");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn read_only_directories_are_made_writable_and_removed() {
        let temp = Temp::new("readonly");
        let root = temp.path().join("tree");
        std::fs::create_dir_all(root.join("mod/inner")).unwrap();
        std::fs::write(root.join("mod/inner/file"), b"x").unwrap();
        std::fs::write(root.join("mod/file"), b"y").unwrap();
        std::fs::set_permissions(
            root.join("mod/inner"),
            std::fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        std::fs::set_permissions(root.join("mod"), std::fs::Permissions::from_mode(0o555)).unwrap();
        let dir = PlatformRootedDir::open(&root).unwrap();
        let removed = remove_contents(&dir, &mut |_| {}).unwrap();
        assert_eq!(removed.files, 2);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn a_name_that_is_not_utf8_fails_loudly_and_removes_nothing_else_silently() {
        use std::os::unix::ffi::OsStrExt;
        let temp = Temp::new("nonutf8");
        let root = temp.path().join("tree");
        std::fs::create_dir_all(&root).unwrap();
        let odd = std::ffi::OsStr::from_bytes(b"bad-\xff-name");
        std::fs::write(root.join(odd), b"x").unwrap();
        let dir = PlatformRootedDir::open(&root).unwrap();
        let err = remove_contents(&dir, &mut |_| {}).unwrap_err();
        assert_eq!(err.code, "ws/delete-failed");
        assert!(root.join(odd).exists(), "it is still there, not skipped");
    }
}

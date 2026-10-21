//! Finding a mount point inside a tree before anything is written.
//!
//! A bind mount, a tmpfs or a container volume mounted somewhere under a
//! workspace is not part of the workspace: it is somebody else's data that
//! happens to appear under it. Reclaim saves and then deletes the tree, so
//! it must never walk into one (`rm` has `--one-file-system` for the same
//! reason). The root's own volume is checked against its parent's when the
//! trash area is opened; this scan covers every directory beneath the root,
//! the ignored ones (`target/`) included, because those are deleted too.
//!
//! A directory is a mount point when its device differs from the root's.
//! The scan uses ordinary path-based calls (it takes no action and shares no
//! result with anything that does, like the ignored-size measurement), never
//! follows a symlink, and reports the first offender by relative path. The
//! device comes from `st_dev`, so the check exists on Unix; elsewhere there
//! is no device to compare and the scan finds nothing (Windows junctions are
//! reparse points, which the delete's no-follow open already refuses to
//! enter). The delete repeats the comparison through its open handles as a
//! second layer (`delete::remove_contents`).
//!
//! The capture walk that saves the tree does NOT stop at mount points: it
//! has no device facts and would save a nested mount's files as project
//! data (unless `.ckptignore` names it). That is moot for reclaim, which
//! refuses before any save, and unchanged for `ckpt save` and `ws save`.

use std::fs::Metadata;
use std::io;
use std::path::Path;

/// The device a directory lives on, where the platform says.
#[cfg(unix)]
pub fn device_of(meta: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.dev())
}

#[cfg(not(unix))]
pub fn device_of(_meta: &Metadata) -> Option<u64> {
    None
}

/// The first directory beneath `root` whose device differs from the root's,
/// as a `/`-separated relative path. `Err` names the first directory that
/// could not be read, so the scan is never silently partial.
pub fn find_nested_mount(
    root: &Path,
    device: &dyn Fn(&Metadata) -> Option<u64>,
) -> Result<Option<String>, (String, io::Error)> {
    let Some(root_device) = std::fs::symlink_metadata(root)
        .map_err(|e| (String::new(), e))
        .map(|m| device(&m))?
    else {
        return Ok(None);
    };
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| (rel.clone(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| (rel.clone(), e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let here = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let kind = entry.file_type().map_err(|e| (here.clone(), e))?;
            if !kind.is_dir() {
                continue;
            }
            let meta = std::fs::symlink_metadata(entry.path()).map_err(|e| (here.clone(), e))?;
            if device(&meta).is_some_and(|d| d != root_device) {
                return Ok(Some(here));
            }
            stack.push((entry.path(), here));
        }
    }
    Ok(None)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn temp(label: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-ws-mounts-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // A real mount needs root, so the device comparison is injected: the
    // directory named `mnt` reports a different device than everything else.
    // The scan's own logic (descent, symlinks, ordering, errors) is real.
    fn pretend_mnt_is_a_mount(meta: &Metadata) -> Option<u64> {
        // Inode numbers are unique per filesystem, so the test marks its
        // chosen directory by inode, recorded in `MNT_INODE`.
        let marked = MNT_INODE.load(std::sync::atomic::Ordering::SeqCst);
        Some(if meta.ino() == marked {
            meta.dev() ^ 0xdead
        } else {
            meta.dev()
        })
    }

    static MNT_INODE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_directory_on_another_device_is_found_wherever_it_hides() {
        let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let root = temp("found");
        std::fs::create_dir_all(root.join("a/b/mnt/inner")).unwrap();
        std::fs::create_dir_all(root.join("a/other")).unwrap();
        std::fs::write(root.join("a/b/mnt/inner/data"), "x").unwrap();
        MNT_INODE.store(
            std::fs::metadata(root.join("a/b/mnt")).unwrap().ino(),
            std::sync::atomic::Ordering::SeqCst,
        );
        let found = find_nested_mount(&root, &pretend_mnt_is_a_mount).unwrap();
        assert_eq!(found.as_deref(), Some("a/b/mnt"));
        // With no device mismatch there is nothing to find.
        MNT_INODE.store(0, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            find_nested_mount(&root, &pretend_mnt_is_a_mount).unwrap(),
            None
        );
        assert_eq!(find_nested_mount(&root, &device_of).unwrap(), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn symlinks_are_not_followed_and_unreadable_directories_are_named() {
        use std::os::unix::fs::PermissionsExt;
        let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let root = temp("links");
        let other = temp("links-other");
        std::os::unix::fs::symlink(&other, root.join("link")).unwrap();
        MNT_INODE.store(
            std::fs::metadata(&other).unwrap().ino(),
            std::sync::atomic::Ordering::SeqCst,
        );
        assert_eq!(
            find_nested_mount(&root, &pretend_mnt_is_a_mount).unwrap(),
            None,
            "a link to a foreign directory is a link, not a mount"
        );
        std::fs::create_dir(root.join("sealed")).unwrap();
        std::fs::set_permissions(root.join("sealed"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let readable = std::fs::read_dir(root.join("sealed")).is_ok();
        let outcome = find_nested_mount(&root, &device_of);
        std::fs::set_permissions(root.join("sealed"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        if !readable {
            assert_eq!(outcome.unwrap_err().0, "sealed");
        }
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(other);
    }
}

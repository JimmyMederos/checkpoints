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
//! # Three independent layers, none of which trusts `st_dev` alone
//!
//! A bind mount of a directory from the SAME filesystem has the same
//! `st_dev` as the directory it is mounted under, so a device comparison
//! passes it (that is how the first version of this guard shipped, tested
//! only with an injected device verdict). The scan therefore asks three
//! different questions and refuses on any of them:
//!
//! 1. the kernel's mount table (`/proc/self/mountinfo`, octal escapes
//!    decoded, paths compared canonically): any mount point at or beneath the
//!    root other than the root's own. This is the authority. A table that
//!    cannot be read is a cannot-tell blocker, never "no mounts";
//! 2. per directory, the kernel's own attribute (`statx`
//!    `STATX_ATTR_MOUNT_ROOT`) where it reports one;
//! 3. per directory, `st_dev` against the root's. A directory on another
//!    device that no mount explains is a subvolume (btrfs) or a similar
//!    separate filesystem object: still refused, but named for what it is
//!    (`ws/nested-subvolume`), not called a mount.
//!
//! The delete adds a fourth, the kernel's refusal to cross a mount at all
//! (`openat2` `RESOLVE_NO_XDEV`, see [`super::delete`]), so a mount that
//! appears after this scan is still never entered.
//!
//! The scan uses ordinary path-based calls (it takes no action and shares no
//! result with anything that does, like the ignored-size measurement), never
//! follows a symlink, and reports offenders by relative path. The device
//! comes from `st_dev`, so layer 3 exists on Unix; elsewhere there is no
//! device to compare and no mount table, and the scan finds nothing: a
//! Windows junction or volume mount point is a reparse point, which the
//! backend's no-reparse open refuses to enter and the delete removes as a
//! link without following it.
//!
//! The capture walk that saves the tree does not enter a mount point either
//! (it reads the same table); `ws status` lists the mounts it skipped, and
//! reclaim still refuses on them.

use std::fs::Metadata;
use std::io;
use std::path::Path;

use super::vcs::Blocker;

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

/// Why a directory was reported by the walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// The kernel says it is the root of a mount.
    MountRoot,
    /// Its device differs from the root's.
    Device,
}

/// One directory the walk would not enter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub cause: Cause,
}

/// The most offenders one walk collects before it stops looking for more.
const MAX_HITS: usize = 64;

/// The first directory beneath `root` (by path) whose device differs from
/// the root's, as a `/`-separated relative path. `Err` names a directory
/// that could not be read, so the scan is never silently partial.
pub fn find_nested_mount(
    root: &Path,
    device: &(dyn Fn(&Metadata) -> Option<u64> + Sync),
) -> Result<Option<String>, (String, io::Error)> {
    Ok(find_nested_mounts_with(root, device, &|_| Ok(None))?
        .into_iter()
        .next()
        .map(|hit| hit.path))
}

/// Every directory beneath `root` (up to a cap) that is the root of a mount
/// by the kernel's attribute (`mount_root`) or on another device than the
/// root's (`device`), without entering it, sorted by path. Symlinks are never
/// followed. The directories are read by several threads at once (on a cold
/// cache each one's inode is a disk read); every one is looked at, as
/// before, unless a directory cannot be read or the cap is reached.
pub fn find_nested_mounts_with(
    root: &Path,
    device: &(dyn Fn(&Metadata) -> Option<u64> + Sync),
    mount_root: &(dyn Fn(&Path) -> io::Result<Option<bool>> + Sync),
) -> Result<Vec<Hit>, (String, io::Error)> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    let Some(root_device) = std::fs::symlink_metadata(root)
        .map_err(|e| (String::new(), e))
        .map(|m| device(&m))?
    else {
        return Ok(Vec::new());
    };
    let stack = Mutex::new(vec![(root.to_path_buf(), String::new())]);
    // Directories queued or being read; zero means the walk is done.
    let pending = AtomicUsize::new(1);
    let stop = AtomicBool::new(false);
    let hits: Mutex<Vec<Hit>> = Mutex::new(Vec::new());
    let failed: Mutex<Option<(String, io::Error)>> = Mutex::new(None);
    // One directory: its subdirectories are judged, and the ordinary ones
    // queued.
    let read = |dir: &Path, rel: &str| -> Result<(), (String, io::Error)> {
        let entries = std::fs::read_dir(dir).map_err(|e| (rel.to_string(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| (rel.to_string(), e))?;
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
            let cause = if mount_root(&entry.path())
                .map_err(|e| (here.clone(), e))?
                .unwrap_or(false)
            {
                Some(Cause::MountRoot)
            } else if device(&meta).is_some_and(|d| d != root_device) {
                Some(Cause::Device)
            } else {
                None
            };
            if let Some(cause) = cause {
                // Not entered: whatever is beneath is not this tree's.
                let mut hits = hits.lock().unwrap_or_else(|p| p.into_inner());
                hits.push(Hit { path: here, cause });
                if hits.len() >= MAX_HITS {
                    stop.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                continue;
            }
            pending.fetch_add(1, Ordering::SeqCst);
            stack
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((entry.path(), here));
        }
        Ok(())
    };
    let threads = checkpoint_capture::stat_cache::default_threads().max(1);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let job = stack.lock().unwrap_or_else(|p| p.into_inner()).pop();
                let Some((dir, rel)) = job else {
                    if pending.load(Ordering::SeqCst) == 0 {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_micros(100));
                    continue;
                };
                if let Err(err) = read(&dir, &rel) {
                    stop.store(true, Ordering::SeqCst);
                    failed
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_or_insert(err);
                }
                pending.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    if let Some(err) = failed.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return Err(err);
    }
    let mut hits = hits.into_inner().unwrap_or_else(|p| p.into_inner());
    hits.sort_by(|a, b| a.path.cmp(&b.path));
    hits.truncate(MAX_HITS);
    Ok(hits)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Findings {
    /// Mount points beneath the root (relative, sorted): from the mount
    /// table, plus any the per-directory attribute caught.
    pub mounts: Vec<String>,
    /// Directories on another device that no mount explains.
    pub subvolumes: Vec<String>,
    /// The first directory that could not be read, and why.
    pub unreadable: Option<(String, String)>,
    /// Why the mount table could not be read, if it could not.
    pub table_error: Option<String>,
    /// The tree's own directory is a mount point (the tree bind-mounted onto
    /// itself, a volume mounted at the workspace path): it cannot be renamed
    /// into a trash area, and what is under it is the mount's.
    pub root_is_mount: bool,
}

/// Scan `tree` with all three layers (see the module docs).
pub fn scan_tree(tree: &Path) -> Findings {
    let mut findings = Findings::default();
    match checkpoint_fs::mounts::nested_mounts(tree) {
        Ok(found) => findings.mounts = found,
        Err(err) => findings.table_error = Some(err.to_string()),
    }
    findings.root_is_mount = checkpoint_fs::mounts::is_mount_point(tree).unwrap_or(false);
    match find_nested_mounts_with(tree, &device_of, &|path| {
        checkpoint_fs::mounts::path_is_mount_root(path)
    }) {
        Ok(hits) => {
            for hit in hits {
                if findings.mounts.contains(&hit.path) {
                    continue;
                }
                match hit.cause {
                    Cause::MountRoot => findings.mounts.push(hit.path),
                    Cause::Device => findings.subvolumes.push(hit.path),
                }
            }
        }
        Err((path, err)) => findings.unreadable = Some((path, err.to_string())),
    }
    findings.mounts.sort();
    findings.subvolumes.sort();
    findings
}

fn some_paths(paths: &[String]) -> String {
    let mut shown: Vec<&str> = paths.iter().take(5).map(String::as_str).collect();
    if paths.len() > 5 {
        shown.push("...");
    }
    shown.join(", ")
}

impl Findings {
    /// The refusals the findings imply. `tree_already_unreadable` is true
    /// when the status already reported an unreadable path (one such
    /// blocker is enough).
    pub fn blockers(&self, tree_already_unreadable: bool) -> Vec<Blocker> {
        let mut out = Vec::new();
        if self.root_is_mount {
            out.push(Blocker::verdict(
                "ws/tree-is-mount",
                "the tree's own directory is a mount point (a volume or bind mount at the \
                 workspace path). It cannot be moved into a trash area and what is under it \
                 is the mount's; unmount it first"
                    .to_string(),
            ));
        }
        if !self.mounts.is_empty() {
            out.push(Blocker::verdict(
                "ws/nested-mount",
                format!(
                    "{} {} a mount point (a bind mount, tmpfs, container volume or another \
                     filesystem mounted inside the tree: not this tree's data). Reclaim never \
                     descends into one; unmount it first",
                    some_paths(&self.mounts),
                    if self.mounts.len() == 1 { "is" } else { "are" }
                ),
            ));
        }
        if !self.subvolumes.is_empty() {
            let verb = if self.subvolumes.len() == 1 {
                "is"
            } else {
                "are"
            };
            out.push(Blocker::verdict(
                "ws/nested-subvolume",
                format!(
                    "{} {verb} on a different device than the tree but {verb} not a mount (a \
                     btrfs subvolume or a similar separate filesystem object). Reclaim does not \
                     delete across one; remove or move it first",
                    some_paths(&self.subvolumes),
                ),
            ));
        }
        if let Some(why) = &self.table_error {
            out.push(Blocker::cannot_tell(
                "ws/cannot-tell",
                format!(
                    "the mount table could not be read ({why}), so the tree cannot be shown to \
                     hold no mount points"
                ),
            ));
        }
        if let Some((path, err)) = &self.unreadable {
            if !tree_already_unreadable {
                out.push(Blocker::cannot_tell(
                    "ws/cannot-tell",
                    format!(
                        "{} could not be scanned for mount points: {err}",
                        if path.is_empty() { "the tree" } else { path }
                    ),
                ));
            }
        }
        out
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn temp(label: &str) -> checkpoint_testdir::TestDir {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-ws-mounts-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        checkpoint_testdir::TestDir::adopt(dir)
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
        let _ = std::fs::remove_dir_all(&root);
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
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
    }
}

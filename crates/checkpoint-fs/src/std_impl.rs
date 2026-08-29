//! std-only containment backend for Linux: handle-relative operations via
//! `/proc/self/fd/<fd>/<name>`.
//!
//! Why this works and where it is honest:
//!
//! - Opening `/proc/self/fd/N/name` is the kernel's own handle-relative
//!   resolution: the procfs magic link for `N` resolves to the DIRECTORY the
//!   descriptor pins, so a renamed ancestor after root-open cannot redirect
//!   the lookup (R1) — the descriptor, not the path string, is the authority.
//! - `O_NOFOLLOW` applies to the terminal component of each open; because we
//!   open exactly one component per syscall, every component gets no-follow
//!   semantics (C3) without any emulation loop.
//! - `O_DIRECTORY` type-checks directories at open time; regular-file reads
//!   are re-checked by `fstat` on the returned handle (C4).
//! - Every syscall path is short (`/proc/self/fd/N/<one component>`), so
//!   total relative-path length is not bounded by PATH_MAX the way an
//!   absolute-path walk is.
//!
//! Limits (stated per the unsafe honesty rule U1–U3): this backend uses NO
//! unsafe and NO libc; the open-flag constants below are the Linux stable
//! ABI values written out by hand. It depends on `/proc/self/fd` being
//! mounted, which is universal on real Linux but can be absent in exotic
//! sandboxes — that failure is loud (the root open fails), never silent.
//! On non-Linux Unix there is no std-only openat; that is a cap-std/rustix
//! job and the spike report says so.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use super::{DirEntryInfo, DirHandle, EntryKind, EntryMeta, HandleIdentity, SpecialKind};

/// Classify one `read_dir` entry into the backend's entry-info shape.
fn classify(entry: std::fs::DirEntry) -> DirEntryInfo {
    let kind = match entry.file_type() {
        Ok(ft) => EntryKind::from(ft),
        Err(_) => EntryKind::Unknown,
    };
    DirEntryInfo {
        name: entry.file_name(),
        kind,
    }
}

/// Test-only witness for the incrementality claim of
/// [`StdDir::entries_limited`]: counts dirents actually consumed from the
/// `read_dir` iterator, so a unit test can prove the walk STOPPED at the
/// limit instead of slurping the directory whole.
#[cfg(test)]
pub static ENTRIES_LIMITED_READ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Linux stable-ABI open flags (octal, as in `fcntl.h`). Written out so the
/// backend needs no libc. Getting these wrong is SILENT containment loss:
/// a draft of this file had O_NOFOLLOW = 0o100000 (actually O_LARGEFILE) and
/// the intermediate-symlink escape test caught it. The values are verified
/// behaviorally by the torture suite and textually against the kernel UAPI
/// header in `tests/torture.rs`.
const O_DIRECTORY: i32 = 0o200000;
const O_NOFOLLOW: i32 = 0o400000;
const O_NONBLOCK: i32 = 0o4000;

/// A directory handle pinned by an open descriptor.
pub struct StdDir {
    file: File,
}

impl StdDir {
    /// `/proc/self/fd/<fd>` — this directory, addressable as a path.
    fn self_path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
    }

    /// `/proc/self/fd/<fd>/<name>` — one component relative to this handle.
    fn child_path(&self, name: &OsStr) -> PathBuf {
        let mut p: OsString = self.self_path().into_os_string();
        p.push("/");
        p.push(name);
        PathBuf::from(p)
    }

    fn open_child(&self, name: &OsStr, custom_flags: i32) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(custom_flags)
            .open(self.child_path(name))
    }
}

impl DirHandle for StdDir {
    fn open_root(path: &Path) -> io::Result<Self> {
        // Authority acquisition: the one absolute-path resolution in the
        // crate. Follows a symlinked root path exactly as the JS
        // `path.resolve` + open would; everything after this is
        // handle-relative.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY)
            .open(path)?;
        Ok(StdDir { file })
    }

    fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
        let file = self.open_child(name, O_DIRECTORY | O_NOFOLLOW)?;
        Ok(StdDir { file })
    }

    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        // O_NONBLOCK so a FIFO presented where a regular file is expected
        // cannot hang the open; the type check happens on the handle right
        // after (C4).
        self.open_child(name, O_NOFOLLOW | O_NONBLOCK)
    }

    fn open_file_write(&self, name: &OsStr) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(self.child_path(name))
    }

    fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let md = std::fs::symlink_metadata(self.child_path(name))?;
        let ft = md.file_type();
        // Mode bits masked with MODE_MASK here in the fs layer (the JS
        // capture records `stats.mode & 0o7777`, files-lane.mjs:357,369-371);
        // a write strips setuid/setgid but lstat of an untouched tree can
        // still observe them, so the mask is applied at observation.
        let mode = Some(md.permissions().mode() & crate::rooted::MODE_MASK);
        let special = if ft.is_fifo() {
            Some(SpecialKind::Fifo)
        } else if ft.is_socket() {
            Some(SpecialKind::Socket)
        } else if ft.is_block_device() {
            Some(SpecialKind::BlockDevice)
        } else if ft.is_char_device() {
            Some(SpecialKind::CharacterDevice)
        } else {
            None
        };
        Ok(EntryMeta {
            kind: EntryKind::from(ft),
            len: md.len(),
            mode,
            special,
        })
    }

    fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        std::fs::read_link(self.child_path(name))
    }

    fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(self.self_path())? {
            let entry = entry?;
            out.push(classify(entry));
        }
        Ok(out)
    }

    /// The genuinely incremental enumeration (sixth-audit BLOCKER 2):
    /// `read_dir` is an iterator, so the moment a `(limit + 1)`-th entry
    /// arrives the walk STOPS — at most `limit` entries are ever
    /// materialized, and the listing beyond the limit is never read, no
    /// matter how large the directory really is.
    fn entries_limited(&self, limit: u64) -> io::Result<Vec<DirEntryInfo>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(self.self_path())? {
            let entry = entry?;
            #[cfg(test)]
            ENTRIES_LIMITED_READ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if out.len() as u64 >= limit {
                return Err(io::Error::new(
                    io::ErrorKind::QuotaExceeded,
                    format!(
                        "directory holds more than {limit} entries (limit crossed during enumeration)"
                    ),
                ));
            }
            out.push(classify(entry));
        }
        Ok(out)
    }

    fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        std::fs::create_dir(self.child_path(name))
    }

    fn create_staging(&self, name: &OsStr) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(O_NOFOLLOW)
            .open(self.child_path(name))
    }

    fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        std::fs::rename(self.child_path(from), dest_dir.child_path(to))
    }

    fn rename_noreplace(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        use std::os::fd::AsFd;
        rustix::fs::renameat_with(
            self.file.as_fd(),
            from,
            dest_dir.file.as_fd(),
            to,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)
    }

    fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        std::fs::remove_file(self.child_path(name))
    }

    fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        std::fs::remove_dir(self.child_path(name))
    }

    fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        // symlink(2) creates the link AT the handle-relative path and never
        // resolves `target`; an existing entry at `name` fails EEXIST, so
        // this can never write through anything.
        std::os::unix::fs::symlink(target, self.child_path(name))
    }

    fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        // Open no-follow, then fchmod THE HANDLE: a symlink at `name` fails
        // the open with ELOOP, and an entry swapped in after the open cannot
        // redirect the chmod — the descriptor pins the inode (A3/C3).
        let file = self.open_child(name, O_NOFOLLOW | O_NONBLOCK)?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))
    }

    fn sync_dir(&self) -> io::Result<bool> {
        // fsync on a directory handle is a real POSIX guarantee (R5).
        self.file.sync_all()?;
        Ok(true)
    }

    fn identity(&self) -> io::Result<HandleIdentity> {
        let md = self.file.metadata()?;
        Ok(HandleIdentity {
            device: md.dev(),
            inode: md.ino(),
        })
    }
}

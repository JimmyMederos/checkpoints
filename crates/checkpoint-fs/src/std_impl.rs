//! std-flavored containment backend for Linux: every operation is a
//! descriptor-relative `*at` syscall (via `rustix`, no libc, no unsafe).
//!
//! Why this works and where it is honest:
//!
//! - `openat(dirfd, name, ..)` resolves `name` relative to the DIRECTORY the
//!   descriptor pins, so a renamed ancestor after root-open cannot redirect
//!   the lookup (R1) — the descriptor, not a path string, is the authority.
//! - `O_NOFOLLOW` applies to the terminal component of each open; because
//!   [`DirHandle::open_subdir`] opens exactly one component per syscall,
//!   every component gets no-follow semantics (C3) without any emulation.
//! - [`DirHandle::open_path`] walks SEVERAL components in ONE syscall with
//!   `openat2(RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_BENEATH)`:
//!   the kernel itself refuses any symlink in ANY component (the same
//!   per-component no-follow the loop enforces, but atomic with the walk),
//!   and refuses to leave the starting directory. On a kernel or sandbox
//!   without `openat2` it falls back to the component loop.
//! - `O_DIRECTORY` type-checks directories at open time; regular-file reads
//!   are re-checked by `fstat` on the returned handle (C4).
//!
//! Limits (unsafe honesty rule U1–U3): no unsafe and no libc here; the flag
//! values come from rustix's own audited tables. Directory enumeration alone
//! still goes through `/proc/self/fd/<fd>` because std's `read_dir` has no
//! handle-relative spelling; that failure is loud, never silent.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;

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

/// Latched once the kernel (or a seccomp filter) refuses `openat2`: every
/// later multi-component open takes the component loop directly.
static OPENAT2_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

/// Test hook: force the component-by-component fallback so the suite can
/// prove both paths enforce identical containment. Never set in production.
#[doc(hidden)]
pub static FORCE_COMPONENT_WALK: AtomicBool = AtomicBool::new(false);

/// A directory handle pinned by an open descriptor.
pub struct StdDir {
    file: File,
}

impl StdDir {
    /// `/proc/self/fd/<fd>` — this directory, addressable as a path. Only
    /// enumeration uses it; everything else is a true `*at` syscall.
    fn self_path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
    }

    fn open_child(&self, name: &OsStr, extra: OFlags) -> io::Result<File> {
        let fd = rustix::fs::openat(
            &self.file,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | extra,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(File::from(fd))
    }
}

impl DirHandle for StdDir {
    fn open_root(path: &Path) -> io::Result<Self> {
        // Authority acquisition: the one absolute-path resolution in the
        // crate. Follows a symlinked root path exactly as the JS
        // `path.resolve` + open would; everything after this is
        // handle-relative.
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(StdDir {
            file: File::from(fd),
        })
    }

    fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
        let file = self.open_child(name, OFlags::DIRECTORY | OFlags::NOFOLLOW)?;
        Ok(StdDir { file })
    }

    fn open_path(&self, components: &[&str]) -> io::Result<Self> {
        // One component is already one syscall: no clone-then-descend.
        if let [only] = components {
            return self.open_subdir(OsStr::new(only));
        }
        if components.len() > 1
            && !OPENAT2_UNAVAILABLE.load(Ordering::Relaxed)
            && !FORCE_COMPONENT_WALK.load(Ordering::Relaxed)
        {
            let joined = components.join("/");
            match rustix::fs::openat2(
                &self.file,
                joined.as_str(),
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS | ResolveFlags::BENEATH,
            ) {
                Ok(fd) => {
                    return Ok(StdDir {
                        file: File::from(fd),
                    })
                }
                // Unsupported here: remember it and use the loop.
                Err(Errno::NOSYS | Errno::PERM) => {
                    OPENAT2_UNAVAILABLE.store(true, Ordering::Relaxed);
                }
                // A component does not exist: the final answer, exactly
                // what the loop would report (absence is an answer, C8).
                Err(Errno::NOENT) => return Err(io::Error::from(Errno::NOENT)),
                // Anything else (ELOOP, ENOTDIR, EAGAIN, EINVAL...) is
                // reproduced by the per-component loop, which owns the
                // error vocabulary callers map.
                Err(_) => {}
            }
        }
        let mut dir = self.open_subdir(OsStr::new("."))?;
        for component in components {
            dir = dir.open_subdir(OsStr::new(component))?;
        }
        Ok(dir)
    }

    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        // O_NONBLOCK so a FIFO presented where a regular file is expected
        // cannot hang the open; the type check happens on the handle right
        // after (C4).
        self.open_child(name, OFlags::NOFOLLOW | OFlags::NONBLOCK)
    }

    fn open_file_write(&self, name: &OsStr) -> io::Result<File> {
        let fd = rustix::fs::openat(
            &self.file,
            name,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(File::from(fd))
    }

    fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta> {
        let st = rustix::fs::statat(&self.file, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)?;
        let ft = FileType::from_raw_mode(st.st_mode);
        // Mode bits masked with MODE_MASK here in the fs layer (the JS
        // capture records `stats.mode & 0o7777`, files-lane.mjs:357,369-371);
        // a write strips setuid/setgid but lstat of an untouched tree can
        // still observe them, so the mask is applied at observation.
        let mode = Some(st.st_mode & crate::rooted::MODE_MASK);
        let (kind, special) = match ft {
            FileType::RegularFile => (EntryKind::File, None),
            FileType::Directory => (EntryKind::Dir, None),
            FileType::Symlink => (EntryKind::Symlink, None),
            FileType::Fifo => (EntryKind::Other, Some(SpecialKind::Fifo)),
            FileType::Socket => (EntryKind::Other, Some(SpecialKind::Socket)),
            FileType::BlockDevice => (EntryKind::Other, Some(SpecialKind::BlockDevice)),
            FileType::CharacterDevice => (EntryKind::Other, Some(SpecialKind::CharacterDevice)),
            FileType::Unknown => (EntryKind::Other, None),
        };
        Ok(EntryMeta {
            kind,
            len: st.st_size as u64,
            mode,
            special,
        })
    }

    fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        let target =
            rustix::fs::readlinkat(&self.file, name, Vec::new()).map_err(io::Error::from)?;
        Ok(PathBuf::from(OsString::from_vec(target.into_bytes())))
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
        rustix::fs::mkdirat(&self.file, name, Mode::from_raw_mode(0o777)).map_err(io::Error::from)
    }

    fn create_staging(&self, name: &OsStr) -> io::Result<File> {
        let fd = rustix::fs::openat(
            &self.file,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o666),
        )
        .map_err(io::Error::from)?;
        Ok(File::from(fd))
    }

    fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        rustix::fs::renameat(&self.file, from, &dest_dir.file, to).map_err(io::Error::from)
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
        rustix::fs::unlinkat(&self.file, name, AtFlags::empty()).map_err(io::Error::from)
    }

    fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        rustix::fs::unlinkat(&self.file, name, AtFlags::REMOVEDIR).map_err(io::Error::from)
    }

    fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        // symlinkat(2) creates the link AT the handle-relative name and never
        // resolves `target`; an existing entry at `name` fails EEXIST, so
        // this can never write through anything.
        rustix::fs::symlinkat(target, &self.file, name).map_err(io::Error::from)
    }

    fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        // Open no-follow, then fchmod THE HANDLE: a symlink at `name` fails
        // the open with ELOOP, and an entry swapped in after the open cannot
        // redirect the chmod — the descriptor pins the inode (A3/C3).
        let file = self.open_child(name, OFlags::NOFOLLOW | OFlags::NONBLOCK)?;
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

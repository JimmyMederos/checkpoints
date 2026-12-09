//! std-flavored containment backend for Linux and macOS: every operation is
//! a descriptor-relative `*at` syscall (via `rustix`, no unsafe).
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
//! - [`DirHandle::symlink_metadata`] is ONE `statx(dirfd, name,
//!   AT_SYMLINK_NOFOLLOW)`: type, size, mode and the stat-cache tuple in one
//!   syscall, relative to the handle.
//!
//! The flag values come from rustix's own audited tables. Directory enumeration is
//! `getdents` on a fresh `openat(dirfd, ".")` of the held handle (rustix's
//! `Dir`), never a path string.
//!
//! macOS (Darwin) differs where Linux has a syscall Darwin lacks:
//!
//! - no `openat2`: [`DirHandle::open_path`] is always the component loop,
//!   and [`DirHandle::open_subdir_no_xdev`] opens the one component
//!   no-follow and then compares the device of the HELD child descriptor
//!   with this directory's: another device is a mount (`EXDEV`). The
//!   comparison is about the descriptor that is kept, so a mount placed
//!   over the name afterwards cannot redirect what the caller holds.
//! - no `statx`: metadata is `fstatat(AT_SYMLINK_NOFOLLOW)`, whose Darwin
//!   `stat` carries the birth time.
//! - no `syncfs` (the trait default, `Ok(false)`: writers sync per file) and
//!   no whole-listing `getdents` buffers (`entries_whole` is the default
//!   `None`).
//! - name semantics: APFS and HFS+ exist case-sensitive and case-insensitive;
//!   the directory is asked (`case_probe`), and an inconclusive answer
//!   folds the boundaries. Any other filesystem type is judged by the
//!   strictest rules. Restore uses the APFS-specific `fpathconf` query in
//!   `apfs_case.rs` (the macOS U2 exception).

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
#[cfg(target_os = "linux")]
use rustix::fs::{ResolveFlags, StatxAttributes, StatxFlags};
use rustix::io::Errno;

use super::{
    DirEntryInfo, DirHandle, EntryKind, EntryMeta, HandleIdentity, SpecialKind, StatFacts,
};

/// Latched once `statx` is refused (ENOSYS, or EPERM from an old seccomp
/// filter): every later metadata read uses `fstatat`.
#[cfg(target_os = "linux")]
static STATX_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

fn kind_and_special(mode: u32) -> (EntryKind, Option<SpecialKind>) {
    match FileType::from_raw_mode(mode as rustix::fs::RawMode) {
        FileType::RegularFile => (EntryKind::File, None),
        FileType::Directory => (EntryKind::Dir, None),
        FileType::Symlink => (EntryKind::Symlink, None),
        FileType::Fifo => (EntryKind::Other, Some(SpecialKind::Fifo)),
        FileType::Socket => (EntryKind::Other, Some(SpecialKind::Socket)),
        FileType::BlockDevice => (EntryKind::Other, Some(SpecialKind::BlockDevice)),
        FileType::CharacterDevice => (EntryKind::Other, Some(SpecialKind::CharacterDevice)),
        FileType::Unknown => (EntryKind::Other, None),
    }
}

fn ns(sec: i64, nsec: u32) -> i128 {
    i128::from(sec) * 1_000_000_000 + i128::from(nsec)
}

// Mode bits are masked with MODE_MASK here in the fs layer (`mode & 0o7777`); a write strips
// setuid/setgid but lstat of an untouched tree can still observe them, so
// the mask is applied at observation.
#[cfg(target_os = "linux")]
fn meta_of_statx(stx: &rustix::fs::Statx) -> EntryMeta {
    let st_mode = u32::from(stx.stx_mode);
    let (kind, special) = kind_and_special(st_mode);
    let has_btime = stx.stx_mask & StatxFlags::BTIME.bits() != 0;
    EntryMeta {
        kind,
        len: stx.stx_size,
        mode: Some(st_mode & crate::rooted::MODE_MASK),
        special,
        facts: Some(StatFacts {
            mtime_ns: ns(stx.stx_mtime.tv_sec, stx.stx_mtime.tv_nsec),
            ctime_ns: Some(ns(stx.stx_ctime.tv_sec, stx.stx_ctime.tv_nsec)),
            birth_ns: has_btime.then(|| ns(stx.stx_btime.tv_sec, stx.stx_btime.tv_nsec)),
            inode: Some(stx.stx_ino),
            device: Some(rustix::fs::makedev(stx.stx_dev_major, stx.stx_dev_minor)),
            st_mode: Some(st_mode),
        }),
    }
}

#[cfg(target_os = "linux")]
fn meta_of_stat(st: &rustix::fs::Stat) -> EntryMeta {
    #[allow(clippy::unnecessary_cast)] // st_mode is u16 on some Linux targets
    let st_mode = st.st_mode as u32;
    let (kind, special) = kind_and_special(st_mode);
    EntryMeta {
        kind,
        len: st.st_size as u64,
        mode: Some(st_mode & crate::rooted::MODE_MASK),
        special,
        // No birth time here, so no stamp: the caller asks the platform.
        facts: None,
    }
}

/// Darwin's `stat` carries the birth time, so one `fstatat` gives the whole
/// stamp the stat cache compares.
#[cfg(target_os = "macos")]
fn meta_of_stat(st: &rustix::fs::Stat) -> EntryMeta {
    let st_mode = u32::from(st.st_mode);
    let (kind, special) = kind_and_special(st_mode);
    // A time that does not fit is left out rather than wrapped.
    let time = |sec: i64, nsec: i64| u32::try_from(nsec).ok().map(|nsec| ns(sec, nsec));
    EntryMeta {
        kind,
        len: st.st_size as u64,
        mode: Some(st_mode & crate::rooted::MODE_MASK),
        special,
        facts: time(st.st_mtime, st.st_mtime_nsec).map(|mtime_ns| StatFacts {
            mtime_ns,
            ctime_ns: time(st.st_ctime, st.st_ctime_nsec),
            birth_ns: time(st.st_birthtime, st.st_birthtime_nsec),
            inode: Some(st.st_ino),
            // `as`: the same conversion std's `MetadataExt::dev` makes, so
            // the two compare.
            device: Some(st.st_dev as u64),
            st_mode: Some(st_mode),
        }),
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
#[cfg(target_os = "linux")]
static OPENAT2_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
fn openat2_unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "openat2 is unavailable here (kernel older than 5.6, or a sandbox filter)",
    )
}

/// Test hook: force the component-by-component fallback so the suite can
/// prove both paths enforce identical containment. Never set in production.
#[doc(hidden)]
pub static FORCE_COMPONENT_WALK: AtomicBool = AtomicBool::new(false);

/// The buffers [`DirHandle::entries_whole`] tries, smallest first: 32 KiB
/// (glibc's readdir buffer) holds some 600 short names, 1 MiB some 20 000.
/// Each size twice: a call also ends early, with room left, when a signal
/// is pending (`filldir64` stops after the first entry; a `git` child's
/// SIGCHLD, a tracer's stop), and the next attempt is then usually whole.
#[cfg(target_os = "linux")]
const WHOLE_LISTING_BUFFERS: [usize; 6] =
    [32 << 10, 32 << 10, 256 << 10, 256 << 10, 1 << 20, 1 << 20];

fn entry_kind(file_type: FileType) -> EntryKind {
    match file_type {
        FileType::RegularFile => EntryKind::File,
        FileType::Directory => EntryKind::Dir,
        FileType::Symlink => EntryKind::Symlink,
        FileType::Unknown => EntryKind::Unknown,
        FileType::Fifo | FileType::Socket | FileType::BlockDevice | FileType::CharacterDevice => {
            EntryKind::Other
        }
    }
}

/// A directory handle pinned by an open descriptor.
pub struct StdDir {
    file: File,
    /// Whether a listing has already been started from this handle. Every
    /// `StdDir` owns a private open file description (each constructor
    /// `openat`s one; nothing `dup`s a handle into a second `StdDir`), so
    /// the FIRST listing may read through a plain `dup` of it: no other
    /// reader can share its offset. Any later listing opens a fresh
    /// description instead, so concurrent listings never share one.
    listed: AtomicBool,
}

/// The mount id from a `statx` answer (`Ok(None)`: the kernel left
/// `STATX_MNT_ID` out of the mask), else from fdinfo: when the mask lacks
/// it or `statx` is unavailable (`ENOSYS`, or `EPERM` from a sandbox
/// filter). Any other `statx` error is the answer.
#[cfg(target_os = "linux")]
fn mount_id_from(
    statx: Result<Option<u64>, Errno>,
    fdinfo: impl FnOnce() -> Option<u64>,
) -> io::Result<Option<u64>> {
    match statx {
        Ok(Some(id)) => Ok(Some(id)),
        Ok(None) | Err(Errno::NOSYS | Errno::PERM) => Ok(fdinfo()),
        Err(e) => Err(e.into()),
    }
}

/// The mount id of `file` from `/proc/self/fdinfo/<fd>` (Linux 3.15; the
/// same id as `STATX_MNT_ID`), `None` when it cannot be read.
#[cfg(target_os = "linux")]
fn fdinfo_mount_id(file: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    let text = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).ok()?;
    fdinfo_mnt_id(&text)
}

/// The `mnt_id:` field of a `/proc/<pid>/fdinfo/<fd>` text.
#[cfg(target_os = "linux")]
fn fdinfo_mnt_id(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|value| value.trim().parse().ok())
}

/// Flags for a directory handle used only for `fstat`, `fstatfs` and a
/// further `..`: it needs search permission on the directory but not read
/// permission (a project under a 0711 directory). Linux `O_PATH`, Darwin
/// `O_SEARCH`.
fn search_only() -> OFlags {
    #[cfg(target_os = "linux")]
    let extra = OFlags::PATH;
    // `O_SEARCH` is `O_EXEC | O_DIRECTORY`; rustix does not name `O_EXEC` on
    // Darwin, whose <sys/fcntl.h> defines it as 0x40000000.
    #[cfg(target_os = "macos")]
    let extra = OFlags::from_bits_retain(0x4000_0000);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let extra = OFlags::empty();
    OFlags::DIRECTORY | extra
}

impl StdDir {
    fn new(file: File) -> Self {
        StdDir {
            file,
            listed: AtomicBool::new(false),
        }
    }

    /// Walk this directory's entries with `getdents`, through a fresh
    /// description of the same directory (`openat(fd, ".")`), so concurrent
    /// listings of one handle never share a read offset. Calls `each` for
    /// every entry; it returns `false` to stop early.
    fn for_each_entry(
        &self,
        mut each: impl FnMut(DirEntryInfo) -> io::Result<bool>,
    ) -> io::Result<()> {
        let mut dir = if self.listed.swap(true, Ordering::Relaxed) {
            // A listing was already started here (and may still be running
            // on another thread): never share its offset.
            rustix::fs::Dir::read_from(&self.file).map_err(io::Error::from)?
        } else {
            // First listing of a handle nobody else reads: one `dup`
            // instead of `fcntl(GETFL)` + `openat(".")`.
            rustix::fs::Dir::new(self.file.try_clone()?).map_err(io::Error::from)?
        };
        while let Some(entry) = dir.read() {
            let entry = entry.map_err(io::Error::from)?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let info = DirEntryInfo {
                name: OsString::from_vec(name.to_vec()),
                kind: entry_kind(entry.file_type()),
            };
            if !each(info)? {
                break;
            }
        }
        Ok(())
    }

    /// One attempt at [`DirHandle::entries_whole`] with a `size`-byte
    /// buffer, reading `fd` from its start: `Ok(None)` when the listing took
    /// more than one `getdents`.
    #[cfg(target_os = "linux")]
    fn entries_in_one_call(
        fd: &impl std::os::fd::AsFd,
        size: usize,
    ) -> io::Result<Option<Vec<DirEntryInfo>>> {
        rustix::fs::seek(fd, rustix::fs::SeekFrom::Start(0))?;
        let mut buf = vec![std::mem::MaybeUninit::<u8>::uninit(); size];
        let mut dir = rustix::fs::RawDir::new(fd, &mut buf);
        let mut out = Vec::new();
        while let Some(entry) = dir.next() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                out.push(DirEntryInfo {
                    name: OsString::from_vec(name.to_vec()),
                    kind: entry_kind(entry.file_type()),
                });
            }
            // The first call's entries are all taken: the listing is whole
            // only if the next call finds the end of the directory.
            if dir.is_buffer_empty() {
                return match dir.next() {
                    None => Ok(Some(out)),
                    Some(next) => next.map(|_| None).map_err(io::Error::from),
                };
            }
        }
        Ok(Some(out))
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

#[cfg(target_os = "macos")]
#[path = "std_impl/apfs_case.rs"]
mod apfs_case;

impl StdDir {
    /// Does this directory open a name spelled in another case? Asked of
    /// existing entries whose names have an ASCII letter: look the name up
    /// with every ASCII letter's case flipped. The same file: yes. Another
    /// file, or absent while the original is still there: no. An entry that
    /// vanished between the listing and the lookup is passed over for the
    /// next (a few are tried). Nothing conclusive (no such entry, an empty
    /// directory, an error, every candidate vanishing): `None`, never "no".
    /// Read-only: one directory listing and a few lookups, nothing written.
    fn case_probe(&self) -> Option<bool> {
        const TRIES: usize = 8;
        let entries = self.entries().ok()?;
        let inode = |n: &str| {
            self.symlink_metadata(std::ffi::OsStr::new(n))
                .map(|meta| meta.facts.and_then(|facts| facts.inode))
        };
        let candidates = entries.iter().filter_map(|entry| {
            let name = entry.name.to_str()?;
            let flipped: String = name
                .chars()
                .map(|c| {
                    if c.is_ascii_lowercase() {
                        c.to_ascii_uppercase()
                    } else {
                        c.to_ascii_lowercase()
                    }
                })
                .collect();
            (flipped != name).then(|| (name.to_string(), flipped))
        });
        for (name, flipped) in candidates.take(TRIES) {
            match inode(&flipped) {
                Ok(other) => {
                    return match (inode(&name).ok()?, other) {
                        (Some(a), Some(b)) => Some(a == b),
                        _ => None,
                    };
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => match inode(&name) {
                    // The original is there and its other spelling is not.
                    Ok(_) => return Some(false),
                    // Vanished since the listing: ask the next one.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => return None,
                },
                Err(_) => return None,
            }
        }
        None
    }
}

impl DirHandle for StdDir {
    fn open_root(path: &Path) -> io::Result<Self> {
        // Authority acquisition: the one absolute-path resolution in the
        // crate. Follows a symlinked root path like an ordinary path
        // resolution + open would; everything after this is
        // handle-relative.
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(StdDir::new(File::from(fd)))
    }

    fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
        let file = self.open_child(name, OFlags::DIRECTORY | OFlags::NOFOLLOW)?;
        Ok(StdDir::new(file))
    }

    fn open_parent(&self) -> io::Result<Self> {
        let file = self.open_child(OsStr::new(".."), search_only())?;
        Ok(StdDir::new(file))
    }

    fn open_filesystem_root() -> io::Result<Self> {
        let fd = rustix::fs::openat(
            rustix::fs::CWD,
            "/",
            OFlags::RDONLY | OFlags::CLOEXEC | search_only(),
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(StdDir::new(File::from(fd)))
    }

    /// The mount id: `statx` `STATX_MNT_ID` (Linux 5.8), else the `mnt_id:`
    /// line of `/proc/self/fdinfo/<fd>` (Linux 3.15), which is the same id.
    #[cfg(target_os = "linux")]
    fn mount_tag(&self) -> io::Result<Option<Vec<u8>>> {
        let statx = if STATX_UNAVAILABLE.load(Ordering::Relaxed) {
            Err(Errno::NOSYS)
        } else {
            rustix::fs::statx(&self.file, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID).map(|stx| {
                (stx.stx_mask & StatxFlags::MNT_ID.bits() != 0).then_some(stx.stx_mnt_id)
            })
        };
        if matches!(statx, Err(Errno::NOSYS | Errno::PERM)) {
            STATX_UNAVAILABLE.store(true, Ordering::Relaxed);
        }
        let id = mount_id_from(statx, || fdinfo_mount_id(&self.file))?;
        Ok(id.map(|id| id.to_le_bytes().to_vec()))
    }

    #[cfg(target_os = "macos")]
    fn mount_tag(&self) -> io::Result<Option<Vec<u8>>> {
        let stat = rustix::fs::fstatfs(&self.file).map_err(io::Error::from)?;
        let name: Vec<u8> = stat
            .f_mntonname
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        Ok(Some(name))
    }

    #[cfg(target_os = "linux")]
    fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
        if OPENAT2_UNAVAILABLE.load(Ordering::Relaxed) {
            return Err(openat2_unsupported());
        }
        match rustix::fs::openat2(
            &self.file,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
            ResolveFlags::NO_XDEV
                | ResolveFlags::NO_SYMLINKS
                | ResolveFlags::NO_MAGICLINKS
                | ResolveFlags::BENEATH,
        ) {
            Ok(fd) => Ok(StdDir::new(File::from(fd))),
            Err(Errno::NOSYS | Errno::PERM) => {
                OPENAT2_UNAVAILABLE.store(true, Ordering::Relaxed);
                Err(openat2_unsupported())
            }
            // EXDEV (a mount), ENOENT, ELOOP, ENOTDIR, EACCES...: the
            // caller maps them; none is retried without the guarantee.
            Err(e) => Err(io::Error::from(e)),
        }
    }

    /// Darwin has no `openat2`. Inspect the name without following links
    /// first, so an already-visible mount on another device is refused before
    /// opening it (an open itself can trigger autofs). After opening, check
    /// the held descriptor too: the device may have changed in the meantime,
    /// and `fstatfs`'s mount path catches mounts that share a device number.
    #[cfg(target_os = "macos")]
    fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
        let parent = self.identity()?;
        let entry = rustix::fs::statat(&self.file, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)?;
        if entry.st_dev as u64 != parent.device {
            return Err(io::Error::from(Errno::XDEV));
        }
        match rustix::fs::FileType::from_raw_mode(entry.st_mode) {
            rustix::fs::FileType::Directory => {}
            rustix::fs::FileType::Symlink => return Err(io::Error::from(Errno::LOOP)),
            _ => return Err(io::Error::from(Errno::NOTDIR)),
        }
        #[cfg(feature = "test-directory-sync")]
        crate::directory_sync_test::before_subdir_open(parent, name);
        let child = self.open_subdir(name)?;
        if child.identity()?.device != parent.device {
            return Err(io::Error::from(Errno::XDEV));
        }
        let here = rustix::fs::fstatfs(&self.file).map_err(io::Error::from)?;
        let there = rustix::fs::fstatfs(&child.file).map_err(io::Error::from)?;
        if here.f_mntonname != there.f_mntonname {
            return Err(io::Error::from(Errno::XDEV));
        }
        Ok(child)
    }

    #[cfg(target_os = "linux")]
    fn child_is_mount_root(&self, name: &OsStr) -> io::Result<Option<bool>> {
        // `statx` on the name itself: for a mount point it describes the
        // ROOT of the mounted filesystem, which is the one carrying the
        // attribute. The kernel says whether it knows the attribute at all
        // (older ones leave it out of the mask); then the answer is "can't
        // tell", never "no".
        if STATX_UNAVAILABLE.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match rustix::fs::statx(
            &self.file,
            name,
            AtFlags::SYMLINK_NOFOLLOW,
            StatxFlags::TYPE,
        ) {
            Ok(stx) => Ok(stx
                .stx_attributes_mask
                .contains(StatxAttributes::MOUNT_ROOT)
                .then(|| stx.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))),
            Err(Errno::NOSYS | Errno::PERM) => {
                STATX_UNAVAILABLE.store(true, Ordering::Relaxed);
                Ok(None)
            }
            Err(e) => Err(io::Error::from(e)),
        }
    }

    /// Darwin: the device of the entry itself against this directory's.
    /// Another device: a mount root. The same: not known (`None`), never
    /// "no".
    #[cfg(target_os = "macos")]
    fn child_is_mount_root(&self, name: &OsStr) -> io::Result<Option<bool>> {
        let st = rustix::fs::statat(&self.file, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)?;
        Ok((st.st_dev as u64 != self.identity()?.device).then_some(true))
    }

    fn open_path(&self, components: &[&str]) -> io::Result<Self> {
        // One component is already one syscall: no clone-then-descend.
        if let [only] = components {
            return self.open_subdir(OsStr::new(only));
        }
        #[cfg(target_os = "linux")]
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
                Ok(fd) => return Ok(StdDir::new(File::from(fd))),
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
        // ONE syscall relative to this directory's descriptor, terminal
        // symlink not followed. `statx` carries the birth time the stat
        // cache compares as well as type, size and mode, so a caller that
        // wants a stamp never stats a second time (Darwin's `fstatat` does
        // too).
        #[cfg(target_os = "linux")]
        if !STATX_UNAVAILABLE.load(Ordering::Relaxed) {
            match rustix::fs::statx(
                &self.file,
                name,
                AtFlags::SYMLINK_NOFOLLOW,
                StatxFlags::BASIC_STATS | StatxFlags::BTIME,
            ) {
                Ok(stx) => return Ok(meta_of_statx(&stx)),
                // A kernel (or sandbox filter) without statx: remember it
                // and use plain fstatat, which has no birth time.
                Err(Errno::NOSYS | Errno::PERM) => {
                    STATX_UNAVAILABLE.store(true, Ordering::Relaxed);
                }
                Err(e) => return Err(io::Error::from(e)),
            }
        }
        let st = rustix::fs::statat(&self.file, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)?;
        Ok(meta_of_stat(&st))
    }

    fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        let target =
            rustix::fs::readlinkat(&self.file, name, Vec::new()).map_err(io::Error::from)?;
        Ok(PathBuf::from(OsString::from_vec(target.into_bytes())))
    }

    fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
        let mut out = Vec::new();
        self.for_each_entry(|info| {
            out.push(info);
            Ok(true)
        })?;
        Ok(out)
    }

    /// Each buffer of [`WHOLE_LISTING_BUFFERS`] in turn until one call
    /// holds the whole directory, every attempt through ONE description
    /// rewound to the start (the same descriptors, opens and seeks
    /// whichever attempt succeeds). Any error gives `None` ([`Self::entries`]
    /// reports it).
    #[cfg(target_os = "linux")]
    fn entries_whole(&self) -> Option<Vec<DirEntryInfo>> {
        // The `listed` rule of `for_each_entry`: the first listing of a
        // handle reads through a `dup` of its own description; a later one
        // opens a fresh description, so no two listings share an offset.
        let fd: std::os::fd::OwnedFd = if self.listed.swap(true, Ordering::Relaxed) {
            rustix::fs::openat(
                &self.file,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .ok()?
        } else {
            self.file.try_clone().ok()?.into()
        };
        WHOLE_LISTING_BUFFERS
            .iter()
            .find_map(|&size| Self::entries_in_one_call(&fd, size).ok().flatten())
    }

    /// The genuinely incremental enumeration:
    /// `getdents` is read a buffer at a time, so the moment a
    /// `(limit + 1)`-th entry arrives the walk STOPS — at most `limit`
    /// entries are ever materialized, and the listing beyond the limit is
    /// never read, no matter how large the directory really is.
    fn entries_limited(&self, limit: u64) -> io::Result<Vec<DirEntryInfo>> {
        let mut out = Vec::new();
        self.for_each_entry(|info| {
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
            out.push(info);
            Ok(true)
        })?;
        Ok(out)
    }

    fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        rustix::fs::mkdirat(&self.file, name, Mode::from_raw_mode(0o777)).map_err(io::Error::from)
    }

    fn create_dir_with_mode(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        rustix::fs::mkdirat(
            &self.file,
            name,
            Mode::from_raw_mode((mode & 0o7777) as rustix::fs::RawMode),
        )
        .map_err(io::Error::from)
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

    fn create_file_append(&self, name: &OsStr) -> io::Result<File> {
        let fd = rustix::fs::openat(
            &self.file,
            name,
            OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::CREATE
                | OFlags::EXCL
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o666),
        )
        .map_err(io::Error::from)?;
        Ok(File::from(fd))
    }

    fn create_file_with_mode(&self, name: &OsStr, mode: u32) -> io::Result<File> {
        // One `openat`: the mode rides on the create (minus the umask).
        let fd = rustix::fs::openat(
            &self.file,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode((mode & 0o7777) as rustix::fs::RawMode),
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
        #[cfg(feature = "test-directory-sync")]
        crate::directory_sync_test::before_sync(self)?;
        self.file.sync_all()?;
        Ok(true)
    }

    #[cfg(target_os = "linux")]
    fn sync_filesystem(&self) -> io::Result<bool> {
        // syncfs(2) on the held descriptor: the filesystem this handle is on,
        // never one named by a path. Since Linux 5.8 it also reports a
        // writeback error met by any earlier write on that filesystem.
        rustix::fs::syncfs(&self.file).map_err(io::Error::from)?;
        Ok(true)
    }

    #[cfg(target_os = "macos")]
    fn apfs_name_policy(&self) -> Option<crate::apfs::ApfsNamePolicy> {
        StdDir::apfs_name_policy(self)
    }

    #[cfg(target_os = "macos")]
    fn name_semantics(&self) -> crate::backend::NameSemantics {
        use crate::backend::NameSemantics;
        let Ok(stat) = rustix::fs::fstatfs(&self.file) else {
            return NameSemantics::STRICTEST;
        };
        let type_name: Vec<u8> = stat
            .f_fstypename
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        // APFS and HFS+ come case-sensitive and case-insensitive, both
        // compare names Unicode-normalized; anything else is not judged.
        if !matches!(type_name.as_slice(), b"apfs" | b"hfs") {
            return NameSemantics::STRICTEST;
        }
        match self.case_probe() {
            Some(false) => NameSemantics::default(),
            Some(true) => NameSemantics {
                case_insensitive: true,
                ..NameSemantics::default()
            },
            None => NameSemantics {
                may_fold_case: true,
                ..NameSemantics::default()
            },
        }
    }

    #[cfg(target_os = "linux")]
    fn name_semantics(&self) -> crate::backend::NameSemantics {
        use crate::backend::NameSemantics;
        // A filesystem that cannot be asked is not assumed to be POSIX.
        let Ok(stat) = rustix::fs::fstatfs(&self.file) else {
            return NameSemantics::STRICTEST;
        };
        let by_type = NameSemantics::of_linux_magic(stat.f_type as u32);
        if by_type.folds_boundaries() {
            return by_type;
        }
        // A known POSIX type can still fold HERE: an ext4 / f2fs / tmpfs `+F`
        // directory (Unicode full folding, which the NTFS fold approximates;
        // HAZARDS W24), xfs ascii-ci, zfs casesensitivity, an overlay over
        // any of them. Ask this directory: its casefold flag first.
        const FS_CASEFOLD_FL: u32 = 0x4000_0000;
        let may_fold = NameSemantics {
            may_fold_case: true,
            ..NameSemantics::default()
        };
        match rustix::fs::ioctl_getflags(&self.file) {
            Ok(flags) if flags.bits() & FS_CASEFOLD_FL != 0 => {
                return NameSemantics {
                    case_insensitive: true,
                    ..NameSemantics::default()
                };
            }
            Ok(_) | Err(Errno::NOTTY | Errno::OPNOTSUPP) => {}
            Err(_) => return may_fold,
        }
        // A type that folds only through that flag (ext4, f2fs, tmpfs,
        // btrfs, ramfs, bcachefs) is exact here. One that can fold
        // filesystem-wide (xfs ascii-ci, zfs, overlayfs, ecryptfs) is probed
        // and folds the boundaries when the probe cannot answer.
        if !NameSemantics::linux_type_may_fold(stat.f_type as u32) {
            return NameSemantics::default();
        }
        match self.case_probe() {
            Some(false) => NameSemantics::default(),
            Some(true) => NameSemantics {
                case_insensitive: true,
                ..NameSemantics::default()
            },
            None => may_fold,
        }
    }

    fn identity(&self) -> io::Result<HandleIdentity> {
        let md = self.file.metadata()?;
        Ok(HandleIdentity {
            device: md.dev(),
            inode: md.ino(),
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod case_probe_tests {
    use super::*;

    #[test]
    fn the_fdinfo_mount_id_is_read_and_agrees_with_statx() {
        assert_eq!(
            fdinfo_mnt_id("pos:\t0\nflags:\t02100000\nmnt_id:\t31\nino:\t2\n"),
            Some(31)
        );
        assert_eq!(fdinfo_mnt_id("pos:\t0\nflags:\t0\n"), None);
        // On a search-only (`O_PATH`) handle, as the ancestry walk holds
        // them, fdinfo answers on its own and names the same id as statx.
        let held = StdDir::open_root(&std::env::temp_dir()).unwrap();
        let parent = held.open_parent().unwrap();
        let from_fdinfo = fdinfo_mount_id(&parent.file).expect("fdinfo names a mount");
        if let Ok(stx) =
            rustix::fs::statx(&parent.file, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)
        {
            if stx.stx_mask & StatxFlags::MNT_ID.bits() != 0 {
                assert_eq!(stx.stx_mnt_id, from_fdinfo);
            }
        }
        assert_eq!(
            parent.mount_tag().unwrap(),
            Some(from_fdinfo.to_le_bytes().to_vec())
        );
    }

    #[test]
    fn the_mount_id_falls_back_to_fdinfo_only_when_statx_cannot_say() {
        let fdinfo = || Some(7);
        assert_eq!(mount_id_from(Ok(Some(3)), fdinfo).unwrap(), Some(3));
        // The mask left STATX_MNT_ID out (a kernel before 5.8).
        assert_eq!(mount_id_from(Ok(None), fdinfo).unwrap(), Some(7));
        // statx missing, or refused by a sandbox filter.
        assert_eq!(mount_id_from(Err(Errno::NOSYS), fdinfo).unwrap(), Some(7));
        assert_eq!(mount_id_from(Err(Errno::PERM), fdinfo).unwrap(), Some(7));
        // fdinfo unreadable too: no tag (the walk then refuses).
        assert_eq!(mount_id_from(Ok(None), || None).unwrap(), None);
        // Any other error is the answer, not a reason to guess.
        assert!(mount_id_from(Err(Errno::BADF), fdinfo).is_err());
    }

    fn dir(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("ckpt-probe-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// W24, third review: the probe answered "exact" when it had nothing to
    /// ask (an empty directory, names without an ASCII letter), so an empty
    /// xfs ascii-ci or zfs-insensitive root read as exact. Nothing
    /// conclusive is now `None`, which folds the boundaries on those types.
    #[test]
    fn the_case_probe_never_answers_exact_without_evidence() {
        let probe = |path: &std::path::Path| StdDir::open_root(path).unwrap().case_probe();
        let empty = dir("empty");
        assert_eq!(probe(&empty), None, "an empty directory proves nothing");

        let digits = dir("digits");
        std::fs::write(digits.join("123"), b"x").unwrap();
        std::fs::write(digits.join("4-5_6"), b"x").unwrap();
        assert_eq!(
            probe(&digits),
            None,
            "names without a cased letter prove nothing"
        );

        // On this case-sensitive temp filesystem, evidence says exact.
        let lettered = dir("lettered");
        std::fs::write(lettered.join("Readme.txt"), b"x").unwrap();
        assert_eq!(probe(&lettered), Some(false));
        // Both spellings present as two files: still exact.
        std::fs::write(lettered.join("rEADME.TXT"), b"y").unwrap();
        assert_eq!(probe(&lettered), Some(false));

        for path in [empty, digits, lettered] {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

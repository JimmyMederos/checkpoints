//! The containment backend seam.
//!
//! The spike implements the containment core twice behind [`DirHandle`] —
//! once on plain `std::fs` via `/proc/self/fd` handle-relative paths
//! ([`std_impl`]), once on `cap-std` ([`cap_impl`]) — so the torture suite
//! can run every hostile case against both and the spike report can compare
//! guarantees with evidence. This module is `pub` only so integration tests
//! can parameterize over backends; it is not the proposed public API (see
//! `SPIKE-REPORT.md`).
//!
//! Contract every backend must honor (FS-THREAT-MODEL §2–§3):
//!
//! - every operation resolves `name` relative to THIS opened directory
//!   handle — component-by-component, never by re-resolving an absolute
//!   path string after the root is opened (R1, C2);
//! - `open_subdir` and `open_file` never follow a symlink in the named
//!   (terminal) component (C3);
//! - a renamed or swapped ancestor after root-open cannot redirect any
//!   operation outside the tree the handle pins (R1);
//! - ENOENT surfaces as `Err` with `ErrorKind::NotFound`; the `RootedDir`
//!   layer maps that to *absent* (an answer), never to damage (C8, R3).

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::Path;

/// What a directory entry or lstat turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    /// FIFO, socket, device, or anything else non-regular.
    Other,
    /// The backend could not determine the type cheaply (e.g. `DT_UNKNOWN`
    /// from readdir); callers that care must lstat.
    Unknown,
}

impl EntryKind {
    pub fn describe(self) -> &'static str {
        match self {
            EntryKind::File => "regular file",
            EntryKind::Dir => "directory",
            EntryKind::Symlink => "symlink",
            EntryKind::Other => "special file",
            EntryKind::Unknown => "unknown",
        }
    }
}

impl From<std::fs::FileType> for EntryKind {
    fn from(ft: std::fs::FileType) -> Self {
        if ft.is_file() {
            EntryKind::File
        } else if ft.is_dir() {
            EntryKind::Dir
        } else if ft.is_symlink() {
            EntryKind::Symlink
        } else {
            EntryKind::Other
        }
    }
}

/// lstat-style metadata: type and length, taken without following a terminal
/// symlink (C3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryMeta {
    pub kind: EntryKind,
    pub len: u64,
}

/// A directory entry yielded by enumeration: name plus best-effort type
/// (R3: enumeration is streaming and safe under concurrent mutation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: std::ffi::OsString,
    pub kind: EntryKind,
}

/// Witnessed identity of an opened handle (R2): device + inode on Unix.
/// Volume + file-index is the Windows shape; this spike runs on Linux only
/// and says so in the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleIdentity {
    pub device: u64,
    pub inode: u64,
}

/// One opened directory handle, the unit of containment.
pub trait DirHandle: Sized {
    /// Open the root by ambient path. This is the ONLY operation in the
    /// crate that resolves an absolute path string; it is the authority
    /// acquisition step (§4), equivalent to the JS `path.resolve(root)`.
    fn open_root(path: &Path) -> io::Result<Self>;

    /// Open a direct child directory, no-follow on the named component.
    fn open_subdir(&self, name: &OsStr) -> io::Result<Self>;

    /// Open a direct child for reading: no-follow, non-blocking (a FIFO
    /// must not hang the open), read-only.
    fn open_file(&self, name: &OsStr) -> io::Result<File>;

    /// lstat a direct child (terminal symlink not followed).
    fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta>;

    /// Enumerate this directory's entries.
    fn entries(&self) -> io::Result<Vec<DirEntryInfo>>;

    /// Create a direct child directory.
    fn create_dir(&self, name: &OsStr) -> io::Result<()>;

    /// Create a staging file in this directory: O_CREAT|O_EXCL|O_WRONLY,
    /// no-follow — it must be impossible to stage through an existing link.
    fn create_staging(&self, name: &OsStr) -> io::Result<File>;

    /// Atomically rename `from` in THIS directory to `to` in `dest_dir`.
    /// Both handles pin their directories, so the rename is
    /// destination-local by construction (C7).
    fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()>;

    /// Best-effort removal of a direct child file (staging cleanup).
    fn remove_file(&self, name: &OsStr) -> io::Result<()>;

    /// fsync this directory handle (R5). Returns `Ok(false)` where the
    /// platform cannot sync a directory — the JS `syncDir` no-op on win32,
    /// preserved exactly; on Linux this is `Ok(true)` after a real fsync.
    fn sync_dir(&self) -> io::Result<bool>;

    /// Witness the identity of this handle (R2).
    fn identity(&self) -> io::Result<HandleIdentity>;
}

/// The std-only backend: `/proc/self/fd`-relative opens, no unsafe, no libc.
#[cfg(target_os = "linux")]
#[path = "std_impl.rs"]
pub mod std_impl;

/// The cap-std backend (under evaluation — `rust-campaign/DEPENDENCY_POLICY.md`).
#[path = "cap_impl.rs"]
pub mod cap_impl;

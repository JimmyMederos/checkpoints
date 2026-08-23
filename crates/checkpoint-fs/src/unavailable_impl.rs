//! The platform-availability fallback backend (Gate 2 exit, cross-platform
//! compile subgate): a DirHandle that COMPILES everywhere but REFUSES every
//! operation at runtime.
//!
//! Why this exists: the shipped containment backends are `std_impl`
//! (Linux /proc/self/fd openat) and `windows_impl` (Win32 handles). There is
//! no certified macOS backend yet — Gate 6 requires macOS EVIDENCE before
//! cutover, and a silently-weakened backend would be worse than none. This
//! module gives macOS (and any future platform without a certified backend)
//! a compile-complete type so the whole workspace builds for the platform
//! compile subgates, while every runtime operation fails closed with an
//! error the rooted layer spells `fs/platform-unavailable` — loud, typed,
//! and never pretending.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use super::{DirEntryInfo, DirHandle, EntryMeta, HandleIdentity};

/// Refuse with the platform-gap error. The rooted layer maps ErrorKind::
/// Unsupported to the typed `fs/platform-unavailable` refusal.
fn unavailable(operation: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "{operation}: this platform has no certified checkpoint-fs backend \
             ({SELECTED_ON})"
        ),
    )
}

/// The fail-closed handle. Constructing one succeeds (so types compose);
/// every operation refuses.
pub struct UnavailableDir;

/// Where this backend is selected (documentation constant).
pub const SELECTED_ON: &str = "non-linux non-windows unix (macOS) until a certified backend lands";

impl DirHandle for UnavailableDir {
    fn open_root(_path: &Path) -> io::Result<Self> {
        Ok(UnavailableDir)
    }

    fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
        let _ = name;
        Err(unavailable("open_subdir"))
    }

    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        let _ = name;
        Err(unavailable("open_file"))
    }

    fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta> {
        let _ = name;
        Err(unavailable("symlink_metadata"))
    }

    fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        let _ = name;
        Err(unavailable("read_link"))
    }

    fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
        Err(unavailable("entries"))
    }

    fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        let _ = name;
        Err(unavailable("create_dir"))
    }

    fn create_staging(&self, name: &OsStr) -> io::Result<File> {
        let _ = name;
        Err(unavailable("create_staging"))
    }

    fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        let _ = (from, dest_dir, to);
        Err(unavailable("rename"))
    }

    fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        let _ = name;
        Err(unavailable("remove_file"))
    }

    fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        let _ = (target, name);
        Err(unavailable("create_symlink"))
    }

    fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        let _ = (name, mode);
        Err(unavailable("chmod"))
    }

    fn sync_dir(&self) -> io::Result<bool> {
        Err(unavailable("sync_dir"))
    }

    fn identity(&self) -> io::Result<HandleIdentity> {
        Err(unavailable("identity"))
    }
}

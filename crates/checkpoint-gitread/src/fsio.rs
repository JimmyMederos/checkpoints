//! Every filesystem read the reader does goes through [`Dir`], a thin typed
//! wrapper over `checkpoint-fs`'s directory handle: each component is opened
//! relative to a held handle with no-follow, so a symlink planted anywhere
//! inside a git directory (or the work tree) is refused, never followed.
//!
//! The only ambient-path operation is [`Dir::open_root`], used once for the
//! places git itself redirects by path (including Windows' generated
//! `commondir = ../..`, acquired through an absolute registry pathname).
//! Linked common directories are cross-checked through a no-follow registry
//! entry and work-tree backlink by directory identity in `repo.rs`.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::ops::Deref;
use std::path::Path;

use checkpoint_fs::backend::{DirEntryInfo, DirHandle, EntryMeta};
use checkpoint_fs::{HandleIdentity, PlatformDir, PlatformRootedDir};

use crate::budget::{Budget, Reservation};
use crate::error::{ct, io_err, CannotTell, Reason, Result};

pub(crate) struct Dir {
    h: PlatformDir,
}

/// A file's initialized storage and its call-budget reservation. `storage.len()`
/// is the fixed, admitted allocation request; only `used` bytes are exposed.
/// Allocator rounding is outside the requested-payload accounting contract.
/// Field order drops the storage before releasing its reservation.
#[derive(Debug)]
pub(crate) struct FileBytes {
    storage: Vec<u8>,
    memory: Reservation,
    used: usize,
}

impl Deref for FileBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.storage[..self.used]
    }
}

impl FileBytes {
    /// Move pack-index storage and its original admission into the cache.
    pub(crate) fn into_pack_index(self) -> crate::retained::Charged<Vec<u8>> {
        let Self {
            mut storage,
            memory,
            used,
        } = self;
        storage.truncate(used);
        crate::retained::Charged::new(storage, memory)
    }
}

fn absent(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

/// A no-follow refusal or a non-directory where a directory was required.
fn wrong_type(e: &std::io::Error) -> bool {
    #[cfg(target_os = "linux")]
    const LOOP: i32 = 40;
    #[cfg(target_os = "macos")]
    const LOOP: i32 = 62;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    const LOOP: i32 = i32::MIN;
    matches!(e.raw_os_error(), Some(c) if c == 20 || c == LOOP)
        || e.kind() == std::io::ErrorKind::NotADirectory
}

impl Dir {
    /// The held work-tree handle, cloned (no path is resolved).
    pub fn from_tree(tree: &PlatformRootedDir) -> Result<Dir> {
        let h = tree
            .walk_root()
            .map_err(|e| CannotTell::new(Reason::Io, format!("held tree handle: {e}")))?;
        Ok(Dir { h })
    }

    /// Authority acquisition from an ambient path. Follows symlinks in the
    /// path itself, like any open; used only where git redirects by path.
    pub fn open_root(path: &Path) -> Result<Dir> {
        let h = PlatformDir::open_root(path)
            .map_err(|e| io_err(&e, &format!("open {}", path.display())))?;
        Ok(Dir { h })
    }

    /// A fresh handle to this same directory (used per thread).
    pub fn reopen(&self) -> Result<Dir> {
        let h = self.h.open_path(&[]).map_err(|e| io_err(&e, "reopen"))?;
        Ok(Dir { h })
    }

    pub fn identity(&self) -> Result<HandleIdentity> {
        self.h.identity().map_err(|e| io_err(&e, "identity"))
    }

    /// Open one direct child directory, no-follow. `None` = absent.
    /// A symlink or non-directory there is a refusal.
    pub fn sub(&self, name: &str) -> Result<Option<Dir>> {
        match self.h.open_subdir(OsStr::new(name)) {
            Ok(h) => Ok(Some(Dir { h })),
            Err(e) if absent(&e) => Ok(None),
            Err(e) if wrong_type(&e) => ct(
                Reason::Layout,
                format!("{name:?} is a symlink or not a directory"),
            ),
            Err(e) => Err(io_err(&e, &format!("open directory {name:?}"))),
        }
    }

    /// Like [`Dir::sub`] but absence and wrong type are both `None`: used by
    /// the work-tree pass, where a missing or retyped directory is a finding,
    /// not an error.
    pub fn sub_lenient(&self, name: &OsStr) -> Result<Option<Dir>> {
        match self.h.open_subdir(name) {
            Ok(h) => Ok(Some(Dir { h })),
            Err(e) if absent(&e) || wrong_type(&e) => Ok(None),
            Err(e) => Err(io_err(&e, "open work-tree directory")),
        }
    }

    /// Walk a slash-separated relative path (no `.`/`..`).
    pub fn sub_path(&self, rel: &str) -> Result<Option<Dir>> {
        let mut cur: Option<Dir> = None;
        for part in rel.split('/') {
            check_component(part)?;
            let next = match &cur {
                None => self.sub(part)?,
                Some(d) => d.sub(part)?,
            };
            match next {
                Some(d) => cur = Some(d),
                None => return Ok(None),
            }
        }
        Ok(cur)
    }

    /// The parent directory handle and last component of `rel`.
    fn parent_of<'a>(&self, rel: &'a str) -> Result<Option<(Option<Dir>, &'a str)>> {
        match rel.rsplit_once('/') {
            None => {
                check_component(rel)?;
                Ok(Some((None, rel)))
            }
            Some((dir, last)) => {
                check_component(last)?;
                match self.sub_path(dir)? {
                    Some(d) => Ok(Some((Some(d), last))),
                    None => Ok(None),
                }
            }
        }
    }

    /// lstat of the last component of `rel`. `None` = absent.
    pub fn meta(&self, rel: &str) -> Result<Option<EntryMeta>> {
        let Some((dir, last)) = self.parent_of(rel)? else {
            return Ok(None);
        };
        let d = dir.as_ref().map_or(&self.h, |d| &d.h);
        match d.symlink_metadata(OsStr::new(last)) {
            Ok(m) => Ok(Some(m)),
            Err(e) if absent(&e) => Ok(None),
            Err(e) => Err(io_err(&e, &format!("stat {rel}"))),
        }
    }

    /// Open a regular file for reading. `None` = absent. A symlink, a
    /// directory or a special file there is a refusal. Returns the size from
    /// the opened handle.
    pub fn open_file(&self, rel: &str) -> Result<Option<(File, u64)>> {
        let Some((dir, last)) = self.parent_of(rel)? else {
            return Ok(None);
        };
        let d = dir.as_ref().map_or(&self.h, |d| &d.h);
        let f = match d.open_file(OsStr::new(last)) {
            Ok(f) => f,
            Err(e) if absent(&e) => return Ok(None),
            Err(e) if wrong_type(&e) => {
                return ct(Reason::Layout, format!("{rel} is a symlink"));
            }
            Err(e) => return Err(io_err(&e, &format!("open {rel}"))),
        };
        let md = f
            .metadata()
            .map_err(|e| io_err(&e, &format!("fstat {rel}")))?;
        if !md.is_file() {
            return ct(Reason::Layout, format!("{rel} is not a regular file"));
        }
        Ok(Some((f, md.len())))
    }

    /// Read a whole small file under `cap` bytes. `None` = absent.
    pub fn read(&self, rel: &str, cap: u64, budget: &Budget) -> Result<Option<FileBytes>> {
        let Some((f, len)) = self.open_file(rel)? else {
            return Ok(None);
        };
        read_all(f, len, cap, rel, budget).map(Some)
    }

    /// List a directory under an entry cap. `None` = absent.
    pub fn list(&self, rel: &str, limit: u64) -> Result<Option<Vec<DirEntryInfo>>> {
        let d = if rel.is_empty() {
            self.reopen()?
        } else {
            match self.sub_path(rel)? {
                Some(d) => d,
                None => return Ok(None),
            }
        };
        d.list_here(limit, rel).map(Some)
    }

    pub fn list_here(&self, limit: u64, what: &str) -> Result<Vec<DirEntryInfo>> {
        match self.h.entries_limited(limit) {
            Ok(v) => Ok(v),
            Err(e) if e.kind() == std::io::ErrorKind::QuotaExceeded => ct(
                Reason::BudgetCount,
                format!("directory {what:?} holds more than {limit} entries"),
            ),
            Err(e) => Err(io_err(&e, &format!("list {what:?}"))),
        }
    }

    /// Raw handle operations for the work-tree pass.
    pub fn lstat(&self, name: &OsStr) -> std::io::Result<EntryMeta> {
        self.h.symlink_metadata(name)
    }

    pub fn open_regular(&self, name: &OsStr) -> std::io::Result<File> {
        self.h.open_file(name)
    }

    pub fn read_link(&self, name: &OsStr) -> std::io::Result<std::path::PathBuf> {
        self.h.read_link(name)
    }
}

/// Read an opened file under `cap`, retaining its admitted storage charge.
/// `len` is only a metadata hint: shrinkage and growth are handled explicitly.
pub(crate) fn read_all(
    f: File,
    len: u64,
    cap: u64,
    what: &str,
    budget: &Budget,
) -> Result<FileBytes> {
    read_from(f, len, cap, what, budget)
}

fn size_error(what: &str) -> CannotTell {
    CannotTell::new(
        Reason::BudgetSize,
        format!("{what}: file buffer size is not representable"),
    )
}

/// Allocate a fixed initialized buffer. No read or copy may grow this vector,
/// even if the allocator reports capacity beyond the requested payload.
fn file_storage(size: u64, what: &str, budget: &Budget) -> Result<FileBytes> {
    let n = usize::try_from(size).map_err(|_| size_error(what))?;
    if n > isize::MAX as usize {
        return Err(size_error(what));
    }
    let memory = budget.reserve(size)?;
    let mut storage = Vec::new();
    storage.try_reserve_exact(n).map_err(|_| {
        CannotTell::new(
            Reason::BudgetMemory,
            format!("allocate {size} bytes for {what}"),
        )
    })?;
    storage.resize(n, 0);
    Ok(FileBytes {
        storage,
        memory,
        used: 0,
    })
}

fn read_from(
    mut reader: impl Read,
    len: u64,
    cap: u64,
    what: &str,
    budget: &Budget,
) -> Result<FileBytes> {
    if len > cap {
        return ct(
            Reason::BudgetSize,
            format!("{what} is {len} bytes, over its {cap} byte cap"),
        );
    }
    budget.tick()?;
    let mut bytes = file_storage(len, what, budget)?;
    loop {
        budget.tick()?;
        // A fixed stack probe distinguishes EOF from growth without allocating
        // cap + 1 bytes, including when cap is u64::MAX or the budget is zero.
        let mut probe = [0u8; 1];
        let full = bytes.used == bytes.storage.len();
        let target = if full {
            &mut probe[..]
        } else {
            // Bound work between time checks even for a very large file.
            let end = bytes
                .used
                .saturating_add(128 << 10)
                .min(bytes.storage.len());
            &mut bytes.storage[bytes.used..end]
        };
        let n = match reader.read(target) {
            Ok(0) => return Ok(bytes),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_err(&e, &format!("read {what}"))),
        };
        if !full {
            bytes.used += n;
            continue;
        }
        let old = bytes.storage.len() as u64;
        if old == cap {
            return ct(Reason::BudgetSize, format!("{what} grew past {cap} bytes"));
        }
        let next = old
            .checked_mul(2)
            .map(|n| n.max(1).min(cap))
            .ok_or_else(|| size_error(what))?;
        // Charge the entire replacement while the old allocation is still live.
        // Assignment drops old storage before its reservation (field order).
        let mut replacement = file_storage(next, what, budget)?;
        replacement.storage[..bytes.used].copy_from_slice(&bytes);
        replacement.storage[bytes.used] = probe[0];
        replacement.used = bytes.used + 1;
        bytes = replacement;
    }
}

#[cfg(test)]
#[path = "../tests/unit/fsio.rs"]
mod tests;

/// A component of a fixed relative path inside a git directory.
pub(crate) fn check_component(c: &str) -> Result<()> {
    if c.is_empty() || c == "." || c == ".." || c.contains(['/', '\\', '\0']) {
        return ct(Reason::UnsupportedPath, format!("bad path component {c:?}"));
    }
    Ok(())
}

/// Positioned read that fills `buf` unless the file ends first. Returns the
/// number of bytes read.
pub(crate) fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        let n = read_at_once(f, &mut buf[done..], off + done as u64)?;
        if n == 0 {
            break;
        }
        done += n;
    }
    Ok(done)
}

#[cfg(unix)]
fn read_at_once(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, off)
}

#[cfg(windows)]
fn read_at_once(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(f, buf, off)
}

#[cfg(not(any(unix, windows)))]
fn read_at_once(_f: &File, _buf: &mut [u8], _off: u64) -> std::io::Result<usize> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "positioned reads",
    ))
}

//! LOCK FILES OPENED THROUGH A HELD DIRECTORY.
//!
//! A lock file (such as a store's `restore/restore.guard`) is a plain file
//! that is opened by name and then locked with `flock` / `LockFileEx`. Opened
//! by an ambient path, every directory on the way is resolved again: a
//! symbolic link at `<store>/restore` would make the lock land in whatever
//! directory the link names, and a directory swapped between two opens would
//! make a lock and a later read refer to two different directories. Here
//! every directory component is walked from the held root without following a
//! link (C2/C3), the final name is never followed (`O_NOFOLLOW` /
//! `OBJ_DONT_REPARSE`), a FIFO does not hang the open (`O_NONBLOCK`), and the
//! object opened must be a regular file: a link, a directory, a device or a
//! FIFO is refused `fs/type-mismatch` and nothing behind it is touched.
//! Creation is exclusive and never follows either.

use std::ffi::OsStr;
use std::fs::File;
use std::io;

use checkpoint_format::CheckpointError;

use crate::backend::{DirHandle, EntryKind};
use crate::error::{io as io_err, type_mismatch};
use crate::path::validate_rel_path;

use super::{is_absent, nofollow_refused, RootedDir};

/// How [`RootedDir::open_lock_file`] opens an existing lock file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockOpen {
    /// Read-only: enough for a shared lock, and for an exclusive one wherever
    /// the lock is `flock` (local Unix filesystems) or `LockFileEx`.
    Read,
    /// Read and write.
    ReadWrite,
    /// Read and write where the file is writable, read-only where it is not
    /// (`PermissionDenied`). An exclusive lock on NFS is a byte-range WRITE
    /// lock, granted only on a handle open for writing; a lock file the user
    /// cannot write must still not wedge every command elsewhere.
    ReadWriteOrRead,
}

impl<D: DirHandle> RootedDir<D> {
    /// Open the lock file at `rel` (see the module docs). `Ok(None)`: it, or a
    /// directory on the way to it, is absent. Anything but a regular file at
    /// the name, and a link anywhere on the way, is `fs/type-mismatch`.
    pub fn open_lock_file(
        &self,
        rel: &str,
        how: LockOpen,
    ) -> Result<Option<File>, CheckpointError> {
        self.open_lock_file_with(rel, |dir, name| match how {
            LockOpen::Read => dir.open_file(name),
            LockOpen::ReadWrite => dir.open_file_write(name),
            LockOpen::ReadWriteOrRead => match dir.open_file_write(name) {
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => dir.open_file(name),
                other => other,
            },
        })
    }

    /// Open an existing regular file for a locked read followed by an
    /// append at the kernel's current EOF. Fall back to reading if append
    /// access is denied. Path and type checks match [`Self::open_lock_file`].
    pub fn open_append_lock_file(&self, rel: &str) -> Result<Option<File>, CheckpointError> {
        self.open_lock_file_with(rel, |dir, name| match dir.open_file_read_append(name) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => dir.open_file(name),
            other => other,
        })
    }

    fn open_lock_file_with(
        &self,
        rel: &str,
        open: impl FnOnce(&D, &OsStr) -> io::Result<File>,
    ) -> Result<Option<File>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Ok(None);
        };
        let name = OsStr::new(last);
        let file = match open(&dir, name) {
            Ok(file) => file,
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) if nofollow_refused(&e) => {
                return Err(type_mismatch(rel, "regular file", "symlink"))
            }
            // A directory opened for writing (EISDIR), or a Windows reparse
            // point or directory refused by the open: say what is there.
            Err(e) => {
                return Err(match dir.symlink_metadata(name) {
                    Ok(meta) if meta.kind != EntryKind::File => {
                        type_mismatch(rel, "regular file", meta.kind.describe())
                    }
                    _ => io_err(e, "open lock file", rel),
                })
            }
        };
        let stat = file.metadata().map_err(|e| io_err(e, "fstat", rel))?;
        if stat.is_dir() {
            return Err(type_mismatch(rel, "regular file", "directory"));
        }
        if !stat.is_file() {
            return Err(type_mismatch(rel, "regular file", "special file"));
        }
        Ok(Some(file))
    }

    /// Create the lock file at `rel`, empty, exclusively and without following
    /// anything. `Ok(false)`: the name is taken already (by anything, a link
    /// included: an exclusive create never follows one). Open it afterwards
    /// with [`Self::open_lock_file`], which type-checks whatever is there. A
    /// missing parent directory is an `ENOENT`-coded error.
    pub fn create_lock_file(&self, rel: &str) -> Result<bool, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Err(io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open lock-file parent",
                rel,
            ));
        };
        match dir.create_staging(OsStr::new(last)) {
            Ok(_created) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(io_err(e, "create lock file", rel)),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::LockOpen;
    use crate::PlatformRootedDir;

    fn scratch(tag: &str) -> checkpoint_testdir::TestDir {
        let dir = std::env::temp_dir().join(format!(
            "ckpt-rooted-lock-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        checkpoint_testdir::TestDir::adopt(dir)
    }

    #[test]
    fn a_lock_file_is_created_once_and_opened_in_every_mode() {
        let dir = scratch("plain");
        let root = PlatformRootedDir::open(&dir).unwrap();
        root.ensure_dir_all("d").unwrap();
        for how in [
            LockOpen::Read,
            LockOpen::ReadWrite,
            LockOpen::ReadWriteOrRead,
        ] {
            assert!(root.open_lock_file("d/g", how).unwrap().is_none());
        }
        assert!(root
            .open_lock_file("absent/g", LockOpen::Read)
            .unwrap()
            .is_none());
        assert!(root.create_lock_file("d/g").unwrap());
        assert!(!root.create_lock_file("d/g").unwrap());
        for how in [
            LockOpen::Read,
            LockOpen::ReadWrite,
            LockOpen::ReadWriteOrRead,
        ] {
            assert!(root.open_lock_file("d/g", how).unwrap().is_some());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A link on the way, or at the name, is never followed: refused, and a
    /// create through a link creates nothing behind it.
    #[test]
    fn links_directories_devices_and_fifos_are_refused() {
        let dir = scratch("refused");
        let elsewhere = scratch("refused-target");
        let root = PlatformRootedDir::open(&dir).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("linked")).unwrap();
        std::fs::write(elsewhere.join("g"), b"precious").unwrap();
        for how in [
            LockOpen::Read,
            LockOpen::ReadWrite,
            LockOpen::ReadWriteOrRead,
        ] {
            let error = root.open_lock_file("linked/g", how).unwrap_err();
            assert_eq!(error.code, "fs/type-mismatch", "{}", error.message);
        }
        assert_eq!(
            root.create_lock_file("linked/new").unwrap_err().code,
            "fs/type-mismatch"
        );
        assert!(!elsewhere.join("new").exists());

        std::os::unix::fs::symlink(elsewhere.join("g"), dir.join("link")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("dangling"), dir.join("dangling")).unwrap();
        std::os::unix::fs::symlink("/dev/null", dir.join("null")).unwrap();
        std::fs::create_dir(dir.join("subdir")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            dir.join("fifo"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        // On a thread, under a deadline: a lost `O_NONBLOCK` makes the FIFO
        // open block, and that fails here promptly instead of hanging the
        // suite (as `restore_guard`'s FIFO test does).
        let (done, finished) = std::sync::mpsc::channel();
        let at = dir.to_path_buf();
        std::thread::spawn(move || {
            let root = PlatformRootedDir::open(&at).unwrap();
            for name in ["link", "dangling", "null", "subdir", "fifo"] {
                for how in [
                    LockOpen::Read,
                    LockOpen::ReadWrite,
                    LockOpen::ReadWriteOrRead,
                ] {
                    let error = root.open_lock_file(name, how).unwrap_err();
                    assert_eq!(error.code, "fs/type-mismatch", "{name} {how:?}");
                }
                assert!(!root.create_lock_file(name).unwrap(), "{name}");
            }
            let _ = done.send(());
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("each name is refused without blocking (a FIFO open must not wait)");
        assert!(!elsewhere.join("dangling").exists());
        assert_eq!(std::fs::read(elsewhere.join("g")).unwrap(), b"precious");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }
}

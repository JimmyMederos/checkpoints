//! Opening a LOCK FILE by path without following a link at its final name.
//!
//! A lock file such as `<store>/restore/restore.guard` is a plain file that is
//! opened by name and then locked. If that name is a symbolic link, an
//! ordinary open follows it: a link to a file the user owns would be opened
//! (and, for a write open, could be truncated or created) and a dangling link
//! would have its TARGET CREATED by an open that creates. So a lock file is
//! opened with the final component never followed (`O_NOFOLLOW` on Unix,
//! `FILE_FLAG_OPEN_REPARSE_POINT` on Windows), creation is exclusive
//! (`O_EXCL` / `CREATE_NEW`, which never follows either), and the object
//! that was opened must be a regular file: a link, a device (`/dev/null`), a
//! FIFO or a directory is refused with [`io::ErrorKind::InvalidInput`].
//!
//! This is the one place besides `RootedDir::open` where this crate opens an
//! ambient path, and it only ever opens the final component of a path the
//! caller built from a store root it already holds.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// How to open a lock file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockFileOpen {
    /// An existing file, read-only (enough for a shared lock).
    Read,
    /// An existing file, read and write.
    ReadWrite,
    /// A file that must not exist yet: it is created empty, exclusively.
    Create,
}

fn refused(path: &Path, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{} is {what}, not a regular file; ckpt does not follow it or use it as a lock file",
            path.display()
        ),
    )
}

/// Open `path` as a lock file (see the module docs). An absent file is
/// [`io::ErrorKind::NotFound`] for [`LockFileOpen::Read`] and
/// [`LockFileOpen::ReadWrite`]; one that exists already is
/// [`io::ErrorKind::AlreadyExists`] for [`LockFileOpen::Create`]. A link or
/// anything but a regular file is [`io::ErrorKind::InvalidInput`], whatever the
/// mode (a link is never created through and never opened).
pub fn open_lock_file(path: &Path, how: LockFileOpen) -> io::Result<File> {
    // waits: the open itself, below, is bounded.
    let mut options = OpenOptions::new();
    match how {
        LockFileOpen::Read => options.read(true),
        LockFileOpen::ReadWrite => options.read(true).write(true),
        LockFileOpen::Create => options.read(true).write(true).create_new(true),
    };
    no_follow(&mut options);
    let file = match crate::wait_limit::bounded(|| options.open(path)) {
        Ok(file) => file,
        Err(e) if is_link_refusal(&e) => return Err(refused(path, "a symbolic link")),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && how == LockFileOpen::Create => {
            // Create never follows, so a name that is taken by a link (even a
            // dangling one) says AlreadyExists: say what it is if it is a link.
            return Err(match std::fs::symlink_metadata(path) {
                Ok(meta) if !meta.is_file() || is_link(&meta) => {
                    refused(path, "a symbolic link or another kind of entry")
                }
                _ => e,
            });
        }
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if is_link(&meta) {
        return Err(refused(path, "a link"));
    }
    if !meta.is_file() {
        return Err(refused(path, "a directory, device or other special file"));
    }
    Ok(file)
}

#[cfg(unix)]
fn no_follow(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    // NONBLOCK: opening a FIFO must not wait for a writer.
    options
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
}

#[cfg(windows)]
fn no_follow(options: &mut OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
}

#[cfg(not(any(unix, windows)))]
fn no_follow(_options: &mut OpenOptions) {}

/// `ELOOP`: `O_NOFOLLOW` met a symbolic link at the final component.
#[cfg(unix)]
fn is_link_refusal(e: &io::Error) -> bool {
    e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
}

#[cfg(not(unix))]
fn is_link_refusal(_e: &io::Error) -> bool {
    false
}

#[cfg(windows)]
fn is_link(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_link(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ckpt-lockfile-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_regular_file_opens_and_an_absent_one_is_created_exclusively() {
        let dir = scratch("plain");
        let path = dir.join("g");
        assert_eq!(
            open_lock_file(&path, LockFileOpen::Read)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        open_lock_file(&path, LockFileOpen::Create).unwrap();
        assert_eq!(
            open_lock_file(&path, LockFileOpen::Create)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        open_lock_file(&path, LockFileOpen::Read).unwrap();
        open_lock_file(&path, LockFileOpen::ReadWrite).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_directory_is_not_a_lock_file() {
        let dir = scratch("dir");
        let path = dir.join("g");
        std::fs::create_dir(&path).unwrap();
        for how in [LockFileOpen::Read, LockFileOpen::ReadWrite] {
            let error = open_lock_file(&path, how).unwrap_err();
            // Unix opens a directory read-only and the check refuses it;
            // read-write is refused by the system. Either way: not opened.
            assert!(
                error.kind() == io::ErrorKind::InvalidInput || error.raw_os_error().is_some(),
                "{how:?}: {error}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

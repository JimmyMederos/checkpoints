//! Test scratch directories that remove themselves.
//!
//! A test that needs a directory of its own holds a [`TestDir`]. The
//! directory is removed when the guard drops: when the test returns, and when
//! an assertion fails and the test unwinds (the test profile unwinds, so
//! `Drop` runs). Before it removes anything, it gives back what a test may
//! have taken away: on Unix the owner's read, write and search permissions on
//! every directory inside, on Windows the read-only attribute on every entry.
//! It never follows a symbolic link or a junction, so nothing outside the
//! directory is touched.
//!
//! What a guard cannot remove (a mount left in the tree, a file owned by
//! another account) is named on standard error, so a leak is easy to find.
#![forbid(unsafe_code)]

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// A directory removed, with everything in it, when this guard drops.
pub struct TestDir {
    path: PathBuf,
    keep_on_failure: bool,
}

impl TestDir {
    /// Create a fresh directory `<temp>/<prefix>-<pid>-<n>-<nanos>`, where
    /// `<temp>` is [`std::env::temp_dir`] and `<n>` counts the directories
    /// this process has made, so two tests never get the same one.
    pub fn new(prefix: &str) -> TestDir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}-{nanos}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        if let Err(err) = fs::create_dir_all(&path) {
            panic!("cannot create test directory {}: {err}", path.display());
        }
        TestDir::adopt(path)
    }

    /// Take charge of `path`: whatever is there when the guard drops is
    /// removed. It creates nothing, so a test keeps making its directory
    /// exactly as it did; call this right after, before anything can fail.
    pub fn adopt(path: impl Into<PathBuf>) -> TestDir {
        TestDir {
            path: path.into(),
            keep_on_failure: false,
        }
    }

    /// Keep the directory when the test fails (the guard drops while the
    /// thread panics), for a diagnosis; its path is printed. A passing test
    /// still removes it.
    pub fn keep_on_failure(mut self) -> TestDir {
        self.keep_on_failure = true;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

// Only a borrowed guard converts: a function taking `impl AsRef<Path>` would
// otherwise take the guard by value and remove the directory as it returns,
// while the test still uses it. `f(&dir)` compiles; `f(dir)` does not.
impl AsRef<Path> for &TestDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<OsStr> for &TestDir {
    fn as_ref(&self) -> &OsStr {
        self.path.as_os_str()
    }
}

impl fmt::Debug for TestDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TestDir").field(&self.path).finish()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if self.keep_on_failure && std::thread::panicking() {
            eprintln!("test failed; kept {} for diagnosis", self.path.display());
            return;
        }
        if let Err(err) = remove_tree(&self.path) {
            eprintln!(
                "cannot remove test directory {}: {err}",
                self.path.display()
            );
        }
    }
}

/// Remove `path`: a directory with everything in it, or a single file or
/// link, first giving back the permissions a test may have taken away (see
/// the crate documentation). A path that does not exist is already removed.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    if remove_once(path).is_ok() {
        return Ok(());
    }
    restore_access(path);
    remove_once(path)
}

fn remove_once(path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        // waits: only on a test's own scratch, which no other program leases.
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        // waits: only on a test's own scratch, which no other program leases.
        Ok(_) => fs::remove_file(path),
        Err(err) => Err(err),
    };
    match removed {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Give back access to `path` and, for a directory, to everything below it,
/// without following a link.
fn restore_access(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    let is_dir = meta.is_dir();
    make_removable(path, meta.permissions(), is_dir);
    if is_dir {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                restore_access(&entry.path());
            }
        }
    }
}

/// Unix: a directory needs the owner's read and search bits to be listed and
/// the write bit for its entries to be removed. A file's own mode does not
/// matter for its removal.
#[cfg(unix)]
fn make_removable(path: &Path, mut perms: fs::Permissions, is_dir: bool) {
    use std::os::unix::fs::PermissionsExt;
    if is_dir && perms.mode() & 0o700 != 0o700 {
        perms.set_mode(perms.mode() | 0o700);
        let _ = fs::set_permissions(path, perms);
    }
}

/// Windows: an entry with the read-only attribute cannot be removed.
#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)] // Windows only: the attribute.
fn make_removable(path: &Path, mut perms: fs::Permissions, _is_dir: bool) {
    if perms.readonly() {
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
}

#[cfg(not(any(unix, windows)))]
fn make_removable(_path: &Path, _perms: fs::Permissions, _is_dir: bool) {}

/// Change one byte of every copy of `bytes` that the store has, loose or in a
/// pack. Returns how many there were.
pub fn damage_stored(store: &Path, bytes: &[u8]) -> usize {
    holders(store, bytes, |path, mut held, at| {
        held[at] ^= 0xff;
        // waits: only on a test's own scratch, which no other program leases.
        fs::write(path, held)
    })
}

/// Delete every file that has `bytes` in it: a loose object, or a whole pack.
pub fn remove_stored(store: &Path, bytes: &[u8]) -> usize {
    // waits: only on a test's own scratch, which no other program leases.
    holders(store, bytes, |path, _, _| fs::remove_file(path))
}

fn holders(
    store: &Path,
    bytes: &[u8],
    act: impl Fn(&Path, Vec<u8>, usize) -> std::io::Result<()>,
) -> usize {
    let mut found = 0;
    let mut dirs = vec![store.join("objects")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            // waits: only on a test's own scratch, which no other program leases.
            let held = fs::read(&path).unwrap();
            if let Some(at) = held.windows(bytes.len()).position(|part| part == bytes) {
                act(&path, held, at).unwrap();
                found += 1;
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_goes_when_the_guard_drops() {
        let dir = TestDir::new("ckpt-testdir-drop");
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::write(dir.join("a/b/f"), b"x").unwrap();
        let path = dir.to_path_buf();
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn a_directory_goes_when_the_test_panics() {
        let mut kept = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let dir = TestDir::new("ckpt-testdir-panic");
            kept = Some(dir.to_path_buf());
            panic!("an assertion failed");
        }));
        assert!(result.is_err());
        assert!(!kept.unwrap().exists());
    }

    #[test]
    fn keep_on_failure_keeps_it_only_on_failure() {
        let mut path = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let dir = TestDir::new("ckpt-testdir-keep").keep_on_failure();
            path = Some(dir.to_path_buf());
            panic!("an assertion failed");
        }));
        assert!(result.is_err());
        let path = path.unwrap();
        assert!(path.is_dir());
        drop(TestDir::adopt(&path));
        assert!(!path.exists());

        let dir = TestDir::new("ckpt-testdir-keep").keep_on_failure();
        let path = dir.to_path_buf();
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn a_file_goes_too() {
        let path = std::env::temp_dir().join(format!("ckpt-testdir-file-{}", std::process::id()));
        fs::write(&path, b"x").unwrap();
        drop(TestDir::adopt(&path));
        assert!(fs::symlink_metadata(&path).is_err());
    }

    #[test]
    fn a_missing_directory_is_already_removed() {
        let dir = TestDir::new("ckpt-testdir-missing");
        fs::remove_dir(&dir).unwrap();
        remove_tree(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directories_without_permissions_are_removed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new("ckpt-testdir-perms");
        let locked = dir.join("locked");
        let unlisted = dir.join("unlisted");
        fs::create_dir_all(locked.join("inner")).unwrap();
        fs::write(locked.join("inner/f"), b"x").unwrap();
        fs::create_dir(&unlisted).unwrap();
        fs::write(unlisted.join("f"), b"x").unwrap();
        fs::set_permissions(locked.join("inner"), fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&unlisted, fs::Permissions::from_mode(0o300)).unwrap();
        let path = dir.to_path_buf();
        drop(dir);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_directory_is_not_followed() {
        use std::os::unix::fs::PermissionsExt;
        let outside = TestDir::new("ckpt-testdir-outside");
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o500)).unwrap();
        let dir = TestDir::new("ckpt-testdir-link");
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        drop(dir);
        let mode = fs::metadata(&outside).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o500);
    }

    #[cfg(windows)]
    #[test]
    fn read_only_entries_are_removed() {
        let dir = TestDir::new("ckpt-testdir-readonly");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let file = sub.join("f");
        fs::write(&file, b"x").unwrap();
        let lone = dir.join("lone");
        fs::write(&lone, b"x").unwrap();
        for path in [&file, &sub, &lone] {
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_readonly(true);
            fs::set_permissions(path, perms).unwrap();
        }
        remove_tree(&lone).unwrap();
        assert!(fs::symlink_metadata(&lone).is_err());
        let path = dir.to_path_buf();
        drop(dir);
        assert!(!path.exists());
    }
}

use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use checkpoint_fs::PlatformRootedDir;

use super::MARKER_FILE;

const EXCLUDE: &str = "info/exclude";

#[cfg(all(test, unix))]
thread_local! {
    pub(super) static BEFORE_APPEND: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// Best effort: obtain Git's shared exclude path, then operate on it
/// without following links below the repository's administration directory.
pub(crate) fn exclude_marker_from_git(tree: &Path) -> Option<bool> {
    match std::fs::symlink_metadata(tree.join(".git")) {
        Ok(_) => Some(append_marker(tree).is_some()),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(_) => Some(false),
    }
}

fn append_marker(tree: &Path) -> Option<()> {
    let path = crate::git::run(tree, &["rev-parse", "--git-path", EXCLUDE]).ok()?;
    // Git terminates the path with a newline. Whitespace in the path is data.
    let path = path.strip_suffix(b"\n")?;
    #[cfg(windows)]
    let path = path.strip_suffix(b"\r").unwrap_or(path);
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        Path::new(std::ffi::OsStr::from_bytes(path))
    };
    #[cfg(not(unix))]
    let path = Path::new(std::str::from_utf8(path).ok()?);
    if !path.ends_with(EXCLUDE) {
        return None;
    }
    let admin = tree.join(path.parent()?.parent()?);
    let root = PlatformRootedDir::open(&admin).ok()?;
    let mut file = match root.open_append_lock_file(EXCLUDE).ok()? {
        Some(file) => file,
        None => {
            root.ensure_dir_all("info").ok()?;
            root.create_lock_file(EXCLUDE).ok()?;
            root.open_append_lock_file(EXCLUDE).ok()??
        }
    };
    // Linked worktrees and separate stores can update this same file.
    // Check and append while holding its lock, through the same handle.
    file.try_lock().ok()?;
    let mut current = Vec::new();
    file.read_to_end(&mut current).ok()?;
    if current.split(|&b| b == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        line.strip_prefix(MARKER_FILE.as_bytes())
            .is_some_and(|trailing| trailing.iter().all(|&b| b == b' '))
    }) {
        return Some(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata().ok()?.nlink() != 1 {
            return None;
        }
    }
    let newline: &[u8] = match current.iter().rposition(|&b| b == b'\n') {
        Some(at) if at > 0 && current[at - 1] == b'\r' => b"\r\n",
        _ => b"\n",
    };
    let separator = if current.is_empty() || current.ends_with(b"\n") {
        b"".as_slice()
    } else {
        newline
    };
    let suffix = [separator, MARKER_FILE.as_bytes(), newline].concat();
    #[cfg(all(test, unix))]
    if let Some(append) = BEFORE_APPEND.with(std::cell::Cell::take) {
        append();
    }
    // Other Git processes need not take our lock. The append handle places
    // this single write after any bytes they added since our read.
    (file.write(&suffix).ok()? == suffix.len()).then_some(())
}

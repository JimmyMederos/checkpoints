//! The `locked` file by which an operation knows the registration it
//! published: finding it, and taking it away again.

use std::path::{Path, PathBuf};

use super::fail;
use crate::register::gitio::{self, Answer};

/// Is `text` (a `locked` file's content) exactly `lock`, as ckpt writes it
/// (`ckpt <nonce>\n`; git's `worktree lock --reason` writes no newline)?
/// Nothing else is ckpt's: no other whitespace is forgiven.
pub(crate) fn is_lock(text: &str, lock: &str) -> bool {
    text.strip_suffix('\n')
        .map(|t| t.strip_suffix('\r').unwrap_or(t))
        .unwrap_or(text)
        == lock
}

/// What an entry of `<common>/worktrees` is: a directory (`Yes`), anything
/// else (`No`), or a stat that failed (`Unknown`: never taken for "not a
/// directory").
pub(super) fn entry_is_dir(path: &Path) -> Answer<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Answer::Yes(()),
        Ok(_) => Answer::No,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Answer::No,
        Err(e) => Answer::Unknown(fail("looking at", path, e)),
    }
}

/// Every entry of `<common>/worktrees` whose `locked` is exactly `lock`,
/// whether or not its other files parse (review 2, finding 3). Unknown: the
/// directory, an entry, or an entry's `locked`, cannot be read.
pub(crate) fn find_by_lock(common: &Path, lock: &str) -> Answer<Vec<PathBuf>> {
    let dir = common.join("worktrees");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Answer::Yes(Vec::new()),
        Err(e) => return Answer::Unknown(fail("listing", &dir, e)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return Answer::Unknown(fail("listing", &dir, e)),
        };
        match entry_is_dir(&entry.path()) {
            Answer::Yes(()) => {}
            // A non-directory entry has no `locked`: not ours.
            Answer::No => continue,
            Answer::Unknown(why) => return Answer::Unknown(why),
        }
        match gitio::read_small(&entry.path().join("locked")) {
            Ok(Some(text)) if is_lock(&text, lock) => out.push(entry.path()),
            Ok(_) => {}
            Err(why) => return Answer::Unknown(why),
        }
    }
    out.sort();
    Answer::Yes(out)
}

/// [`find_by_lock`] for an operation that recorded the id `wid` before it
/// published, and the registrations that could not be read.
///
/// On Windows a program can keep a file from being read for as long as a wait
/// lasts. Its own registration is waited for; the others are only looked at,
/// because they are somebody else's, and one that cannot be read is told, not
/// taken for an unanswered question.
pub(crate) fn find_own(
    common: &Path,
    wid: &str,
    lock: &str,
) -> (Answer<Vec<PathBuf>>, Vec<PathBuf>) {
    if !cfg!(windows) || wid.is_empty() {
        return (find_by_lock(common, lock), Vec::new());
    }
    let dir = common.join("worktrees");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (Answer::Yes(Vec::new()), Vec::new())
        }
        Err(e) => return (Answer::Unknown(fail("listing", &dir, e)), Vec::new()),
    };
    let own = dir.join(wid);
    let (mut found, mut unread) = (Vec::new(), Vec::new());
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => return (Answer::Unknown(fail("listing", &dir, e)), unread),
        };
        let mine = checkpoint_fs::ntfs::same_path(&path, &own);
        match entry_is_dir(&path) {
            Answer::Yes(()) => {}
            Answer::No => continue,
            Answer::Unknown(why) if mine => return (Answer::Unknown(why), unread),
            Answer::Unknown(_) => {
                unread.push(path);
                continue;
            }
        }
        let read = || gitio::read_small(&path.join("locked"));
        let text = if mine {
            read()
        } else {
            checkpoint_fs::wait_limit::without_waiting(read)
        };
        match text {
            Ok(Some(text)) if is_lock(&text, lock) => found.push(path),
            Ok(_) => {}
            Err(why) if mine => return (Answer::Unknown(why), unread),
            Err(_) => unread.push(path),
        }
    }
    found.sort();
    (Answer::Yes(found), unread)
}

/// Remove `<admin>/locked` when its content is exactly `lock` (step 10, and
/// every release). `Ok(false)`: it carries no such lock (already gone).
pub(crate) fn release_lock(admin: &Path, lock: &str) -> Result<bool, String> {
    let path = admin.join("locked");
    match gitio::read_small(&path)? {
        Some(text) if is_lock(&text, lock) => {}
        _ => return Ok(false),
    }
    match checkpoint_fs::wait_limit::bounded(|| std::fs::remove_file(&path)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(fail("removing", &path, e)),
    }
}

/// The command that removes ckpt's own lock by hand, for when ckpt could
/// not (the only shell command any of this prints).
pub(crate) fn release_lock_command(admin: &Path) -> String {
    let lock = checkpoint_format::shell_quote(&admin.join("locked").to_string_lossy());
    if cfg!(windows) {
        // A folder that took its place is not removed, and nothing is asked.
        format!("[IO.File]::Delete({lock})")
    } else {
        format!("rm -- {lock}")
    }
}

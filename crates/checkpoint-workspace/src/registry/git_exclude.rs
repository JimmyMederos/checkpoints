use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use checkpoint_fs::PlatformRootedDir;

use super::MARKER_FILE;

const EXCLUDE: &str = "info/exclude";
/// The most of `info/exclude` read to look for the marker line.
const EXCLUDE_LIMIT: u64 = 1 << 20;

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
    #[cfg(windows)]
    if !named_without_a_link(tree, &admin) {
        return None;
    }
    let root = PlatformRootedDir::open(&admin).ok()?;
    append_marker_at(&root, false).ok()
}

/// `.git` is the folder's own, or a file that names where Git keeps it, and no
/// step of either way is a link: the line would go into a repository that
/// somebody else pointed the folder at. (A worktree's file names a folder of
/// the repository it belongs to, whose `commondir` names the repository, which
/// is where its exclude file is.) A separator at the end of a step does not
/// lead through a link: Windows still answers for the link.
#[cfg(windows)]
fn named_without_a_link(tree: &Path, admin: &Path) -> bool {
    let no_link = |path: &Path| {
        path.ancestors()
            .take_while(|at| at.parent().is_some())
            .all(|at| std::fs::symlink_metadata(at).is_ok_and(|meta| !meta.is_symlink()))
    };
    let read = |dir: &Path, name: &str| -> Option<Option<String>> {
        let dir = PlatformRootedDir::open(dir).ok()?;
        let bytes = dir.read_file_bounded(name, GIT_FILE).ok()?;
        bytes
            .map(|bytes| Some(String::from_utf8(bytes).ok()?.trim().to_string()))
            .map_or(Some(None), |text| text.map(Some))
    };
    let own = tree.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&own) else {
        return false;
    };
    if meta.is_symlink() {
        return false;
    }
    let mut dir = own;
    if meta.is_file() {
        let Some(Some(text)) = read(tree, ".git") else {
            return false;
        };
        let Some(named) = text.strip_prefix("gitdir:") else {
            return false;
        };
        dir = tree.join(named.trim());
        if !no_link(&dir) {
            return false;
        }
    }
    // Git answers with the real path of what this names.
    let common = match read(&dir, "commondir") {
        None => return false,
        Some(common) => common,
    };
    common.is_none_or(|common| no_link(&dir.join(common))) && no_link(admin)
}

/// The most of a `.git` or a `commondir` file that is read.
#[cfg(windows)]
const GIT_FILE: checkpoint_fs::ByteBudget = checkpoint_fs::ByteBudget {
    role: "git-file",
    bytes: 64 * 1024,
};

/// Add the marker line to `info/exclude` below the Git directory `root`
/// holds, unless a line already names it. The check and the append run under
/// the file's lock, through one append handle, and the file's bytes are
/// compared as bytes: it may hold any encoding. A file with more than one
/// link is left alone. `durable`: wait for the lock instead of giving up, and
/// sync the line once it is written.
pub(crate) fn append_marker_at(root: &PlatformRootedDir, durable: bool) -> Result<(), String> {
    let why = |err: checkpoint_format::CheckpointError| err.to_string();
    let mut created = false;
    let mut file = match root.open_append_lock_file(EXCLUDE).map_err(why)? {
        Some(file) => file,
        None => {
            root.ensure_dir_all("info").map_err(why)?;
            created = root.create_lock_file(EXCLUDE).map_err(why)?;
            root.open_append_lock_file(EXCLUDE)
                .map_err(why)?
                .ok_or_else(|| format!("{EXCLUDE} disappeared"))?
        }
    };
    // A file made here is durable by name whatever comes next (another
    // writer may add the marker first).
    if durable && created {
        root.sync_directory("info").map_err(why)?;
    }
    // Linked worktrees and separate stores can update this same file.
    // Check and append while holding its lock, through the same handle.
    if durable {
        file.lock()
    } else {
        file.try_lock().map_err(std::io::Error::from)
    }
    .map_err(|err| format!("locking {EXCLUDE}: {err}"))?;
    let mut current = Vec::new();
    (&mut file)
        .take(EXCLUDE_LIMIT + 1)
        .read_to_end(&mut current)
        .map_err(|err| format!("reading {EXCLUDE}: {err}"))?;
    if current.len() as u64 > EXCLUDE_LIMIT {
        return Err(format!("{EXCLUDE} is larger than {EXCLUDE_LIMIT} bytes"));
    }
    if current.split(|&b| b == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        line.strip_prefix(MARKER_FILE.as_bytes())
            .is_some_and(|trailing| trailing.iter().all(|&b| b == b' '))
    }) {
        return Ok(());
    }
    #[cfg(any(unix, windows))]
    {
        #[cfg(unix)]
        let links = file
            .metadata()
            .map(|meta| std::os::unix::fs::MetadataExt::nlink(&meta));
        #[cfg(windows)]
        let links = checkpoint_fs::windows_file_links(&file);
        let links = links.map_err(|err| format!("reading {EXCLUDE}: {err}"))?;
        if links != 1 {
            return Err(format!("{EXCLUDE} has {links} links"));
        }
    }
    let newline: &[u8] = match current.iter().rposition(|&b| b == b'\n') {
        Some(at) if at > 0 && current[at - 1] == b'\r' => b"\r\n",
        _ => b"\n",
    };
    let suffix = [newline, MARKER_FILE.as_bytes(), newline].concat();
    #[cfg(all(test, unix))]
    if let Some(append) = BEFORE_APPEND.with(std::cell::Cell::take) {
        append();
    }
    // Other Git processes need not take our lock. The append handle places
    // this single write after any bytes they added since our read. The leading
    // newline separates our entry even if those bytes did not end a line.
    match file.write(&suffix) {
        Ok(n) if n == suffix.len() => {}
        Ok(n) => return Err(format!("appending to {EXCLUDE}: wrote {n} bytes")),
        Err(err) => return Err(format!("appending to {EXCLUDE}: {err}")),
    }
    if durable {
        // `F_FULLFSYNC` on macOS.
        checkpoint_fs::sync_regular_file(&file)
            .map_err(|err| format!("syncing {EXCLUDE}: {err}"))?;
    }
    Ok(())
}

use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_fs::PlatformRootedDir;

use super::MARKER_FILE;

const EXCLUDE: &str = "info/exclude";
/// The most of `info/exclude` read to look for the line.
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

/// Does Git leave `path` alone: a rule ignores it, and it is not tracked? Also
/// `true` where Git has no working tree.
pub fn git_ignores(path: &Path) -> Result<bool, String> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Err(format!(
            "{} has no name that Git can be asked about",
            path.display()
        ));
    };
    let args = ["check-ignore", "-q", "--", &format!("./{name}")];
    Ok(ignores(dir, &args)?.unwrap_or(true))
}

fn append_marker(tree: &Path) -> Option<()> {
    append_line(tree, MARKER_FILE.as_bytes()).ok()
}

/// Git ends each path it answers with a newline. Whitespace in a path is data.
fn answered(out: &[u8]) -> Option<&[u8]> {
    let path = out.strip_suffix(b"\n")?;
    #[cfg(windows)]
    let path = path.strip_suffix(b"\r").unwrap_or(path);
    Some(path)
}

/// Add `line` to the `info/exclude` that Git reads for the working tree whose
/// top is `tree`: the common one, for a linked worktree.
fn append_line(tree: &Path, line: &[u8]) -> Result<(), String> {
    let path =
        crate::git::run(tree, &["rev-parse", "--git-path", EXCLUDE]).map_err(|err| err.reason())?;
    let admin = exclude_admin(tree, &path)
        .ok_or_else(|| format!("the repository's {EXCLUDE} is not where it can be added to"))?;
    let root = PlatformRootedDir::open(&admin).map_err(|err| err.to_string())?;
    append_line_at(&root, line, false)
}

fn exclude_admin(tree: &Path, answer: &[u8]) -> Option<PathBuf> {
    let path = answered(answer)?;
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
    Some(admin)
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

/// [`append_line_at`] for the marker.
#[cfg(target_os = "macos")]
pub(crate) fn append_marker_at(root: &PlatformRootedDir, durable: bool) -> Result<(), String> {
    append_line_at(root, MARKER_FILE.as_bytes(), durable)
}

/// What a write through a handle that was opened to read fails with on Unix.
const EBADF: i32 = 9;

/// How long a writer that does not have to be durable waits for another ckpt
/// that is adding a line.
const EXCLUDE_WAIT: Duration = Duration::from_secs(1);

fn lock_briefly(file: &std::fs::File) -> std::io::Result<()> {
    let began = Instant::now();
    loop {
        match file.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) if began.elapsed() < EXCLUDE_WAIT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other.map_err(std::io::Error::from),
        }
    }
}

/// Add `line` to `info/exclude` below the Git directory `root`
/// holds, unless the file has it already and no later line can undo it. The check and the append run under
/// the file's lock, through one append handle, and the file's bytes are
/// compared as bytes: it may hold any encoding. A file with more than one
/// link is left alone. `durable`: wait for the lock instead of giving up, and
/// sync the line once it is written; otherwise wait [`EXCLUDE_WAIT`] at most.
fn append_line_at(root: &PlatformRootedDir, line: &[u8], durable: bool) -> Result<(), String> {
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
        lock_briefly(&file)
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
    // The last line that matches decides, so one that takes paths back (`!`)
    // makes an earlier one not count. Ours is then added again, once.
    let decides = current
        .split(|&b| b == b'\n')
        .rev()
        .map(|there| there.strip_suffix(b"\r").unwrap_or(there))
        .take_while(|there| !there.starts_with(b"!"))
        .any(|there| {
            there
                .strip_prefix(line)
                .is_some_and(|trailing| trailing.iter().all(|&b| b == b' '))
        });
    if decides {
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
    let suffix = [newline, line, newline].concat();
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
        // A file that may not be written was opened to be read.
        Err(err)
            if err.kind() == ErrorKind::PermissionDenied
                || (cfg!(unix) && err.raw_os_error() == Some(EBADF)) =>
        {
            return Err(format!("{EXCLUDE} is not writable"))
        }
        Err(err) => return Err(format!("appending to {EXCLUDE}: {err}")),
    }
    if durable {
        // `F_FULLFSYNC` on macOS.
        checkpoint_fs::sync_regular_file(&file)
            .map_err(|err| format!("syncing {EXCLUDE}: {err}"))?;
    }
    Ok(())
}

/// What [`exclude_store`] did, and what is left to say. All empty: no Git
/// repository holds the store, or Git ignores it already.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreExclusion {
    /// The line that was added to the repository's `info/exclude`.
    pub added: Option<String>,
    /// Git tracks files of the store, so no ignore rule keeps them out of a
    /// commit.
    pub tracked: bool,
    /// Why the store is not known to be ignored.
    pub failed: Option<String>,
}

/// Keep Git's hands off the store: `git clean -fd` deletes what is untracked
/// and not ignored, and `git add -A` stages it. Unless Git ignores the store
/// already, by whatever rule, its path goes into the repository's local
/// `info/exclude`, never into a tracked file. The index is only read.
pub fn exclude_store(store: &Path) -> StoreExclusion {
    let mut done = StoreExclusion::default();
    if let Err(why) = try_exclude(store, &mut done) {
        done.failed = Some(why);
    }
    done
}

fn try_exclude(store: &Path, done: &mut StoreExclusion) -> Result<(), String> {
    let (Some(dir), Some(name)) = (store.parent(), store.file_name()) else {
        return Ok(());
    };
    let dir = checkpoint_fs::ntfs::real_path(dir)
        .map_err(|err| format!("cannot resolve {}: {err}", dir.display()))?;
    // No git is run for a project that no repository can hold.
    if !dir
        .ancestors()
        .any(|at| std::fs::symlink_metadata(at.join(".git")).is_ok())
    {
        return Ok(());
    }
    let name = name
        .to_str()
        .ok_or("the name of the store is not valid UTF-8")?;
    let here = format!("./{name}");
    match ignores(&dir, &["check-ignore", "-q", "--", &here])? {
        Some(false) => {}
        // Ignored and not tracked, or not in a working tree of Git's.
        Some(true) | None => return Ok(()),
    }
    // One name says enough of a store that is tracked.
    done.tracked = match crate::git::run_raw_most(
        &dir,
        &[],
        &[],
        None,
        None,
        &["--literal-pathspecs", "ls-files", "-z", "--", &here],
        Some(64 * 1024),
    ) {
        Ok(out) if out.code == 0 => !out.stdout.is_empty(),
        Ok(out) => return Err(crate::git::failure_line(&out.stderr).to_string()),
        Err(crate::git::GitError::TooMuch { .. }) => true,
        Err(err) => return Err(err.reason()),
    };
    // `--no-index`: what the rules say of the path, tracked or not.
    let by_rule = ["check-ignore", "-q", "--no-index", "--", &here];
    if done.tracked && ignores(&dir, &by_rule)? == Some(true) {
        return Ok(());
    }
    let out = crate::git::run(&dir, &["rev-parse", "--show-prefix"]).map_err(|err| err.reason())?;
    let prefix = answered(&out).ok_or("git did not say where the project is in its repository")?;
    let line = anchored(prefix, name)
        .ok_or("the path of the store has a line break, which no ignore rule can name")?;
    let depth = prefix.iter().filter(|&&b| b == b'/').count();
    let top = dir
        .ancestors()
        .nth(depth)
        .ok_or("git did not say where the project is in its repository")?;
    append_line(top, &line)?;
    let shown = String::from_utf8_lossy(&line).into_owned();
    if ignores(&dir, &by_rule)? != Some(true) {
        return Err(format!(
            "{EXCLUDE} has the line {shown}, and a later rule takes it back{}",
            deciding_rule(&dir, &here).map_or(String::new(), |rule| format!(" ({rule})"))
        ));
    }
    done.added = Some(shown);
    Ok(())
}

/// Git's answer to a `check-ignore -q`; `None` outside of a working tree.
fn ignores(dir: &Path, args: &[&str]) -> Result<Option<bool>, String> {
    let out = crate::git::run_raw(dir, &[], &[], None, None, args).map_err(|err| err.reason())?;
    match out.code {
        0 => Ok(Some(true)),
        1 => Ok(Some(false)),
        _ if ["not a git repository", "must be run in a work tree"]
            .iter()
            .any(|no| out.stderr.contains(no)) =>
        {
            Ok(None)
        }
        _ => Err(crate::git::failure_line(&out.stderr).to_string()),
    }
}

/// The rule that decides for `path`, as Git names it: `<file>:<line>:<rule>`.
fn deciding_rule(dir: &Path, path: &str) -> Option<String> {
    let args = ["check-ignore", "-v", "--no-index", "--", path];
    let out = crate::git::run_raw(dir, &[], &[], None, None, &args).ok()?;
    let said = String::from_utf8_lossy(&out.stdout);
    let (rule, _) = said.trim_end().rsplit_once('\t')?;
    Some(rule.replace(char::is_control, "?"))
}

/// The ignore rule for exactly `<prefix><name>`, from the top of the
/// repository. (No trailing `/`: the store can be reached by a link.)
fn anchored(prefix: &[u8], name: &str) -> Option<Vec<u8>> {
    let mut line = b"/".to_vec();
    for &byte in prefix.iter().chain(name.as_bytes()) {
        match byte {
            b'\n' => return None,
            b'\\' | b'*' | b'?' | b'[' => line.push(b'\\'),
            _ => {}
        }
        line.push(byte);
    }
    // Git drops a space at the end of a rule, unless it is escaped.
    if line.ends_with(b" ") {
        line.insert(line.len() - 1, b'\\');
    }
    Some(line)
}

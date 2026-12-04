//! Git's answers, interpreted (design section 5, R2.6, R3.3): every question
//! ckpt's registration asks of git is answered Yes, No or Unknown, and each
//! query says which of git's outputs is which. **Unknown is never a No**: a
//! git that was killed, timed out, could not run, exited with an unexpected
//! status, said something on stderr where silence is required, or printed
//! something unparsable did not answer, and every caller stops with
//! everything kept (finding 6).
//!
//! Where git's own files answer more reliably than a git command (HEAD of a
//! registration, which worktree has a branch checked out), they are read
//! directly, with a size bound and as regular files only.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::git::{run_raw, GitError, RawOut};

/// One answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer<T> {
    Yes(T),
    No,
    /// git did not answer; why, in words.
    Unknown(String),
}

impl<T> Answer<T> {
    pub(crate) fn unknown(&self) -> Option<&str> {
        match self {
            Answer::Unknown(why) => Some(why),
            _ => None,
        }
    }
}

/// What a HEAD file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Head {
    /// `ref: <refname>`.
    Branch(String),
    /// A commit id.
    Detached(String),
}

impl Head {
    pub(crate) fn describe(&self) -> String {
        match self {
            Head::Branch(r) => r.clone(),
            Head::Detached(id) => format!("detached at {}", id.get(..12).unwrap_or(id)),
        }
    }
}

/// The bound every git file ckpt reads is held to.
const SMALL: u64 = 64 * 1024;

/// A small regular file's text. The file is opened no-follow and
/// non-blocking through its parent directory's handle, its type checked on
/// the opened handle (fstat), and at most the bound read from that same
/// handle: a symlink, a FIFO or a device swapped in after a check is never
/// followed, waited on, or read past the bound. `Ok(None)`: it is not there.
pub(crate) fn read_small(path: &Path) -> Result<Option<String>, String> {
    use std::io::Read as _;
    let cannot = |why: String| format!("{} cannot be read ({why})", path.display());
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Err(cannot("not a file name".to_string()));
    };
    let dir = match checkpoint_fs::PlatformRootedDir::open(parent) {
        Ok(dir) => dir,
        Err(_) if matches!(std::fs::symlink_metadata(parent), Err(e) if e.kind() == std::io::ErrorKind::NotFound) => {
            return Ok(None)
        }
        Err(e) => return Err(cannot(e.message)),
    };
    let file = match dir.open_regular_file(name) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(None),
        Err(e) => return Err(cannot(e.message)),
    };
    let mut bytes = Vec::new();
    file.take(SMALL + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| cannot(e.to_string()))?;
    if bytes.len() as u64 > SMALL {
        return Err(format!("{} is larger than a git file is", path.display()));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| cannot("not text".to_string()))
}

fn why(err: &GitError) -> String {
    err.reason()
}

fn run(
    root: &Path,
    env: &[(&str, &OsStr)],
    input: Option<Vec<u8>>,
    args: &[&str],
) -> Result<RawOut, String> {
    run_raw(root, &[], env, None, input, args).map_err(|e| why(&e))
}

fn is_hex_id(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Is commit `id` in the repository at `common`? `git cat-file
/// --batch-check='%(objecttype)'`. Yes: `commit`. There is **no No**: git
/// maps an object it cannot read (an unreadable loose object, an unreadable
/// pack index, with or without a diagnostic) to the same `<id> missing` line
/// as an absent one (R3.3, measured on git 2.53), so a reported-missing
/// commit is Unknown, and so is anything else.
pub(crate) fn commit_present(common: &Path, id: &str) -> Answer<()> {
    if !is_hex_id(id) {
        return Answer::Unknown(format!("{id} is not a full object id"));
    }
    let out = match run(
        common,
        &[],
        Some(format!("{id}\n").into_bytes()),
        &["cat-file", "--batch-check=%(objecttype)"],
    ) {
        Ok(out) => out,
        Err(why) => return Answer::Unknown(why),
    };
    let text = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    if out.code == 0 && out.stderr.trim().is_empty() && text == "commit" {
        return Answer::Yes(());
    }
    Answer::Unknown(if text.ends_with(" missing") {
        format!(
            "git reports commit {} missing from {}, which it also says of an object it cannot \
             read{}",
            id.get(..12).unwrap_or(id),
            common.display(),
            if out.stderr.trim().is_empty() {
                String::new()
            } else {
                format!(" ({})", crate::git::failure_line(&out.stderr))
            }
        )
    } else {
        format!(
            "git did not say whether commit {} is in {} (exit {}, {:?}{})",
            id.get(..12).unwrap_or(id),
            common.display(),
            out.code,
            text,
            if out.stderr.trim().is_empty() {
                String::new()
            } else {
                format!(", {}", crate::git::failure_line(&out.stderr))
            }
        )
    })
}

/// Where is branch `b` (`refs/heads/<b>`)? `git for-each-ref
/// --format='%(refname) %(objectname)' refs/heads/<b>`, which also lists
/// `refs/heads/<b>/...` (prefix match): only a line whose refname is exactly
/// `refs/heads/<b>` counts (R3.3). Yes: its id. No: exit 0, empty stderr,
/// no exact line. Unknown: two exact lines, an unparsable line, any stderr,
/// or any other exit.
pub(crate) fn branch_tip(common: &Path, branch: &str) -> Answer<String> {
    let full = format!("refs/heads/{branch}");
    let out = match run(
        common,
        &[],
        None,
        &["for-each-ref", "--format=%(refname) %(objectname)", &full],
    ) {
        Ok(out) => out,
        Err(why) => return Answer::Unknown(why),
    };
    if out.code != 0 || !out.stderr.trim().is_empty() {
        return Answer::Unknown(format!(
            "git did not say where branch {branch} is (exit {}: {})",
            out.code,
            crate::git::failure_line(&out.stderr)
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut exact = Vec::new();
    for line in text.lines() {
        let Some((name, id)) = line.split_once(' ') else {
            return Answer::Unknown(format!("git's listing of {full} is unparsable: {line:?}"));
        };
        if !is_hex_id(id) {
            return Answer::Unknown(format!("git's listing of {full} is unparsable: {line:?}"));
        }
        if name == full {
            exact.push(id.to_string());
        }
    }
    match exact.len() {
        0 => Answer::No,
        1 => Answer::Yes(exact.remove(0)),
        _ => Answer::Unknown(format!("git lists {full} more than once")),
    }
}

/// Is a git ref lock on `refs/heads/<b>` there (`<common>/refs/heads/<b>.lock`,
/// left by a `git update-ref` killed part way, or held by a git working now)?
pub(crate) fn branch_lock(common: &Path, branch: &str) -> Answer<PathBuf> {
    let lock = common.join("refs/heads").join(format!("{branch}.lock"));
    match std::fs::symlink_metadata(&lock) {
        Ok(_) => Answer::Yes(lock),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Answer::No,
        Err(e) => Answer::Unknown(format!("{} cannot be looked at ({e})", lock.display())),
    }
}

/// A HEAD file, read directly (R2.6: ckpt owns the admin directory it reads
/// it from; for others, git's own file is still a better answer than a git
/// command that can die). Unknown: unreadable, too large, not a ref or an id.
pub(crate) fn read_head(path: &Path) -> Answer<Head> {
    match read_small(path) {
        Err(why) => Answer::Unknown(why),
        Ok(None) => Answer::Unknown(format!("{} is not there", path.display())),
        Ok(Some(text)) => {
            let text = text.trim_end_matches(['\n', '\r', ' ', '\t']);
            if let Some(name) = text.strip_prefix("ref: ") {
                if name.starts_with("refs/") && !name.contains(char::is_whitespace) {
                    return Answer::Yes(Head::Branch(name.to_string()));
                }
            } else if is_hex_id(text) {
                return Answer::Yes(Head::Detached(text.to_string()));
            }
            Answer::Unknown(format!("{} says {text:?}", path.display()))
        }
    }
}

/// One git config value of the repository at `root` (`git config --get`).
/// No: unset (git's exit 1, nothing on stderr).
pub(crate) fn config_get(root: &Path, key: &str) -> Answer<String> {
    // From the scope's listing when it was read; a listing that could not
    // be (an unrelated value that is not UTF-8, say) leaves this key to git.
    match scoped_listing(root, key) {
        Some(Answer::Yes(rows)) => {
            return match values(&rows, key).last() {
                // Trimmed as the answer read from git's output is.
                Some(value) => Answer::Yes(value.unwrap_or("").trim().to_string()),
                None => Answer::No,
            };
        }
        Some(Answer::No) => return Answer::No,
        Some(Answer::Unknown(_)) | None => {}
    }
    let out = match run(root, &[], None, &["config", "--get", key]) {
        Ok(out) => out,
        Err(why) => return Answer::Unknown(why),
    };
    match out.code {
        0 if out.stderr.trim().is_empty() => {
            Answer::Yes(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        1 if out.stderr.trim().is_empty() && out.stdout.is_empty() => Answer::No,
        code => Answer::Unknown(format!(
            "git did not say what {key} is (exit {code}: {})",
            crate::git::failure_line(&out.stderr)
        )),
    }
}

/// One git boolean of the repository at `root`, as git itself reads it
/// (`git config --type=bool --get <key>`: `yes`, `on`, `1`, `TRUE` and a
/// valueless key are all true). Yes: true (exit 0, `true`, empty stderr).
/// No: false (exit 0, `false`, empty stderr) or unset (exit 1, no output,
/// empty stderr). Unknown: anything else, an invalid boolean included (git
/// exits 128 naming it).
pub(crate) fn config_bool(root: &Path, key: &str) -> Answer<()> {
    // From the scope's listing only when every value set is a plain
    // spelling (git checks each one, and its integer rules are its own);
    // anything else, or a listing that could not be read, is asked of git.
    match scoped_listing(root, key) {
        Some(Answer::Yes(rows)) => {
            let set = values(&rows, key);
            let plain: Option<Vec<bool>> = set.iter().map(|v| plain_bool(*v)).collect();
            match plain.as_deref() {
                Some([]) => return Answer::No,
                Some([.., true]) => return Answer::Yes(()),
                Some([.., false]) => return Answer::No,
                None => {}
            }
        }
        Some(Answer::No) => return Answer::No,
        Some(Answer::Unknown(_)) | None => {}
    }
    config_bool_fresh(root, key)
}

/// [`config_bool`] asked of git now, never from a [`ConfigScope`]'s
/// listing: for a check whose answer must be current at the moment it
/// guards (the branch-occupancy check just before a registration is
/// published).
pub(crate) fn config_bool_fresh(root: &Path, key: &str) -> Answer<()> {
    let out = match run(root, &[], None, &["config", "--type=bool", "--get", key]) {
        Ok(out) => out,
        Err(why) => return Answer::Unknown(why),
    };
    let text = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    match (out.code, out.stderr.trim().is_empty(), text.as_str()) {
        (0, true, "true") => Answer::Yes(()),
        (0, true, "false") | (1, true, "") => Answer::No,
        (code, _, _) => Answer::Unknown(format!(
            "git did not say whether {key} is on (exit {code}, {text:?}: {})",
            crate::git::failure_line(&out.stderr)
        )),
    }
}

/// The listing `git config <args> -l -z`, parsed: (origin, key, value)
/// triples when `--show-origin` is among `args`, else (`""`, key, value).
/// Unknown: any exit but 0, anything on stderr, or a malformed listing
/// (finding 8 of the Git I/O audit).
pub(crate) fn config_list(
    root: &Path,
    args: &[&str],
) -> Answer<Vec<(String, String, Option<String>)>> {
    let key = (root.to_path_buf(), args.join("\0"));
    if let Some(cached) = scope_get(&key) {
        return cached;
    }
    let answer = config_list_uncached(root, args);
    scope_put(key, &answer);
    answer
}

/// A configuration listing: (origin, key, value) rows.
type Listing = Vec<(String, String, Option<String>)>;

/// The listings read while a [`ConfigScope`] is open on this thread, by
/// directory and arguments; `None` when none is (every query asks git).
/// Per thread: a scope never answers for code on another thread (another
/// run, or a test that changes its repository's configuration).
type ScopeCache = Option<(
    usize,
    std::collections::HashMap<(PathBuf, String), Answer<Listing>>,
)>;
thread_local! {
    static SCOPE: std::cell::RefCell<ScopeCache> = const { std::cell::RefCell::new(None) };
}

/// While one is held, the configuration of each directory is read once
/// (`git config -l -z`, includes followed, as `--get` follows them) and
/// [`config_get`], [`config_bool`] and [`config_list`] answer from that
/// listing: one consistent reading per run instead of one git process per
/// key (each costs tens of milliseconds to start on Windows). Scopes nest;
/// the cache is dropped when the last one is. Queries on other threads ask
/// git. ckpt writes no configuration of the repository it reads while one
/// is open.
pub(crate) struct ConfigScope(());

impl ConfigScope {
    pub(crate) fn enter() -> ConfigScope {
        SCOPE.with_borrow_mut(|scope| match scope.as_mut() {
            Some((depth, _)) => *depth += 1,
            None => *scope = Some((1, std::collections::HashMap::new())),
        });
        ConfigScope(())
    }
}

impl Drop for ConfigScope {
    fn drop(&mut self) {
        SCOPE.with_borrow_mut(|scope| {
            if let Some((depth, _)) = scope.as_mut() {
                *depth -= 1;
                if *depth == 0 {
                    *scope = None;
                }
            }
        });
    }
}

fn scope_get(key: &(PathBuf, String)) -> Option<Answer<Listing>> {
    SCOPE.with_borrow(|scope| {
        scope
            .as_ref()
            .and_then(|(_, cache)| cache.get(key).cloned())
    })
}

fn scope_put(key: (PathBuf, String), answer: &Answer<Listing>) {
    SCOPE.with_borrow_mut(|scope| {
        if let Some((_, cache)) = scope.as_mut() {
            cache.insert(key, answer.clone());
        }
    });
}

/// The listing of `root` to answer `key` from, when a scope is open and the
/// key is `section.name` (a subsection's case matters, and is left to git).
fn scoped_listing(root: &Path, key: &str) -> Option<Answer<Listing>> {
    if key.matches('.').count() != 1 {
        return None;
    }
    let open = SCOPE.with_borrow(Option::is_some);
    open.then(|| config_list(root, &[]))
}

/// Every value set for `key`, in git's order (the last is the one
/// `git config --get` prints; keys compared as git compares `section.name`,
/// ignoring case). `None`: a key set with no value.
fn values<'a>(rows: &'a Listing, key: &str) -> Vec<Option<&'a str>> {
    rows.iter()
        .filter(|(_, k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, _, v)| v.as_deref())
        .collect()
}

/// A boolean spelled so plainly that git reads it the same way whatever
/// its version: a valueless key, an empty value, `true`/`yes`/`on`/`1` or
/// `false`/`no`/`off`/`0` in any case. `None`: anything else (another
/// integer, a unit, spaces): git decides.
fn plain_bool(value: Option<&str>) -> Option<bool> {
    let Some(value) = value else {
        return Some(true);
    };
    match value.to_ascii_lowercase().as_str() {
        "" | "false" | "no" | "off" | "0" => Some(false),
        "true" | "yes" | "on" | "1" => Some(true),
        _ => None,
    }
}

fn config_list_uncached(root: &Path, args: &[&str]) -> Answer<Listing> {
    let mut all = vec!["config"];
    all.extend_from_slice(args);
    all.extend(["-l", "-z"]);
    let out = match run(root, &[], None, &all) {
        Ok(out) => out,
        Err(why) => return Answer::Unknown(why),
    };
    if out.code != 0 || !out.stderr.trim().is_empty() {
        return Answer::Unknown(format!(
            "git did not list its configuration (exit {}: {})",
            out.code,
            crate::git::failure_line(&out.stderr)
        ));
    }
    let Ok(text) = String::from_utf8(out.stdout) else {
        return Answer::Unknown("git's configuration listing is not text".to_string());
    };
    let mut fields: Vec<&str> = text.split('\0').collect();
    if fields.last() == Some(&"") {
        fields.pop();
    }
    let origins = args.contains(&"--show-origin");
    let step = if origins { 2 } else { 1 };
    if !fields.len().is_multiple_of(step) {
        return Answer::Unknown("git's configuration listing is malformed".to_string());
    }
    let mut rows = Vec::new();
    for chunk in fields.chunks(step) {
        let (origin, entry) = if origins {
            (chunk[0], chunk[1])
        } else {
            ("", chunk[0])
        };
        let (key, value) = match entry.split_once('\n') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => (entry, None),
        };
        if key.is_empty() {
            return Answer::Unknown("git's configuration listing is malformed".to_string());
        }
        rows.push((origin.to_string(), key.to_string(), value));
    }
    Answer::Yes(rows)
}

/// Does the repository keep its refs in the files backend (the only one a
/// hand-made registration's HEAD file serves: R2.5)? Yes: files. No: some
/// other backend (named in the Unknown-free refusal by the caller).
pub(crate) fn files_ref_backend(common: &Path) -> Answer<String> {
    match config_get(common, "extensions.refstorage") {
        Answer::No => Answer::Yes("files".to_string()),
        Answer::Yes(v) if v.eq_ignore_ascii_case("files") => Answer::Yes(v),
        Answer::Yes(other) => {
            let _ = other;
            Answer::No
        }
        Answer::Unknown(why) => Answer::Unknown(why),
    }
}

/// Run a git that WRITES with `env` (a private `GIT_DIR`, `GIT_WORK_TREE`,
/// `GIT_INDEX_FILE`), hooks off. Ok only when it exited 0.
pub(crate) fn write(
    root: &Path,
    env: &[(&str, &OsStr)],
    index: Option<&Path>,
    args: &[&str],
) -> Result<Vec<u8>, String> {
    write_with(root, &[], env, index, args)
}

/// [`write`] with more `-c` settings (after `core.hooksPath=/dev/null`).
pub(crate) fn write_with(
    root: &Path,
    config: &[&str],
    env: &[(&str, &OsStr)],
    index: Option<&Path>,
    args: &[&str],
) -> Result<Vec<u8>, String> {
    let mut settings = vec!["core.hooksPath=/dev/null"];
    settings.extend_from_slice(config);
    let out = run_raw(root, &settings, env, index, None, args).map_err(|e| why(&e))?;
    if out.code == 0 {
        Ok(out.stdout)
    } else {
        Err(format!(
            "git {} failed (exit {}): {}",
            args.first().copied().unwrap_or(""),
            out.code,
            crate::git::failure_line(&out.stderr)
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Command;

    fn repo(label: &str) -> (PathBuf, String) {
        let base = std::env::temp_dir().join(format!("ckpt-gitio-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&base)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(base.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "a",
        ]);
        git(&["branch", "docs/x"]);
        let head = git(&["rev-parse", "HEAD"]);
        (base, head)
    }

    #[test]
    fn a_commit_is_yes_and_a_missing_one_is_unknown_never_no() {
        let (base, head) = repo("commit");
        let common = base.join(".git");
        assert_eq!(commit_present(&common, &head), Answer::Yes(()));
        let absent = "0123456789012345678901234567890123456789";
        assert!(matches!(
            commit_present(&common, absent),
            Answer::Unknown(_)
        ));
        // The tree of the commit is not a commit: Unknown, not Yes.
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn an_unreadable_loose_object_and_pack_index_are_unknown() {
        if Command::new("id").arg("-u").output().unwrap().stdout == b"0\n" {
            return; // root reads anything
        }
        use std::os::unix::fs::PermissionsExt;
        let (base, head) = repo("unreadable");
        let common = base.join(".git");
        let loose = common.join("objects").join(&head[..2]).join(&head[2..]);
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(matches!(commit_present(&common, &head), Answer::Unknown(_)));
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o444)).unwrap();
        // Packed, with its index unreadable.
        let out = Command::new("git")
            .arg("-C")
            .arg(&base)
            .args(["repack", "-adq"])
            .output()
            .unwrap();
        assert!(out.status.success());
        for entry in std::fs::read_dir(common.join("objects/pack"))
            .unwrap()
            .flatten()
        {
            if entry.path().extension().is_some_and(|e| e == "idx") {
                std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
        }
        assert!(matches!(commit_present(&common, &head), Answer::Unknown(_)));
        for entry in std::fs::read_dir(common.join("objects/pack"))
            .unwrap()
            .flatten()
        {
            let _ = std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o644));
        }
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_branch_is_matched_exactly_never_by_prefix() {
        let (base, head) = repo("branch");
        let common = base.join(".git");
        assert_eq!(branch_tip(&common, "main"), Answer::Yes(head.clone()));
        // `docs` does not exist; only `docs/x` does.
        assert_eq!(branch_tip(&common, "docs"), Answer::No);
        assert_eq!(branch_tip(&common, "docs/x"), Answer::Yes(head));
        assert_eq!(branch_tip(&common, "nope"), Answer::No);
        // A repository git cannot read is Unknown.
        assert!(matches!(
            branch_tip(&base.join("not-a-repo"), "main"),
            Answer::Unknown(_)
        ));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_head_file_is_read_as_git_writes_it() {
        let (base, head) = repo("head");
        let common = base.join(".git");
        assert_eq!(
            read_head(&common.join("HEAD")),
            Answer::Yes(Head::Branch("refs/heads/main".into()))
        );
        let other = base.join("HEAD2");
        std::fs::write(&other, format!("{head}\n")).unwrap();
        assert_eq!(read_head(&other), Answer::Yes(Head::Detached(head)));
        std::fs::write(&other, "garbage\n").unwrap();
        assert!(matches!(read_head(&other), Answer::Unknown(_)));
        assert!(matches!(read_head(&base.join("none")), Answer::Unknown(_)));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_boolean_is_read_as_git_reads_it() {
        let (base, _) = repo("bool");
        let set = |value: &str| {
            assert!(Command::new("git")
                .arg("-C")
                .arg(&base)
                .args(["config", "core.sparseCheckout", value])
                .status()
                .unwrap()
                .success())
        };
        assert_eq!(config_bool(&base, "core.sparsecheckout"), Answer::No);
        for (value, want) in [
            ("yes", Answer::Yes(())),
            ("1", Answer::Yes(())),
            ("TRUE", Answer::Yes(())),
            ("off", Answer::No),
        ] {
            set(value);
            assert_eq!(config_bool(&base, "core.sparsecheckout"), want, "{value}");
        }
        set("maybe");
        assert!(matches!(
            config_bool(&base, "core.sparsecheckout"),
            Answer::Unknown(_)
        ));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_scope_answers_from_one_listing_as_git_does() {
        let (base, _) = repo("scope");
        let set = |key: &str, value: &str| {
            assert!(Command::new("git")
                .arg("-C")
                .arg(&base)
                .args(["config", key, value])
                .status()
                .unwrap()
                .success())
        };
        // Every value, asked of git and of a scope's listing: the same.
        for value in [
            "yes",
            "1",
            "TRUE",
            "off",
            "",
            "0",
            "-3",
            "2k",
            "2g",
            "maybe",
            "1x",
            " 7",
            "0x1",
            "08",
            "2147483648",
            "\u{a0}1",
        ] {
            set("core.sparseCheckout", value);
            let direct = config_bool(&base, "core.sparsecheckout");
            let scoped = {
                let _scope = ConfigScope::enter();
                config_bool(&base, "core.sparsecheckout")
            };
            assert_eq!(
                std::mem::discriminant(&direct),
                std::mem::discriminant(&scoped),
                "{value:?}: git {direct:?}, scope {scoped:?}"
            );
            let direct = config_get(&base, "core.sparsecheckout");
            let scoped = {
                let _scope = ConfigScope::enter();
                config_get(&base, "core.sparsecheckout")
            };
            assert_eq!(direct, scoped, "{value:?}");
        }
        // A valueless key, a repeated key, and a key whose first value git
        // refuses although its last is plain (git checks every value; a key
        // git does not read at startup, so the rest of git still runs).
        std::fs::write(
            base.join(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n\tsparseCheckout\n[extensions]\n\tpartialClone = a\n\tpartialClone = b\n[ckpttest]\n\tflag = bogus\n\tflag = false\n",
        )
        .unwrap();
        let direct = config_bool(&base, "ckpttest.flag");
        let scoped = {
            let _scope = ConfigScope::enter();
            config_bool(&base, "ckpttest.flag")
        };
        assert!(matches!(direct, Answer::Unknown(_)), "{direct:?}");
        assert!(matches!(scoped, Answer::Unknown(_)), "{scoped:?}");
        for key in [
            "core.sparsecheckout",
            "extensions.partialclone",
            "core.nosuchkey",
        ] {
            let direct = (config_bool(&base, key), config_get(&base, key));
            let scoped = {
                let _scope = ConfigScope::enter();
                (config_bool(&base, key), config_get(&base, key))
            };
            assert_eq!(
                std::mem::discriminant(&direct.0),
                std::mem::discriminant(&scoped.0),
                "{key}"
            );
            assert_eq!(direct.1, scoped.1, "{key}");
        }
        // The scope reads once: a change made inside it is not seen until
        // it closes.
        let _scope = ConfigScope::enter();
        let before = config_get(&base, "extensions.partialclone");
        assert!(Command::new("git")
            .arg("-C")
            .arg(&base)
            .args(["config", "--replace-all", "extensions.partialClone", "c"])
            .status()
            .unwrap()
            .success());
        assert_eq!(config_get(&base, "extensions.partialclone"), before);
        drop(_scope);
        assert_eq!(
            config_get(&base, "extensions.partialclone"),
            Answer::Yes("c".to_string())
        );
        let _ = std::fs::remove_dir_all(base);
    }
}

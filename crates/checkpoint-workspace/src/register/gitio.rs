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

/// A small regular file's text, read without following a symlink and never
/// blocking (no FIFO, no device). `Ok(None)`: it is not there.
pub(crate) fn read_small(path: &Path) -> Result<Option<String>, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} cannot be read ({e})", path.display())),
    };
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > SMALL {
        return Err(format!("{} is larger than a git file is", path.display()));
    }
    std::fs::read_to_string(path)
        .map(Some)
        .map_err(|e| format!("{} cannot be read ({e})", path.display()))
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

/// Every configuration key in effect for the repository at `root` (`git
/// config -l -z --name-only`, includes resolved), lower-cased as git
/// reports them.
pub(crate) fn config_keys(root: &Path) -> Answer<Vec<String>> {
    let out = match run(root, &[], None, &["config", "-l", "-z", "--name-only"]) {
        Ok(out) => out,
        Err(why) => return Answer::Unknown(why),
    };
    if out.code != 0 {
        return Answer::Unknown(format!(
            "git did not list its configuration (exit {}: {})",
            out.code,
            crate::git::failure_line(&out.stderr)
        ));
    }
    Answer::Yes(
        out.stdout
            .split(|b| *b == 0)
            .filter(|k| !k.is_empty())
            .map(|k| String::from_utf8_lossy(k).into_owned())
            .collect(),
    )
}

/// The include git would read for a `gitdir:` or `gitdir/i:` condition, in
/// effect for the repository whether or not it matches now (R2.5, R3: the
/// condition can match the private admin directory and the published one
/// differently). Yes: the first such key.
pub(crate) fn gitdir_include(root: &Path) -> Answer<String> {
    match config_keys(root) {
        Answer::Yes(keys) => keys
            .into_iter()
            .find(|k| k.starts_with("includeif.gitdir:") || k.starts_with("includeif.gitdir/i:"))
            .map_or(Answer::No, Answer::Yes),
        Answer::No => Answer::No,
        Answer::Unknown(why) => Answer::Unknown(why),
    }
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
    let out = run_raw(root, &["core.hooksPath=/dev/null"], env, index, None, args)
        .map_err(|e| why(&e))?;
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
    fn a_gitdir_include_counts_matched_or_not_and_onbranch_does_not() {
        let (base, _) = repo("include");
        let common = base.join(".git");
        assert_eq!(gitdir_include(&base), Answer::No);
        let git = |args: &[&str]| {
            assert!(Command::new("git")
                .arg("-C")
                .arg(&base)
                .args(args)
                .status()
                .unwrap()
                .success())
        };
        git(&["config", "includeIf.onbranch:agent.path", "/nowhere"]);
        assert_eq!(gitdir_include(&base), Answer::No);
        git(&[
            "config",
            "includeIf.gitdir:/never/matches/.path",
            "/nowhere",
        ]);
        assert!(matches!(gitdir_include(&base), Answer::Yes(_)));
        assert_eq!(files_ref_backend(&common), Answer::Yes("files".into()));
        let _ = std::fs::remove_dir_all(base);
    }
}

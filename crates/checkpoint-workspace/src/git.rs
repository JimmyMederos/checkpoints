//! Version-control facts, taken from the `git` executable.
//!
//! Shelling out is how most tools stay portable across platforms and git
//! versions, and it keeps a VCS library out of the dependency tree
//! (docs/DEPENDENCY_POLICY.md). The price is that git can be missing, can
//! refuse (for example "dubious ownership"), or can fail midway. Every one of
//! those makes the facts **unknown**, with the reason; none of them is ever
//! turned into a guess. A path is called vcs-tracked only on git's word.
//!
//! `GIT_OPTIONAL_LOCKS=0` stops `git status` from refreshing the index on
//! disk. Configured Git clean or process filters may run and write when
//! Git rechecks tracked files.
//! Every ambient variable that redirects git (`GIT_DIR`, `GIT_WORK_TREE`,
//! `GIT_INDEX_FILE`, `GIT_COMMON_DIR`, `GIT_NAMESPACE`, `GIT_OBJECT_DIRECTORY`,
//! `GIT_CONFIG*`...) is removed so the answer is about the directory asked
//! about, not about the caller's shell; `core.fsmonitor` is forced off; and a
//! git that does not answer within a deadline is killed (`GIT_TIMEOUT_ENV`).
//!
//! The parsers are separate pure functions over bytes, so the format handling
//! is unit-tested without a repository.

use std::path::Path;
use std::process::{Command, Stdio};

use crate::classify::VcsView;

/// What is known about the tree's version control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vcs {
    /// git ran and says this is not a git working tree.
    None,
    /// The facts could not be obtained; `reason` says why.
    Unknown {
        reason: String,
    },
    Git(Box<GitFacts>),
}

/// What git reports for a working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFacts {
    /// The repository's top-level directory (the project root may be below).
    pub toplevel: String,
    /// The branch name, `None` when HEAD is detached or unborn.
    pub branch: Option<String>,
    pub detached: bool,
    /// The HEAD commit, `None` on a repository with no commits yet.
    pub head: Option<String>,
    /// Tracked paths that differ from HEAD, staged or not, repository-wide.
    pub modified: u64,
    /// Untracked files git reports (git's own ignore rules apply), minus
    /// protected metadata such as the Checkpoints store.
    pub untracked: u64,
    /// The untracked paths behind `untracked`, relative to the project root
    /// (a wholly untracked directory keeps its trailing `/`).
    pub untracked_paths: Vec<String>,
    /// Commits reachable from HEAD but from no remote-tracking ref. With no
    /// remote-tracking refs at all, every commit counts. `None` = unknown.
    pub unpushed: Option<u64>,
    /// `merge`, `rebase`, `cherry-pick`, `revert` or `bisect` when one is
    /// underway.
    pub in_progress: Option<&'static str>,
    /// The tracked and modified path sets, relative to the project root.
    pub view: VcsView,
    /// Tracked paths git was told not to watch (`skip-worktree` or
    /// `assume-unchanged`): an edit to one never shows in `modified`.
    pub hidden: Vec<String>,
}

pub(crate) enum GitError {
    Missing,
    Io(String),
    /// git exited with a status other than 0, and said `stderr`.
    Failed {
        stderr: String,
    },
    /// git did not answer in time and was killed.
    TimedOut {
        seconds: u64,
    },
    /// git ended by a signal (no exit status): it said nothing, so its
    /// failure is never taken for a "no" (a commit absent, a branch gone).
    Killed,
}

impl GitError {
    pub(crate) fn reason(&self) -> String {
        match self {
            GitError::Missing => "the git executable was not found".to_string(),
            GitError::Io(message) => format!("git could not be run: {message}"),
            GitError::Failed { stderr, .. } => format!("git failed: {}", failure_line(stderr)),
            GitError::TimedOut { seconds } => format!(
                "git did not answer within {seconds} s and was stopped (set \
                 {GIT_TIMEOUT_ENV} to allow longer)"
            ),
            GitError::Killed => "git was killed before it answered".to_string(),
        }
    }
}

/// The line of git's stderr that says what went wrong: the first `fatal:`
/// or `error:` line (git prints progress such as "Preparing worktree" before
/// it), else the first line.
pub(crate) fn failure_line(stderr: &str) -> &str {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines
        .iter()
        .find(|l| l.starts_with("fatal:") || l.starts_with("error:"))
        .or(lines.first())
        .copied()
        .unwrap_or("")
}

/// How long one git command may take before it is killed and the facts are
/// "cannot tell": seconds, default 60.
pub const GIT_TIMEOUT_ENV: &str = "CKPT_GIT_TIMEOUT_SECS";
const GIT_TIMEOUT_DEFAULT_SECS: u64 = 60;

fn git_timeout_secs() -> u64 {
    std::env::var(GIT_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(GIT_TIMEOUT_DEFAULT_SECS)
}

/// Run `git -C root <args>` as a read-only question with a deadline.
///
/// The environment git sees is the directory asked about, not the caller's
/// shell: every variable that redirects the repository, its index, its object
/// store, its namespaces or its configuration is removed, `core.fsmonitor` is
/// switched off (a repository's fsmonitor hook is a program of the
/// repository's choosing, and it can hang), and optional locks and tracing
/// are off. A git that does not answer within the deadline is killed.
pub(crate) fn run(root: &Path, args: &[&str]) -> Result<Vec<u8>, GitError> {
    run_configured(root, &[], args)
}

/// [`run`] for the few calls that WRITE (`ws restore` registering a
/// worktree again and filling its index): the same scrubbed environment and
/// deadline, with the repository's hooks switched off as well
/// (`core.hooksPath=/dev/null`), so registering a worktree runs no program
/// of the repository's choosing.
pub(crate) fn run_writing(root: &Path, args: &[&str]) -> Result<Vec<u8>, GitError> {
    run_configured(root, &["core.hooksPath=/dev/null"], args)
}

/// git's version as `(major, minor)`, asked once per process. `None` when
/// git does not answer or says something unexpected.
pub(crate) fn version(root: &Path) -> Option<(u32, u32)> {
    static VERSION: std::sync::OnceLock<Option<(u32, u32)>> = std::sync::OnceLock::new();
    *VERSION.get_or_init(|| {
        let out = run(root, &["--version"]).ok()?;
        let text = String::from_utf8_lossy(&out).into_owned();
        let mut nums = text
            .split_whitespace()
            .nth(2)?
            .split('.')
            .map(|n| n.parse::<u32>().unwrap_or(0));
        Some((nums.next()?, nums.next()?))
    })
}

/// `core.ignorecase` of the repository at `root`: git sets it at `git init`
/// on a case-insensitive filesystem (macOS's default), where two paths that
/// differ only in case are one.
pub(crate) fn ignorecase(root: &Path) -> bool {
    run(root, &["config", "--bool", "--get", "core.ignorecase"])
        .is_ok_and(|out| String::from_utf8_lossy(&out).trim() == "true")
}

/// [`run`] reading a private index (`GIT_INDEX_FILE=index`) and fed `input`
/// on stdin: `ws new` asks `git check-attr --cached` about a commit's tree
/// through an index of that tree only.
pub(crate) fn run_on_index(
    root: &Path,
    index: &Path,
    input: Option<Vec<u8>>,
    args: &[&str],
) -> Result<Vec<u8>, GitError> {
    run_full(root, &[], Some(index), input, args)
}

/// Run a preview's older-Git attribute check without updating auxiliary
/// shared indexes in the repository, even when `core.splitIndex` is set.
pub(crate) fn run_preview_on_index(
    root: &Path,
    index: &Path,
    input: Option<Vec<u8>>,
    args: &[&str],
) -> Result<Vec<u8>, GitError> {
    let out = run_raw(
        root,
        &["core.splitIndex=false"],
        &[("GIT_NO_LAZY_FETCH", std::ffi::OsStr::new("1"))],
        Some(index),
        input,
        args,
    )?;
    if out.code == 0 {
        Ok(out.stdout)
    } else {
        Err(GitError::Failed { stderr: out.stderr })
    }
}

/// A private preview directory. Resolve the system temp directory before
/// creating anything, since TMPDIR can point into the project or store.
pub(crate) struct PreviewScratch(std::path::PathBuf);

impl PreviewScratch {
    pub(crate) fn new(project: &Path, protected: &[&Path]) -> Result<Self, String> {
        let git_dir =
            run(project, &["rev-parse", "--absolute-git-dir"]).map_err(|err| err.reason())?;
        let git_dir = std::path::PathBuf::from(crate::create::git_text(git_dir));
        let parent =
            checkpoint_fs::ntfs::real_path(&std::env::temp_dir()).map_err(|err| err.to_string())?;
        for path in protected
            .iter()
            .copied()
            .chain([project, git_dir.as_path()])
        {
            let path = checkpoint_fs::ntfs::real_path(path).map_err(|err| err.to_string())?;
            if checkpoint_fs::ntfs::path_within(&parent, &path) {
                return Err(
                    "the system temp directory is inside the project, Git directory or store"
                        .to_string(),
                );
            }
        }
        let name = crate::create::new_hex(16).map_err(|err| err.message)?;
        let path = parent.join(format!("ckpt-ws-preview-{name}"));
        #[cfg(unix)]
        let created = {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&path)
        };
        #[cfg(not(unix))]
        let created = std::fs::create_dir(&path);
        created.map_err(|err| err.to_string())?;
        Ok(Self(path))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PreviewScratch {
    fn drop(&mut self) {
        // A few small files.
        let _ = checkpoint_fs::wait_limit::bounded(|| std::fs::remove_dir_all(&self.0));
    }
}

pub(crate) fn run_configured(
    root: &Path,
    config: &[&str],
    args: &[&str],
) -> Result<Vec<u8>, GitError> {
    run_full(root, config, None, None, args)
}

fn run_full(
    root: &Path,
    config: &[&str],
    index: Option<&Path>,
    input: Option<Vec<u8>>,
    args: &[&str],
) -> Result<Vec<u8>, GitError> {
    let out = run_raw(root, config, &[], index, input, args)?;
    if out.code == 0 {
        Ok(out.stdout)
    } else {
        Err(GitError::Failed { stderr: out.stderr })
    }
}

/// What a git that ran to its end said: its exit status, stdout and stderr.
pub(crate) struct RawOut {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// Run git as [`run_writing`]'s environment does (`config` settings, the
/// redirecting variables removed), with `env` set on top (`GIT_DIR`,
/// `GIT_WORK_TREE` for a private registration), and return whatever it
/// said with its exit status. A git that did not run to its end is an
/// error: a signal (`Killed`), the deadline, a spawn failure, and an outer
/// git that reports a child of its own killed by a signal ("died of
/// signal"): none of them said anything (review of the hardening, finding
/// 5).
pub(crate) fn run_raw(
    root: &Path,
    config: &[&str],
    env: &[(&str, &std::ffi::OsStr)],
    index: Option<&Path>,
    input: Option<Vec<u8>>,
    args: &[&str],
) -> Result<RawOut, GitError> {
    let mut command = Command::new("git");
    command.args(["-c", "core.fsmonitor=false"]);
    for setting in config {
        command.args(["-c", setting]);
    }
    command
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    for (name, _) in std::env::vars_os() {
        let trace_prefix = b"GIT_TRACE";
        if name
            .as_encoded_bytes()
            .get(..trace_prefix.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(trace_prefix))
        {
            command.env_remove(&name);
            continue;
        }
        let Some(name) = name.to_str() else { continue };
        if matches!(
            name,
            "GIT_DIR"
                | "GIT_WORK_TREE"
                | "GIT_INDEX_FILE"
                | "GIT_COMMON_DIR"
                | "GIT_NAMESPACE"
                | "GIT_OBJECT_DIRECTORY"
                | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
                | "GIT_PREFIX"
        ) || name.starts_with("GIT_CONFIG")
        {
            command.env_remove(name);
        }
    }
    for (name, value) in env {
        command.env(name, value);
    }
    // Trace2 reads system and global configuration before Git handles -c.
    // These explicit environment values disable all three targets.
    command.envs([
        ("GIT_TRACE2", "0"),
        ("GIT_TRACE2_EVENT", "0"),
        ("GIT_TRACE2_PERF", "0"),
    ]);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let output =
        output_within_input(&mut command, git_timeout_secs(), input).map_err(|err| match err {
            Bounded::Spawn(err) if err.kind() == std::io::ErrorKind::NotFound => GitError::Missing,
            Bounded::Spawn(err) => GitError::Io(err.to_string()),
            Bounded::Wait(message) => GitError::Io(message),
            Bounded::TimedOut { seconds } => GitError::TimedOut { seconds },
        })?;
    let Some(code) = output.status.code() else {
        return Err(GitError::Killed);
    };
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if code != 0 && stderr.contains("died of signal") {
        return Err(GitError::Killed);
    }
    Ok(RawOut {
        code,
        stdout: output.stdout,
        stderr,
    })
}

/// How long `systemctl` (a session's scope) or `sudo` (`--sudo-scan`) may
/// take before it is killed and the answer is "cannot tell": seconds,
/// default 30. A hang would otherwise hold the stale-run lock and stall
/// every later run.
pub const SUBPROCESS_TIMEOUT_ENV: &str = "CKPT_SUBPROCESS_TIMEOUT_SECS";
const SUBPROCESS_TIMEOUT_DEFAULT_SECS: u64 = 30;

pub(crate) fn subprocess_timeout_secs() -> u64 {
    std::env::var(SUBPROCESS_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(SUBPROCESS_TIMEOUT_DEFAULT_SECS)
}

/// Why [`output_within`] has no output.
pub(crate) enum Bounded {
    /// The program could not be started.
    Spawn(std::io::Error),
    /// Waiting on it failed.
    Wait(String),
    /// It did not finish within `seconds` and was killed.
    TimedOut { seconds: u64 },
}

impl Bounded {
    /// Why, for a person; `program` names what was run.
    pub(crate) fn reason(&self, program: &str) -> String {
        match self {
            Bounded::Spawn(err) => format!("{program} could not be run: {err}"),
            Bounded::Wait(message) => format!("waiting on {program} failed: {message}"),
            Bounded::TimedOut { seconds } => format!(
                "{program} did not answer within {seconds} s and was stopped (set \
                 {SUBPROCESS_TIMEOUT_ENV} to allow longer)"
            ),
        }
    }
}

/// Run `command` to completion with a deadline, collecting its output (the
/// caller sets its stdin). A program that does not finish within `seconds`
/// is killed with everything it started, and this returns at once: a
/// question nobody answers is never waited on for good. Used for every
/// program the workspace code asks something (git, systemctl, sudo).
pub(crate) fn output_within(
    command: &mut Command,
    seconds: u64,
) -> Result<std::process::Output, Bounded> {
    output_within_input(command, seconds, None)
}

/// [`output_within`], writing `input` to the program's stdin (on a thread)
/// when given.
pub(crate) fn output_within_input(
    command: &mut Command,
    seconds: u64,
    input: Option<Vec<u8>>,
) -> Result<std::process::Output, Bounded> {
    use std::io::Read;
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    // Its own process group (Unix), so that the whole tree it starts (git's
    // filters and hooks, say) can be killed when the deadline passes. A
    // grandchild that outlives a killed program keeps its pipes open.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(Bounded::Spawn)?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            use std::io::Write as _;
            let _ = stdin.write_all(&input);
        });
    }
    // Drain both pipes on threads so a chatty program cannot block on a full
    // pipe while this waits for it.
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = out_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = err_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    // Polled, starting fine and backing off to 10 ms: most git calls finish
    // in a few milliseconds, and a fixed 10 ms step added up to that much
    // to every one of them.
    let mut step = std::time::Duration::from_micros(250);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    kill_tree(&mut child);
                    // Reaped if it went; not waited for if it did not (a
                    // program running as another account, such as sudo, may
                    // refuse the signal).
                    let reap_by = std::time::Instant::now() + std::time::Duration::from_secs(1);
                    while matches!(child.try_wait(), Ok(None))
                        && std::time::Instant::now() < reap_by
                    {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    // The reader threads end when every holder of the pipes
                    // is gone; they are NOT waited for here, because a holder
                    // that escaped the kill must not hold this call hostage.
                    drop((out_thread, err_thread));
                    return Err(Bounded::TimedOut { seconds });
                }
                std::thread::sleep(step);
                step = (step * 2).min(std::time::Duration::from_millis(10));
            }
            Err(err) => return Err(Bounded::Wait(err.to_string())),
        }
    };
    Ok(std::process::Output {
        status,
        stdout: out_thread.join().unwrap_or_default(),
        stderr: err_thread.join().unwrap_or_default(),
    })
}

/// Kill a program and everything it started. Unix: the process group (it was
/// put in its own, see [`output_within`]), through the `kill` utility since
/// this crate takes no unsafe and no libc. Windows: `taskkill /T`, which
/// walks the tree. The direct child is killed regardless.
fn kill_tree(child: &mut std::process::Child) {
    let pid = child.id();
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}

/// Version-control entries other than git that a tree can hold at its root.
/// This tool cannot read any of them, so one that is present is history it
/// cannot account for.
pub const OTHER_VCS_ROOT_NAMES: [&str; 8] = [
    ".hg",
    ".svn",
    ".bzr",
    "_darcs",
    "CVS",
    ".fslckout",
    "_FOSSIL_",
    ".pijul",
];

/// The name of an entry at `root` that is (or, by case, looks like) a
/// repository's own directory or file (`.git`, or one of
/// [`OTHER_VCS_ROOT_NAMES`]), if there is one. Names are compared without
/// ASCII case, as a case-insensitive volume would.
pub fn vcs_entry_at(root: &Path, names: &[&str]) -> Option<String> {
    std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| names.iter().any(|n| n.eq_ignore_ascii_case(name)))
}

/// Ask git about the working tree at `root`. `is_protected` says whether a
/// root-relative path is protected metadata (so it is not counted as an
/// untracked file of the project).
pub fn probe(root: &Path, is_protected: &(dyn Fn(&str) -> bool + Sync)) -> Vcs {
    let top = match run(
        root,
        &[
            "rev-parse",
            "--absolute-git-dir",
            "--show-toplevel",
            "--show-prefix",
        ],
    ) {
        Ok(out) => out,
        Err(GitError::Failed { stderr, .. }) if stderr.contains("not a git repository") => {
            // "Not a repository" is only an answer where there is no `.git`.
            // A `.git` that git cannot make sense of (a damaged HEAD, say) is
            // a repository we cannot read, which must never read as "none".
            return match vcs_entry_at(root, &[".git"]) {
                None => Vcs::None,
                Some(entry) => Vcs::Unknown {
                    reason: format!(
                        "`{entry}` is present at the tree's root but git cannot read it ({})",
                        stderr.lines().next().unwrap_or("").trim()
                    ),
                },
            };
        }
        Err(err) => {
            return Vcs::Unknown {
                reason: err.reason(),
            }
        }
    };
    let text = String::from_utf8_lossy(&top).into_owned();
    let mut lines = text.split('\n');
    let git_dir = lines
        .next()
        .unwrap_or("")
        .trim_end_matches('\r')
        .to_string();
    let toplevel = lines
        .next()
        .unwrap_or("")
        .trim_end_matches('\r')
        .to_string();
    let prefix = lines
        .next()
        .unwrap_or("")
        .trim_end_matches('\r')
        .to_string();
    if git_dir.is_empty() || toplevel.is_empty() {
        return Vcs::Unknown {
            reason: "git did not say where the repository is".to_string(),
        };
    }

    // The three questions are independent; ask them side by side.
    let (status, tracked) = std::thread::scope(|scope| {
        let tracked = scope.spawn(|| run(root, &["ls-files", "-v", "-z"]));
        let status = run(
            root,
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "-z",
                "--untracked-files=all",
            ],
        );
        (status, tracked.join())
    });
    let status = match status {
        Ok(out) => parse_status_v2(&out, &prefix),
        Err(err) => {
            return Vcs::Unknown {
                reason: err.reason(),
            }
        }
    };
    let (tracked, hidden) = match tracked {
        Ok(Ok(out)) => parse_ls_files_v(&out),
        Ok(Err(err)) => {
            return Vcs::Unknown {
                reason: err.reason(),
            }
        }
        Err(_) => {
            return Vcs::Unknown {
                reason: "git ls-files panicked its reader".to_string(),
            }
        }
    };

    // Unborn HEAD has nothing to be unpushed; otherwise ask. A failure here
    // leaves only this one field unknown.
    let unpushed = if status.oid.is_none() {
        Some(0)
    } else {
        run(root, &["rev-list", "--count", "HEAD", "--not", "--remotes"])
            .ok()
            .and_then(|out| String::from_utf8_lossy(&out).trim().parse::<u64>().ok())
    };

    let untracked_paths: Vec<String> = status
        .untracked
        .iter()
        .filter(|path| !is_protected(path.trim_end_matches('/')))
        .cloned()
        .collect();
    Vcs::Git(Box::new(GitFacts {
        toplevel,
        branch: status.branch,
        detached: status.detached,
        head: status.oid,
        modified: status.modified.len() as u64,
        untracked: untracked_paths.len() as u64,
        untracked_paths,
        unpushed,
        in_progress: in_progress(Path::new(&git_dir)),
        view: VcsView {
            tracked: tracked.into_iter().collect(),
            modified: status.modified.into_iter().collect(),
        },
        hidden,
    }))
}

/// A digest of everything that would make a commit, a stash or a branch move
/// visible: every ref and its object, the stash list, HEAD. `None` where there
/// is no `.git` DIRECTORY at the root (a linked worktree's history lives in a
/// shared repository this tree does not own). Cheap: no tree walk.
pub fn history_snapshot(root: &Path) -> Result<Option<String>, String> {
    let is_dir = std::fs::symlink_metadata(root.join(".git")).is_ok_and(|m| m.is_dir());
    if !is_dir {
        return Ok(None);
    }
    let mut acc = Vec::new();
    // (arguments, whether a SILENT failure is a legitimate "no": `rev-parse
    // -q --verify HEAD` on an unborn HEAD and `symbolic-ref -q HEAD` on a
    // detached one exit non-zero and print nothing)
    for (args, silent_no) in [
        // Local history only: a push updates refs/remotes/*, which is what
        // dealing with a stop looks like, not a change to what is at risk.
        (
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads",
                "refs/tags",
                "refs/stash",
                "refs/notes",
            ][..],
            false,
        ),
        (&["stash", "list", "--format=%gd %H"][..], false),
        (&["rev-parse", "-q", "--verify", "HEAD"][..], true),
        (&["symbolic-ref", "-q", "HEAD"][..], true),
    ] {
        match run(root, args) {
            Ok(out) => acc.extend_from_slice(&out),
            // An unborn HEAD or a detached one answers "no" to a question,
            // quietly: that is a fact, part of the snapshot.
            Err(GitError::Failed { stderr, .. }) if silent_no && stderr.trim().is_empty() => {
                acc.extend_from_slice(b"no");
            }
            // Anything else that went wrong (git missing, a deadline, a
            // refusal such as "dubious ownership", a damaged repository) is
            // NOT a value: a snapshot built from a failure would compare
            // equal to the next failure. The repository is unreadable.
            Err(other) => return Err(other.reason()),
        }
        acc.push(0);
    }
    Ok(Some(checkpoint_format::sha256_hex(&acc)))
}

/// `git ls-files -v -z` output: NUL-terminated `<tag> <path>`. The tag is `H`
/// for an ordinary cached file; `S` is skip-worktree and a lowercase tag is
/// assume-unchanged, both of which hide edits from `git status`. Returns every
/// tracked path and, apart, the ones git has been told not to watch.
pub fn parse_ls_files_v(out: &[u8]) -> (Vec<String>, Vec<String>) {
    let (mut tracked, mut hidden) = (Vec::new(), Vec::new());
    for part in out.split(|byte| *byte == 0).filter(|p| !p.is_empty()) {
        let (tag, path) = match part {
            [tag, b' ', path @ ..] => (*tag, String::from_utf8_lossy(path).into_owned()),
            _ => (b'H', String::from_utf8_lossy(part).into_owned()),
        };
        if tag == b'S' || tag.is_ascii_lowercase() {
            hidden.push(path.clone());
        }
        tracked.push(path);
    }
    (tracked, hidden)
}

/// `git ls-files -z` style output: NUL-terminated paths.
pub fn parse_nul_paths(out: &[u8]) -> Vec<String> {
    out.split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// What `git status --porcelain=v2 --branch -z` said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusParse {
    /// HEAD's commit, `None` before the first commit.
    pub oid: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    /// Paths of changed tracked entries (ordinary, renamed/copied, unmerged),
    /// relative to the directory git was run in.
    pub modified: Vec<String>,
    /// Untracked paths, relative to the directory git was run in; a wholly
    /// untracked directory (a nested repository) appears once, with a
    /// trailing `/`.
    pub untracked: Vec<String>,
}

/// Parse porcelain v2 `-z` output. git reports paths relative to the
/// repository top; `prefix` (`git rev-parse --show-prefix`) is the project
/// root's position inside it, so entries elsewhere are dropped and the rest
/// are made relative to the root.
pub fn parse_status_v2(out: &[u8], prefix: &str) -> StatusParse {
    let mut parsed = StatusParse::default();
    let records: Vec<String> = out
        .split(|byte| *byte == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    let relative = |path: &str| -> Option<String> {
        path.strip_prefix(prefix)
            .filter(|rest| !rest.is_empty())
            .map(str::to_string)
    };
    let mut index = 0;
    while index < records.len() {
        let record = &records[index];
        index += 1;
        if let Some(oid) = record.strip_prefix("# branch.oid ") {
            parsed.oid = (oid != "(initial)").then(|| oid.to_string());
        } else if let Some(head) = record.strip_prefix("# branch.head ") {
            if head == "(detached)" {
                parsed.detached = true;
            } else {
                parsed.branch = Some(head.to_string());
            }
        } else if record.starts_with("1 ") || record.starts_with("u ") {
            let fields = if record.starts_with("1 ") { 9 } else { 11 };
            if let Some(path) = record.splitn(fields, ' ').nth(fields - 1) {
                parsed.modified.extend(relative(path));
            }
        } else if record.starts_with("2 ") {
            // A rename or copy is followed by its origin as its own record.
            if let Some(path) = record.splitn(10, ' ').nth(9) {
                parsed.modified.extend(relative(path));
            }
            index += 1;
        } else if let Some(path) = record.strip_prefix("? ") {
            parsed.untracked.extend(relative(path));
        }
    }
    parsed
}

/// Is a merge, rebase, cherry-pick, revert or bisect underway? Read from the
/// markers git leaves in its own directory.
pub fn in_progress(git_dir: &Path) -> Option<&'static str> {
    // One that cannot be looked at is there: it stops a delete, as it should.
    let has = |name: &str| !crate::staging::gone(&git_dir.join(name));
    if has("rebase-merge") || has("rebase-apply") {
        Some("rebase")
    } else if has("MERGE_HEAD") {
        Some("merge")
    } else if has("CHERRY_PICK_HEAD") {
        Some("cherry-pick")
    } else if has("REVERT_HEAD") {
        Some("revert")
    } else if has("BISECT_LOG") {
        Some("bisect")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nul(records: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for record in records {
            out.extend_from_slice(record.as_bytes());
            out.push(0);
        }
        out
    }

    const OID: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn status_reads_branch_modified_and_untracked() {
        let out = nul(&[
            &format!("# branch.oid {OID}"),
            "# branch.head main",
            "# branch.upstream origin/main",
            "# branch.ab +1 -0",
            "1 .M N... 100644 100644 100644 aaaa bbbb src/lib.rs",
            "1 M. N... 100644 100644 100644 aaaa bbbb docs/a file.md",
            "? notes/todo.md",
            "? vendor/nested/",
            "! target/",
        ]);
        let parsed = parse_status_v2(&out, "");
        assert_eq!(parsed.oid.as_deref(), Some(OID));
        assert_eq!(parsed.branch.as_deref(), Some("main"));
        assert!(!parsed.detached);
        assert_eq!(parsed.modified, ["src/lib.rs", "docs/a file.md"]);
        assert_eq!(parsed.untracked, ["notes/todo.md", "vendor/nested/"]);
    }

    #[test]
    fn status_handles_detached_and_unborn_heads() {
        let detached = parse_status_v2(
            &nul(&[&format!("# branch.oid {OID}"), "# branch.head (detached)"]),
            "",
        );
        assert!(detached.detached);
        assert_eq!(detached.branch, None);
        assert_eq!(detached.oid.as_deref(), Some(OID));

        let unborn = parse_status_v2(
            &nul(&["# branch.oid (initial)", "# branch.head main", "? a.txt"]),
            "",
        );
        assert_eq!(unborn.oid, None);
        assert_eq!(unborn.branch.as_deref(), Some("main"));
        assert_eq!(unborn.untracked, ["a.txt"]);
    }

    #[test]
    fn status_consumes_a_rename_origin_and_reads_unmerged_paths() {
        let out = nul(&[
            "2 R. N... 100644 100644 100644 aaaa bbbb R100 new name.rs",
            "old name.rs",
            "u UU N... 100644 100644 100644 100644 aaaa bbbb cccc conflict.rs",
            "? after.txt",
        ]);
        let parsed = parse_status_v2(&out, "");
        // The origin record is not mistaken for a path of its own.
        assert_eq!(parsed.modified, ["new name.rs", "conflict.rs"]);
        assert_eq!(parsed.untracked, ["after.txt"]);
    }

    #[test]
    fn status_paths_are_made_relative_to_a_project_below_the_repository_top() {
        let out = nul(&[
            "1 .M N... 100644 100644 100644 aaaa bbbb sub/proj/a.rs",
            "1 .M N... 100644 100644 100644 aaaa bbbb other/b.rs",
            "? sub/proj/new.txt",
            "? sub/elsewhere.txt",
        ]);
        let parsed = parse_status_v2(&out, "sub/proj/");
        assert_eq!(parsed.modified, ["a.rs"]);
        assert_eq!(parsed.untracked, ["new.txt"]);
    }

    #[test]
    fn nul_paths_skip_empty_records() {
        assert_eq!(parse_nul_paths(b"a\0dir/b c\0"), ["a", "dir/b c"]);
        // ls-files -v: H cached, S skip-worktree, lowercase assume-unchanged.
        let (tracked, hidden) = parse_ls_files_v(b"H a\0S dir/b c\0h d.txt\0H e\0");
        assert_eq!(tracked, ["a", "dir/b c", "d.txt", "e"]);
        assert_eq!(hidden, ["dir/b c", "d.txt"]);
        assert!(parse_nul_paths(b"").is_empty());
    }

    #[test]
    fn in_progress_reads_git_dir_markers() {
        let dir = std::env::temp_dir().join(format!("ckpt-ws-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(in_progress(&dir), None);
        std::fs::write(dir.join("MERGE_HEAD"), "x").unwrap();
        assert_eq!(in_progress(&dir), Some("merge"));
        std::fs::create_dir(dir.join("rebase-merge")).unwrap();
        assert_eq!(in_progress(&dir), Some("rebase"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

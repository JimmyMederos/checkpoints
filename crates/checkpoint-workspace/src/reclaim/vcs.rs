//! What reclaim must know about a tree's version control before it may
//! delete the tree, and the refusals that follow.
//!
//! The question is never "is the work committed" (uncommitted and untracked
//! files are ordinary project data and are rescued) but "does deleting this
//! directory destroy history that exists nowhere else". Where the history
//! lives decides the answer:
//!
//! - **A linked git worktree** (its `.git` is a file; the repository is
//!   elsewhere). Commits live in the shared repository and survive the
//!   deletion. Commits on the worktree's branch that no remote has are
//!   still safe there, but the owner must say so (`--keep-branch`). A
//!   detached HEAD with commits that no branch, tag or remote holds is the
//!   exception: the worktree's own HEAD is the only thing naming them, and
//!   removing the worktree registration makes them unreachable, so that
//!   refuses whatever the flag says. So does a ref that only this worktree
//!   has (`refs/worktree/*`, `refs/bisect/*`, `refs/rewritten/*`) and that
//!   alone names something. Stashes are repository-wide and safe.
//! - **A standalone clone** (the repository is the tree's own `.git`).
//!   Everything in it, local branches, tags, stashes and every linked
//!   worktree registered with it, is deleted with the tree, so unpushed
//!   commits, stashes and other worktrees refuse, and `--keep-branch` cannot
//!   help: nothing can be kept in a directory that is being deleted.
//! - A staged draft can differ from both the commit and the file the
//!   rescue saves. The index goes with either kind of tree.
//! - A merge, rebase, cherry-pick, revert or bisect in progress refuses in
//!   both: its state lives in git's directory for the tree and would go
//!   with it.
//! - Anything the tool cannot see into (jj, Sapling, a subdirectory of a
//!   bigger repository, a git that will not answer) refuses: "cannot tell"
//!   is never read as "nothing to lose".
//!
//! [`blockers`] is a pure function over the facts, unit-tested without git;
//! [`probe`] gathers the facts by running `git`.

use std::path::{Path, PathBuf};

use checkpoint_format::{CheckpointError, JsonObject};

use super::{advice::branch_command, tree_checks::InUse};
use crate::git::{in_progress, run, GitError};

/// The refusal codes that mean "could not find out", not "found a problem":
/// they exit 3 (cannot tell) wherever they surface.
pub const CANNOT_TELL_CODES: [&str; 5] = [
    "ws/cannot-tell",
    "ws/vcs-unknown",
    "ws/marker-unreadable",
    "ws/path-unreadable",
    "ws/policy-unreadable",
];

/// Why a reclaim refuses, as data (the CLI prints it, `--json` carries it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocker {
    /// A stable `ws/...` code.
    pub code: &'static str,
    pub message: String,
    /// `true` when the refusal is "cannot tell" (exit 3), not a verdict.
    pub cannot_tell: bool,
    /// Who uses the tree, when that is what refuses (Windows).
    pub in_use: Option<Box<InUse>>,
}

impl Blocker {
    /// A blocker built from a refusal code: "could not find out" codes are
    /// cannot-tell, anything else is a verdict.
    pub(crate) fn from_code(code: &'static str, message: impl Into<String>) -> Blocker {
        if CANNOT_TELL_CODES.contains(&code) {
            Blocker::cannot_tell(code, message)
        } else {
            Blocker::verdict(code, message)
        }
    }

    pub(crate) fn verdict(code: &'static str, message: impl Into<String>) -> Blocker {
        Blocker {
            code,
            message: message.into(),
            cannot_tell: false,
            in_use: None,
        }
    }

    pub(crate) fn cannot_tell(code: &'static str, message: impl Into<String>) -> Blocker {
        Blocker {
            code,
            message: message.into(),
            cannot_tell: true,
            in_use: None,
        }
    }

    #[cfg(windows)]
    pub(crate) fn with_in_use(mut self, in_use: InUse) -> Blocker {
        self.in_use = Some(Box::new(in_use));
        self
    }

    /// Could this be over by itself: a look that got no answer, or programs
    /// none of which is shown to be this user's (a virus scanner)?
    pub(crate) fn passing(&self) -> bool {
        let others = |in_use: &InUse| in_use.holders.iter().all(|h| h.mine != Some(true));
        self.cannot_tell || self.in_use.as_deref().is_some_and(others)
    }

    /// What `--json` says besides the code and the message: nothing, but for
    /// a tree in use.
    pub fn detail(&self) -> JsonObject {
        let mut detail = JsonObject::new();
        if let Some(in_use) = &self.in_use {
            in_use.describe_into(&mut detail);
        }
        detail
    }

    /// `error` with what [`Self::detail`] says added.
    pub(crate) fn attach_to(&self, mut error: CheckpointError) -> CheckpointError {
        if let Some(in_use) = &self.in_use {
            in_use.describe_into(&mut error.detail);
        }
        error
    }

    /// The refusal this blocker is, with `what_now` after its message.
    pub fn refuse(&self, what_now: &str) -> CheckpointError {
        checkpoint_format::error::refusal(
            self.code,
            format!("{}. {what_now}", self.message),
            self.detail(),
        )
    }
}

/// Where a git repository's own storage lives relative to the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    /// Inside the tree (a standalone clone): deleted with it.
    InsideTree,
    /// Outside the tree (a linked worktree or a submodule): survives.
    Outside,
}

/// The facts about a git tree that reclaim decides on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitReclaim {
    pub storage: Storage,
    /// The tree.
    pub root: PathBuf,
    /// `git_dir != common_dir`: a linked worktree.
    pub linked: bool,
    /// This worktree's git directory (absolute, resolved).
    pub git_dir: PathBuf,
    /// The repository's shared git directory (absolute, resolved).
    pub common_dir: PathBuf,
    pub branch: Option<String>,
    pub detached: bool,
    pub head: Option<String>,
    /// Commits of HEAD that no remote-tracking ref holds.
    pub unpushed_head: u64,
    /// Standalone only: commits of any local branch, tag or HEAD that no
    /// remote-tracking ref holds.
    pub unpushed_all: u64,
    /// Detached only: commits of HEAD that no branch, tag or remote holds.
    pub unheld_head: u64,
    /// Linked only: a ref of the worktree's own that names something no
    /// branch, tag or remote holds. [`probe_last_look`] does not ask.
    pub unheld_ref: Option<String>,
    /// Standalone only: stash entries in the repository deleted with the
    /// tree. 0 when the repository is outside the tree (a linked worktree's
    /// stashes are the shared repository's, and stay).
    pub stashes: u64,
    /// An index different from HEAD. Recycle checks this separately.
    pub staged: bool,
    pub in_progress: Option<&'static str>,
    /// Standalone only: other worktrees registered with this repository.
    pub other_worktrees: u64,
    /// Linked only: `git worktree lock` was used.
    pub locked: bool,
}

/// What is known about the tree's version control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VcsReclaim {
    /// git says this is not a repository.
    None,
    Git(Box<GitReclaim>),
    /// A VCS this tool cannot inspect, or a layout it will not reason about.
    Unsupported {
        kind: String,
        reason: String,
    },
    /// The facts could not be obtained.
    Unknown {
        reason: String,
    },
}

/// The refusals the facts imply. `keep_branch` is the owner's statement
/// that commits left on a branch in a shared repository are intended.
pub fn blockers(vcs: &VcsReclaim, keep_branch: bool) -> Vec<Blocker> {
    let mut out = Vec::new();
    let git = match vcs {
        VcsReclaim::None => return out,
        VcsReclaim::Unsupported { kind, reason } => {
            out.push(Blocker::verdict(
                "ws/vcs-unsupported",
                format!(
                    "this tree uses {kind}, which reclaim cannot inspect for work that exists \
                     nowhere else: {reason}"
                ),
            ));
            return out;
        }
        VcsReclaim::Unknown { reason } => {
            out.push(Blocker::cannot_tell(
                "ws/vcs-unknown",
                format!("the version-control state could not be read: {reason}"),
            ));
            return out;
        }
        VcsReclaim::Git(git) => git,
    };
    if let Some(kind) = git.in_progress {
        out.push(Blocker::verdict(
            "ws/vcs-in-progress",
            format!(
                "a {kind} is in progress; its state would be deleted with the tree. Finish or \
                 abort it first"
            ),
        ));
    } else if git.staged {
        out.push(Blocker::verdict(
            "ws/reclaim-staged",
            "Git has staged changes. The rescue saves working files, and the index would be \
             deleted. Preserve the staged version separately before reclaiming",
        ));
    }
    match git.storage {
        Storage::InsideTree => {
            if git.unpushed_all > 0 {
                out.push(Blocker::verdict(
                    "ws/clone-unpushed-commits",
                    format!(
                        "this clone holds {} commit(s) no remote has, and its repository is \
                         inside the tree that reclaim deletes: --keep-branch cannot keep \
                         anything here. Push them first",
                        git.unpushed_all
                    ),
                ));
            }
            if git.stashes > 0 {
                out.push(Blocker::verdict(
                    "ws/clone-stashes",
                    format!(
                        "this clone has {} stash entr{} in its own repository, which reclaim \
                         deletes. Apply or drop them first",
                        git.stashes,
                        if git.stashes == 1 { "y" } else { "ies" }
                    ),
                ));
            }
            if git.other_worktrees > 0 {
                out.push(Blocker::verdict(
                    "ws/clone-has-worktrees",
                    format!(
                        "{} other git worktree(s) are registered with this clone and would be \
                         orphaned. Reclaim them first",
                        git.other_worktrees
                    ),
                ));
            }
        }
        Storage::Outside => {
            if git.locked {
                out.push(Blocker::verdict(
                    "ws/worktree-locked",
                    "this git worktree is locked (`git worktree lock`); unlock it to reclaim it",
                ));
            }
            if git.detached && git.unheld_head > 0 {
                out.push(Blocker::verdict(
                    "ws/detached-commits",
                    format!(
                        "HEAD is detached with {} commit(s) that no branch, tag or remote holds; \
                         removing the worktree would make them unreachable and --keep-branch \
                         has no branch to keep. Create a branch ({}) or push",
                        git.unheld_head,
                        branch_command(&git.root, "")
                    ),
                ));
            }
            if let Some(name) = &git.unheld_ref {
                out.push(Blocker::verdict(
                    "ws/worktree-ref-commits",
                    format!(
                        "{name}, a ref that only this worktree has, names work that no branch, \
                         tag or remote holds; removing the worktree removes the ref. Create a \
                         branch ({}), or delete the ref",
                        branch_command(&git.root, name)
                    ),
                ));
            }
            let stranded = git.detached && git.unheld_head > 0;
            if git.unpushed_head > 0 && !keep_branch && !stranded {
                let place = match &git.branch {
                    Some(branch) => format!("branch {branch}"),
                    None => "the commits of this detached HEAD".to_string(),
                };
                out.push(Blocker::verdict(
                    "ws/unpushed-commits",
                    format!(
                        "{} commit(s) are not on any remote. They live in the shared \
                         repository, so reclaim does not delete them: push, or pass \
                         --keep-branch to keep {place} where it is",
                        git.unpushed_head
                    ),
                ));
            }
        }
    }
    out
}

fn text(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).trim().to_string()
}

fn count(root: &Path, args: &[&str]) -> Result<u64, String> {
    let out = run(root, args).map_err(|e| e.reason())?;
    text(out)
        .parse::<u64>()
        .map_err(|_| format!("git {} gave no number", args.join(" ")))
}

/// Is everything `object` leads to held by a branch, a tag or a
/// remote-tracking ref?
pub(crate) fn held(root: &Path, object: &str) -> Result<bool, GitError> {
    let mut args = vec!["rev-list", "--objects", object, "--not"];
    args.extend(["--branches", "--tags", "--remotes"]);
    run(root, &args).map(|out| out.is_empty())
}

/// The first ref that only the worktree at `root` has and that names something
/// not [`held`]. One that git cannot read is no answer.
fn unheld_ref(root: &Path) -> Result<Option<String>, String> {
    let mut args = vec!["for-each-ref", "--format=%(objectname) %(refname)"];
    args.extend(["refs/worktree", "refs/bisect", "refs/rewritten"]);
    let out = crate::git::run_raw(root, &[], &[], None, None, &args).map_err(|e| e.reason())?;
    if out.code != 0 || !out.stderr.trim().is_empty() {
        return Err(crate::git::failure_line(&out.stderr).to_string());
    }
    for line in text(out.stdout).lines() {
        let (object, name) = line
            .split_once(' ')
            .ok_or_else(|| format!("git said {line:?}"))?;
        if !held(root, object).map_err(|e| e.reason())? {
            return Ok(Some(name.to_string()));
        }
    }
    Ok(None)
}

/// Resolve what git printed as a path (it may be relative to `root`), in
/// the plain form [`checkpoint_fs::ntfs::real_path`] gives, so it compares
/// with the tree's recorded path (git prints `C:/x`; `canonicalize` alone
/// answers `\\?\C:\x`, and no comparison with a recorded path matched).
fn resolved(root: &Path, printed: &str) -> PathBuf {
    let path = Path::new(printed);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    checkpoint_fs::ntfs::real_path(&joined).unwrap_or(joined)
}

/// Gather the facts about the tree at `root` (already canonical).
/// If the tree's `.git` is a file naming a git directory inside the tree, that
/// directory.
fn gitdir_inside_tree(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if !std::fs::symlink_metadata(&dot_git).ok()?.is_file() {
        return None;
    }
    // Bounded: on Windows a program's lease on the file could hold it up.
    let text = checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(&dot_git)).ok()?;
    let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    let resolved = checkpoint_fs::ntfs::real_path(&root.join(target)).ok()?;
    let root_real = checkpoint_fs::ntfs::real_path(root).ok()?;
    (!checkpoint_fs::ntfs::same_path(&resolved, &root_real)
        && checkpoint_fs::ntfs::path_within(&resolved, &root_real))
    .then_some(resolved)
}

/// Ask the index itself, even when the worktree has moved or is gone.
/// A writer may still be preparing a different index in its lock file.
pub(super) fn staged(admin: &Path) -> Result<bool, String> {
    let unlocked = || {
        if crate::staging::gone(&admin.join("index.lock")) {
            Ok(())
        } else {
            Err("index.lock is present or unreadable".to_string())
        }
    };
    unlocked()?;
    match std::fs::symlink_metadata(admin.join("index")) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err("the index is not a regular file".to_string()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.to_string()),
    }
    let changed = crate::git::staged(admin, ".")?;
    unlocked()?;
    Ok(changed)
}

pub fn probe(root: &Path) -> VcsReclaim {
    probe_with(root, true)
}

/// [`probe`] for a caller that does not read the count of commits no remote
/// has (`unpushed_head`, reported 0) nor of the worktree's own refs
/// (`unheld_ref`, reported `None`): a recycle's last looks, which read
/// whether HEAD is detached, what only it holds and an operation in
/// progress, and its plan, which keeps the branch. It judges those refs
/// itself, and checks the index separately (`staged`, reported false).
pub fn probe_last_look(root: &Path) -> VcsReclaim {
    probe_with(root, false)
}

fn probe_with(root: &Path, whole: bool) -> VcsReclaim {
    for name in [".jj", ".sl"] {
        if !crate::staging::gone(&root.join(name)) {
            return VcsReclaim::Unsupported {
                kind: name.trim_start_matches('.').to_string(),
                reason: format!("`{name}` is present at the tree's root"),
            };
        }
    }
    // History this tool cannot read at all is history it cannot account for.
    if let Some(entry) = crate::git::vcs_entry_at(root, &crate::git::OTHER_VCS_ROOT_NAMES) {
        return VcsReclaim::Unknown {
            reason: format!(
                "`{entry}` is present at the tree's root, and this tool cannot read that kind \
                 of repository"
            ),
        };
    }
    // A `.git` FILE (`gitdir: <path>`) whose repository lives inside this very
    // tree is a repository the delete would take apart in the wrong order:
    // its directory is ordinary tree content to the walk, not the guarded
    // `.git`. Not something to guess about.
    if let Some(inside) = gitdir_inside_tree(root) {
        return VcsReclaim::Unknown {
            reason: format!(
                "`.git` is a file whose gitdir ({}) is inside the tree, so the repository would \
                 be deleted piecemeal; move the git directory outside the tree first",
                inside.display()
            ),
        };
    }
    let top = match run(
        root,
        &[
            "rev-parse",
            "--absolute-git-dir",
            "--git-common-dir",
            "--show-toplevel",
        ],
    ) {
        Ok(out) => text(out),
        Err(GitError::Failed { stderr, .. }) if stderr.contains("not a git repository") => {
            // See git::probe: a `.git` that git cannot describe is "cannot
            // tell", never "no repository here".
            return match crate::git::vcs_entry_at(root, &[".git"]) {
                None => VcsReclaim::None,
                Some(entry) => VcsReclaim::Unknown {
                    reason: format!(
                        "`{entry}` is present at the tree's root but git cannot read it ({})",
                        stderr.lines().next().unwrap_or("").trim()
                    ),
                },
            };
        }
        Err(err) => {
            return VcsReclaim::Unknown {
                reason: err.reason(),
            }
        }
    };
    let mut lines = top.lines();
    let (Some(git_dir), Some(common_dir), Some(toplevel)) =
        (lines.next(), lines.next(), lines.next())
    else {
        return VcsReclaim::Unknown {
            reason: "git did not say where the repository is".to_string(),
        };
    };
    let git_dir = resolved(root, git_dir);
    let common_dir = resolved(root, common_dir);
    let toplevel = resolved(root, toplevel);
    let root_real = checkpoint_fs::ntfs::real_path(root).unwrap_or_else(|_| root.to_path_buf());
    if !checkpoint_fs::ntfs::same_path(&toplevel, &root_real) {
        return VcsReclaim::Unsupported {
            kind: "git (subdirectory)".to_string(),
            reason: format!(
                "the tree is a subdirectory of the repository at {}; deleting it would show as \
                 deletions in that repository's working tree",
                toplevel.display()
            ),
        };
    }
    let storage = if checkpoint_fs::ntfs::path_within(&common_dir, &root_real) {
        Storage::InsideTree
    } else {
        Storage::Outside
    };
    let linked = !checkpoint_fs::ntfs::same_path(&git_dir, &common_dir);

    let unreadable = |what: &str, why: String| VcsReclaim::Unknown {
        reason: format!("{what}: {why}"),
    };
    let head = match run(root, &["rev-parse", "-q", "--verify", "HEAD"]) {
        Ok(out) => Some(text(out)),
        // Unborn: no commits yet.
        Err(GitError::Failed { .. }) => None,
        Err(err) => return unreadable("HEAD", err.reason()),
    };
    let branch = match run(root, &["symbolic-ref", "-q", "--short", "HEAD"]) {
        Ok(out) => Some(text(out)),
        Err(GitError::Failed { .. }) => None,
        Err(err) => return unreadable("the branch", err.reason()),
    };
    let detached = head.is_some() && branch.is_none();

    let (mut unpushed_head, mut unpushed_all, mut unheld_head) = (0, 0, 0);
    if head.is_some() {
        if whole {
            unpushed_head =
                match count(root, &["rev-list", "--count", "HEAD", "--not", "--remotes"]) {
                    Ok(n) => n,
                    Err(why) => return unreadable("unpushed commits", why),
                };
        }
        if storage == Storage::InsideTree {
            unpushed_all = match count(
                root,
                &[
                    "rev-list",
                    "--count",
                    "--branches",
                    "--tags",
                    "HEAD",
                    "--not",
                    "--remotes",
                ],
            ) {
                Ok(n) => n,
                Err(why) => return unreadable("unpushed commits on local branches", why),
            };
        }
        if detached {
            unheld_head = match count(
                root,
                &[
                    "rev-list",
                    "--count",
                    "HEAD",
                    "--not",
                    "--branches",
                    "--tags",
                    "--remotes",
                ],
            ) {
                Ok(n) => n,
                Err(why) => return unreadable("commits held only by HEAD", why),
            };
        }
    } else if storage == Storage::InsideTree {
        // An unborn HEAD can still sit beside other local branches.
        unpushed_all = match count(
            root,
            &[
                "rev-list",
                "--count",
                "--branches",
                "--tags",
                "--not",
                "--remotes",
            ],
        ) {
            Ok(n) => n,
            Err(why) => return unreadable("unpushed commits on local branches", why),
        };
    }
    let unheld_ref = match (linked && whole).then(|| unheld_ref(root)).transpose() {
        Ok(found) => found.flatten(),
        Err(why) => return unreadable("the refs that only this worktree has", why),
    };
    // Stashes live in the common repository (`refs/stash`), so only a
    // repository inside the tree loses them; a linked worktree's reclaim
    // leaves the main repository's stashes where they are (issue #104).
    let stashes = if storage == Storage::InsideTree {
        match run(root, &["stash", "list"]) {
            Ok(out) => text(out).lines().filter(|l| !l.trim().is_empty()).count() as u64,
            Err(err) => return unreadable("stashes", err.reason()),
        }
    } else {
        0
    };
    let other_worktrees = if storage == Storage::InsideTree {
        match run(root, &["worktree", "list", "--porcelain"]) {
            Ok(out) => (text(out)
                .lines()
                .filter(|l| l.starts_with("worktree "))
                .count() as u64)
                .saturating_sub(1),
            Err(err) => return unreadable("worktrees", err.reason()),
        }
    } else {
        0
    };
    // A lock a stale reclaim's quarantine took is that reclaim's own (H114);
    // a `ckpt <nonce>` lock on a ready workspace's registration is the one
    // its own `ws new`/`ws restore` left when it stopped between its ready
    // record and its unlock, removed by the verb before it acts (review
    // round 9). Neither is the owner's.
    let locked = linked
        && !crate::staging::gone(&git_dir.join("locked"))
        && !super::cleanup::is_quarantine_lock(&git_dir)
        && !crate::restore::git::lock_reason_of(&git_dir)
            .is_some_and(|r| crate::restore::git::is_ckpt_lock(&r));
    let staged = match whole.then(|| staged(&git_dir)) {
        Some(Ok(changed)) => changed,
        Some(Err(why)) => return unreadable("the Git index", why),
        None => false,
    };
    VcsReclaim::Git(Box::new(GitReclaim {
        staged,
        storage,
        root: root.to_path_buf(),
        linked,
        in_progress: in_progress(&git_dir),
        git_dir,
        common_dir,
        branch,
        detached,
        head,
        unpushed_head,
        unpushed_all,
        unheld_head,
        unheld_ref,
        stashes,
        other_worktrees,
        locked,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that is shown to be this user's is not over by itself; one
    /// whose owner Windows does not tell may be, and a look without an answer.
    #[test]
    fn only_this_users_program_is_there_to_stay() {
        use crate::reclaim::{Holding, InUse};
        let held_by = |mine: &[Option<bool>]| Blocker {
            in_use: Some(Box::new(InUse {
                holders: mine
                    .iter()
                    .map(|mine| Holding {
                        pid: 7,
                        command: None,
                        mine: *mine,
                        how: "file",
                        path: "a".into(),
                        entries: 1,
                    })
                    .collect(),
                ..InUse::default()
            })),
            ..Blocker::verdict("ws/in-use", "in use")
        };
        assert!(held_by(&[None]).passing() && held_by(&[Some(false), None]).passing());
        assert!(!held_by(&[Some(true)]).passing());
        assert!(!held_by(&[None, Some(true)]).passing());
        assert!(Blocker::cannot_tell("ws/cannot-tell", "no answer").passing());
        assert!(!Blocker::verdict("ws/unpushed-commits", "work").passing());
    }

    fn linked() -> GitReclaim {
        GitReclaim {
            storage: Storage::Outside,
            root: "/ws/w".into(),
            linked: true,
            git_dir: "/repo/.git/worktrees/w".into(),
            common_dir: "/repo/.git".into(),
            branch: Some("feature".into()),
            detached: false,
            head: Some("a".repeat(40)),
            unpushed_head: 0,
            unpushed_all: 0,
            unheld_head: 0,
            unheld_ref: None,
            stashes: 0,
            staged: false,
            in_progress: None,
            other_worktrees: 0,
            locked: false,
        }
    }

    fn clone_facts() -> GitReclaim {
        GitReclaim {
            storage: Storage::InsideTree,
            linked: false,
            git_dir: "/ws/c/.git".into(),
            common_dir: "/ws/c/.git".into(),
            ..linked()
        }
    }

    fn codes(vcs: &VcsReclaim, keep: bool) -> Vec<&'static str> {
        blockers(vcs, keep).iter().map(|b| b.code).collect()
    }

    fn git(facts: GitReclaim) -> VcsReclaim {
        VcsReclaim::Git(Box::new(facts))
    }

    #[test]
    fn a_clean_tree_and_a_tree_without_git_have_no_blockers() {
        assert!(codes(&VcsReclaim::None, false).is_empty());
        assert!(codes(&git(linked()), false).is_empty());
        assert!(codes(&git(clone_facts()), false).is_empty());
    }

    #[test]
    fn unpushed_commits_on_a_linked_worktree_need_keep_branch() {
        let facts = GitReclaim {
            unpushed_head: 2,
            ..linked()
        };
        assert_eq!(codes(&git(facts.clone()), false), ["ws/unpushed-commits"]);
        assert!(codes(&git(facts), true).is_empty());
    }

    #[test]
    fn a_detached_head_with_unheld_commits_refuses_even_with_keep_branch() {
        let facts = GitReclaim {
            branch: None,
            detached: true,
            unpushed_head: 3,
            unheld_head: 3,
            ..linked()
        };
        assert_eq!(codes(&git(facts.clone()), true), ["ws/detached-commits"]);
        assert_eq!(codes(&git(facts), false), ["ws/detached-commits"]);
        // Detached but every commit is held by some branch: an ordinary
        // unpushed case that --keep-branch settles.
        let held = GitReclaim {
            branch: None,
            detached: true,
            unpushed_head: 3,
            unheld_head: 0,
            ..linked()
        };
        assert_eq!(codes(&git(held.clone()), false), ["ws/unpushed-commits"]);
        assert!(codes(&git(held), true).is_empty());
    }

    #[test]
    fn a_standalone_clone_cannot_keep_anything_so_keep_branch_does_not_help() {
        let facts = GitReclaim {
            unpushed_all: 1,
            unpushed_head: 1,
            ..clone_facts()
        };
        assert_eq!(
            codes(&git(facts.clone()), false),
            ["ws/clone-unpushed-commits"]
        );
        assert_eq!(codes(&git(facts), true), ["ws/clone-unpushed-commits"]);
    }

    #[test]
    fn clone_stashes_and_worktrees_refuse_but_linked_stashes_do_not() {
        let facts = GitReclaim {
            stashes: 2,
            other_worktrees: 1,
            ..clone_facts()
        };
        assert_eq!(
            codes(&git(facts), false),
            ["ws/clone-stashes", "ws/clone-has-worktrees"]
        );
        // Stashes are repository-wide: a linked worktree's removal keeps them.
        let shared = GitReclaim {
            stashes: 4,
            ..linked()
        };
        assert!(codes(&git(shared), false).is_empty());
    }

    #[test]
    fn in_progress_operations_and_locks_refuse_in_both_layouts() {
        for facts in [linked(), clone_facts()] {
            let busy = GitReclaim {
                in_progress: Some("rebase"),
                ..facts
            };
            assert_eq!(codes(&git(busy), true), ["ws/vcs-in-progress"]);
        }
        let locked = GitReclaim {
            locked: true,
            ..linked()
        };
        assert_eq!(codes(&git(locked), false), ["ws/worktree-locked"]);
    }

    #[test]
    fn what_cannot_be_inspected_refuses_and_unknown_is_cannot_tell() {
        let jj = VcsReclaim::Unsupported {
            kind: "jj".into(),
            reason: "`.jj` is present".into(),
        };
        let found = blockers(&jj, true);
        assert_eq!(found[0].code, "ws/vcs-unsupported");
        assert!(!found[0].cannot_tell);
        let unknown = VcsReclaim::Unknown {
            reason: "git failed".into(),
        };
        let found = blockers(&unknown, true);
        assert_eq!(found[0].code, "ws/vcs-unknown");
        assert!(found[0].cannot_tell);
    }
}

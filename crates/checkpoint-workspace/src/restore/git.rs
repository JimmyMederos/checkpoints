//! Putting version control back around a restored tree.
//!
//! The rescue holds project files, never a repository (`.git` is protected
//! metadata: no capture saves it). What git needs is what the reclaim
//! recorded ([`GitRecord`]): the layout, the branch, the commit HEAD named and
//! the shared repository. Three layouts:
//!
//! - **Linked worktree.** The repository outlives the reclaim (a reclaim
//!   removes only the worktree's registration). The restored tree is
//!   registered with it again ONLY when the branch still points at the
//!   recorded commit and no worktree has it checked out (a detached HEAD:
//!   when the commit is still there). `git worktree add --no-checkout`
//!   registers a scratch directory beside the target (nothing is checked
//!   out, no file is written but the `.git` file), that `.git` file is moved
//!   into the restored tree, `git worktree repair` points the registration at
//!   it, and `git read-tree HEAD` fills the index without touching a file:
//!   `git status` then shows exactly the edits and untracked files the tree
//!   had when it was reclaimed. No ref is created, moved or deleted.
//!   Otherwise (the branch moved on, is checked out elsewhere, the commit or
//!   the repository is gone, or a registration ckpt cannot prove is its own
//!   is there) the files are restored alone, and the output says in words
//!   what git has and that ckpt left it alone: no re-attach commands are
//!   printed (review round 8: followed after the owner made the tree a
//!   worktree, they replaced its `.git` and lost its commit).
//! - **Standalone clone.** Its `.git` was deleted with the tree and was never
//!   in the rescue; nothing here fabricates one. Reclaim refused to run with
//!   unpushed commits, so everything committed is on a remote: the output
//!   names the remote and the commit (no commands; cloning needs the
//!   network and credentials, which do not belong inside a restore).
//! - **Anything else** (no git, a repository outside the tree that is not a
//!   linked worktree, a record from before the facts were recorded): files
//!   only, and the output says which.
//!
//! Every git call goes through [`crate::git::run`] / `run_writing`: the
//! environment that redirects git is removed, fsmonitor and (for the calls
//! that write) hooks are off, and a git that hangs is killed.

use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_store::seam::crash_point;

use crate::git::{run, run_writing};
use crate::registry::{GitRecord, VcsCleanup};

mod claim;
mod registrations;
pub(crate) use claim::*;
pub(crate) use registrations::*;

/// What restoring will do about version control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitPlan {
    /// The tree was not under version control.
    NotGit,
    /// Register the restored tree as a linked worktree again.
    Attach(Attach),
    /// Restore the files alone; `commands` re-attach them by hand.
    FilesOnly {
        /// `linked_worktree`, `standalone_clone`, `external_repository` or
        /// `unknown`.
        layout: &'static str,
        reason: String,
        commands: Vec<String>,
    },
}

/// A linked worktree to register again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attach {
    pub common_dir: PathBuf,
    /// The branch to check out (it points at `head`); `None`: detached.
    pub branch: Option<String>,
    pub head: String,
    /// `ws new`: create `branch` at `head` (`worktree add -b`) instead of
    /// checking out an existing one.
    pub new_branch: bool,
    /// `ws new`: the index to install instead of `git read-tree HEAD` (built
    /// from the blob ids and the stat of every file just written), written
    /// only when the registration has no index yet.
    pub prepared_index: Option<std::sync::Arc<Vec<u8>>>,
    /// Sync the prepared index before it is renamed into place.
    pub durable: bool,
    /// Where `git worktree add` runs (default: the common directory). git
    /// copies the CURRENT worktree's `config.worktree` (and sparse settings)
    /// into the new one, so `ws new` runs it from the project, whose
    /// configuration its plan judged (review 2, finding 4). `ws restore`
    /// keeps the common directory: the main worktree's, as `git -C <repo>
    /// worktree add` gives.
    pub cwd: Option<PathBuf>,
    /// The reason the registration is locked with while it is made (`ckpt
    /// <nonce>`, the run's own): how a run that resumes this attach tells
    /// the registration it made from any other at that path (review round
    /// 6, finding 1). The caller unlocks it once it has recorded the attach.
    /// `None`: a resume proves nothing, and stops.
    pub lock: Option<String>,
}

impl GitPlan {
    pub fn layout(&self) -> &'static str {
        match self {
            GitPlan::NotGit => "plain",
            GitPlan::Attach(_) => "linked_worktree",
            GitPlan::FilesOnly { layout, .. } => layout,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("layout", JsonValue::from(self.layout()));
        match self {
            GitPlan::NotGit => {
                o.set("kind", JsonValue::from("none"));
            }
            GitPlan::Attach(attach) => {
                o.set("kind", JsonValue::from("attach"));
                o.set(
                    "branch",
                    attach
                        .branch
                        .as_deref()
                        .map_or(JsonValue::Null, JsonValue::from),
                );
                o.set("head", JsonValue::from(attach.head.as_str()));
                o.set(
                    "repository",
                    JsonValue::from(attach.common_dir.to_string_lossy().as_ref()),
                );
            }
            GitPlan::FilesOnly {
                reason, commands, ..
            } => {
                o.set("kind", JsonValue::from("files_only"));
                o.set("reason", JsonValue::from(reason.as_str()));
                o.set(
                    "commands",
                    JsonValue::Array(
                        commands
                            .iter()
                            .map(|c| JsonValue::from(c.as_str()))
                            .collect(),
                    ),
                );
            }
        }
        JsonValue::Object(o)
    }
}

/// Quote for `/bin/sh`.
pub(crate) fn q(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn text(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).trim().to_string()
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

/// The worktrees the repository at `common` lists: `(path, branch ref)`.
fn worktrees(common: &Path) -> Result<Vec<(String, Option<String>)>, String> {
    let out = run(common, &["worktree", "list", "--porcelain"]).map_err(|e| e.reason())?;
    let mut rows: Vec<(String, Option<String>)> = Vec::new();
    for line in text(out).lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            rows.push((path.to_string(), None));
        } else if let Some(branch) = line.strip_prefix("branch ") {
            if let Some(last) = rows.last_mut() {
                last.1 = Some(branch.to_string());
            }
        }
    }
    Ok(rows)
}

/// Decide what to do about git. Asks git (read-only); writes nothing.
/// `Err`: git did not answer a question the plan asks (it died, could not
/// run, timed out): nothing is decided, and the restore stops.
pub fn plan(
    git: Option<&GitRecord>,
    cleanup: Option<&VcsCleanup>,
    target: &Path,
) -> Result<GitPlan, String> {
    let Some(record) = git else {
        // A record from before the facts were recorded: a linked worktree
        // still says so through its cleanup.
        if let Some(cleanup) = cleanup {
            return Ok(GitPlan::FilesOnly {
                layout: "linked_worktree",
                reason: format!(
                    "the workspace was a linked worktree of {}, but its reclaim was recorded \
                     before the branch and commit were, so the files are restored without git",
                    cleanup.common_dir
                ),
                commands: Vec::new(),
            });
        }
        return Ok(GitPlan::NotGit);
    };
    Ok(match record.layout.as_str() {
        "linked_worktree" => return plan_linked(record, target),
        // Described, never scripted (review round 9): what the clone was,
        // so the owner can clone it again their own way.
        "standalone_clone" => GitPlan::FilesOnly {
            layout: "standalone_clone",
            reason: format!(
                "the workspace was a standalone clone{}{}: its .git was deleted with the tree \
                 and is not in the rescue (a rescue never holds a repository), so the files \
                 are restored as plain files, without git (reclaim refused to run with unpushed \
                 commits, so the remote has every commit)",
                record
                    .remote
                    .as_deref()
                    .map(|r| format!(" of {r}"))
                    .unwrap_or_default(),
                match (&record.branch, &record.head) {
                    (Some(b), Some(h)) => format!(", on {b} at {}", short(h)),
                    (None, Some(h)) => format!(", detached at {}", short(h)),
                    _ => String::new(),
                }
            ),
            commands: Vec::new(),
        },
        _ => GitPlan::FilesOnly {
            layout: "external_repository",
            reason: format!(
                "the workspace's repository ({}) lives outside it and it was not a linked \
                 worktree; the files are restored and git is left alone",
                record.common_dir.as_deref().unwrap_or("unknown")
            ),
            commands: Vec::new(),
        },
    })
}

/// The registration an interrupted run of this restore began: its own
/// scratch registration holds the branch now, so the checks of [`plan`]
/// would read it as "checked out elsewhere". [`attach`] finds where that run
/// got to and finishes it.
pub fn resume_plan(git: Option<&GitRecord>) -> Option<GitPlan> {
    let record = git.filter(|g| g.layout == "linked_worktree")?;
    Some(GitPlan::Attach(Attach {
        common_dir: PathBuf::from(record.common_dir.as_deref()?),
        branch: record.branch.clone(),
        head: record.head.clone()?,
        new_branch: false,
        prepared_index: None,
        durable: true,
        cwd: None,
        lock: None,
    }))
}

fn plan_linked(record: &GitRecord, target: &Path) -> Result<GitPlan, String> {
    let files_only = |reason: String, commands: Vec<String>| GitPlan::FilesOnly {
        layout: "linked_worktree",
        reason,
        commands,
    };
    let (Some(common), Some(head)) = (&record.common_dir, &record.head) else {
        return Ok(files_only(
            "the workspace was a linked worktree with no commit recorded; the files are \
             restored without git"
                .to_string(),
            Vec::new(),
        ));
    };
    let common = PathBuf::from(common);
    if !common.is_dir() {
        return Ok(files_only(
            format!(
                "the repository {} is gone, so the files are restored without git; clone the \
                 repository again and register them with it by hand",
                common.display()
            ),
            Vec::new(),
        ));
    }
    let commit = format!("{head}^{{commit}}");
    // Only git's own "no" (an exit status) says the commit is gone; a git
    // that died or could not run said nothing, and the plan stops (review of
    // the hardening: a killed git child was taken for an absent commit).
    let present = match run(&common, &["cat-file", "-e", &commit]) {
        Ok(_) => true,
        Err(crate::git::GitError::Failed { .. }) => false,
        Err(err) => {
            return Err(format!(
                "git did not answer whether commit {} is in {} ({})",
                short(head),
                common.display(),
                err.reason()
            ))
        }
    };
    if !present {
        return Ok(files_only(
            format!(
                "commit {} the worktree was on is no longer in {}; the files are restored \
                 without git",
                short(head),
                common.display()
            ),
            Vec::new(),
        ));
    }
    let rows = match worktrees(&common) {
        Ok(rows) => rows,
        Err(why) => {
            return Err(format!(
                "the repository's worktrees could not be listed ({why})"
            ))
        }
    };
    if let Some(reg) = registered_at(&common, target) {
        return Ok(files_only(
            format!(
                "{} (left by the reclaim, or by an abandoned recycle?)",
                stale_registration(&common, &reg)
            ),
            Vec::new(),
        ));
    }
    let Some(branch) = &record.branch else {
        return Ok(GitPlan::Attach(Attach {
            common_dir: common,
            branch: None,
            head: head.clone(),
            new_branch: false,
            prepared_index: None,
            durable: true,
            cwd: None,
            lock: None,
        }));
    };
    let full = format!("refs/heads/{branch}");
    let now = match run(&common, &["rev-parse", "-q", "--verify", &full]) {
        Ok(out) => text(out),
        Err(err) if !matches!(err, crate::git::GitError::Failed { .. }) => {
            return Err(format!(
                "git did not answer whether branch {branch} is in {} ({})",
                common.display(),
                err.reason()
            ))
        }
        Err(_) => {
            return Ok(files_only(
                format!(
                    "branch {branch} no longer exists in {}; the files are restored without git",
                    common.display()
                ),
                Vec::new(),
            ))
        }
    };
    if &now != head {
        return Ok(files_only(
            format!(
                "branch {branch} moved on since the reclaim (it was at {}, it is at {}); \
                 attaching the files to it would show the newer commits as edits, so the files \
                 are restored without git",
                short(head),
                short(&now)
            ),
            Vec::new(),
        ));
    }
    if let Some((path, _)) = rows
        .iter()
        .find(|(_, b)| b.as_deref() == Some(full.as_str()))
    {
        return Ok(files_only(
            format!(
                "branch {branch} is checked out in another worktree ({path}); the files are \
                 restored without git"
            ),
            Vec::new(),
        ));
    }
    Ok(GitPlan::Attach(Attach {
        common_dir: common,
        branch: Some(branch.clone()),
        head: head.clone(),
        new_branch: false,
        prepared_index: None,
        durable: true,
        cwd: None,
        lock: None,
    }))
}

/// How version control came back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutcome {
    /// `none`, `attached`, `files_only` or `partial`.
    pub kind: &'static str,
    pub detail: String,
    pub commands: Vec<String>,
}

impl GitOutcome {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("kind", JsonValue::from(self.kind)),
            ("detail", JsonValue::from(self.detail.as_str())),
            (
                "commands",
                JsonValue::Array(
                    self.commands
                        .iter()
                        .map(|c| JsonValue::from(c.as_str()))
                        .collect(),
                ),
            ),
        ]))
    }

    pub(crate) fn from_plan(plan: &GitPlan) -> GitOutcome {
        match plan {
            GitPlan::NotGit => GitOutcome {
                kind: "none",
                detail: "no version control to put back".to_string(),
                commands: Vec::new(),
            },
            GitPlan::FilesOnly {
                reason, commands, ..
            } => GitOutcome {
                kind: "files_only",
                detail: reason.clone(),
                commands: commands.clone(),
            },
            GitPlan::Attach(_) => GitOutcome {
                kind: "files_only",
                detail: String::new(),
                commands: Vec::new(),
            },
        }
    }
}

/// Where the worktree registration is put before its `.git` moves into the
/// restored tree: `<scratch>/<target name>`, so the registration git makes
/// is named like the tree.
pub(crate) struct Scratch {
    /// The scratch container's name in the target's parent.
    pub name: String,
    /// The target's own name (and the registered directory's, inside it).
    pub tree: String,
}

impl Scratch {
    fn registered_rel(&self) -> String {
        format!("{}/{}", self.name, self.tree)
    }
}

fn step_failed(what: &str, why: String, commands: Vec<String>) -> GitOutcome {
    GitOutcome {
        kind: "partial",
        detail: format!("{what} failed ({why}); finish by hand"),
        commands,
    }
}

/// Register the placed tree at `target` with the repository again.
/// `parent` is the held handle of the target's parent. Never an error: the
/// files are in place whatever git does, so the outcome is data.
pub(crate) fn attach(
    attach: &Attach,
    parent: &PlatformRootedDir,
    target: &Path,
    scratch: &Scratch,
) -> GitOutcome {
    // Where an earlier run that stopped part way got to: the registration
    // made (its `.git` still in the scratch), or the `.git` already moved.
    let dotgit_here = parent
        .metadata(&format!("{}/.git", scratch.tree))
        .ok()
        .flatten()
        .is_some();
    let dotgit_scratch = parent
        .metadata(&format!("{}/.git", scratch.registered_rel()))
        .ok()
        .flatten()
        .is_some();
    // A `.git` in the tree that is not the registration this restore made
    // (the owner ran `git init` after a crash, say) is theirs: git is left
    // alone, and no advice about it is given (review F3).
    let admin = if dotgit_here {
        match registration_of(&target.join(".git"), &attach.common_dir) {
            Some(admin) => Some(admin),
            None => {
                return GitOutcome {
                    kind: "files_only",
                    detail: format!(
                        "{} holds a .git that is not the worktree registration this run made; \
                         git was left alone{}",
                        target.display(),
                        if dotgit_scratch {
                            format!(
                                ", and so is the registration this run made in {}",
                                target.with_file_name(&scratch.name).display()
                            )
                        } else {
                            String::new()
                        }
                    ),
                    commands: Vec::new(),
                };
            }
        }
    } else {
        None
    };
    if !dotgit_here && !dotgit_scratch {
        // Looked at again: the branch may have moved, or been checked out
        // elsewhere, since the plan.
        let record = GitRecord {
            layout: "linked_worktree".to_string(),
            branch: attach.branch.clone(),
            head: Some(attach.head.clone()),
            common_dir: Some(attach.common_dir.to_string_lossy().into_owned()),
            remote: None,
        };
        // A registration git still has at this path (a locked one whose
        // tree was deleted by hand, say) would take the tree over at the
        // `repair` below: its branch, its index. Refused whatever the branch
        // mode (review round 5, finding 1).
        if let Some(reg) = registered_at(&attach.common_dir, target) {
            return GitOutcome {
                kind: "files_only",
                detail: format!(
                    "{}; the tree is not registered with git",
                    stale_registration(&attach.common_dir, &reg)
                ),
                commands: Vec::new(),
            };
        }
        if !attach.new_branch {
            match plan_linked(&record, target) {
                Ok(GitPlan::FilesOnly {
                    reason, commands, ..
                }) => {
                    return GitOutcome {
                        kind: "files_only",
                        detail: reason,
                        commands,
                    };
                }
                // git said nothing: nothing is decided, and the run that
                // called stays where it is for the next one (never `ready`).
                Err(why) => {
                    return GitOutcome {
                        kind: "unanswered",
                        detail: why,
                        commands: Vec::new(),
                    };
                }
                Ok(_) => {}
            }
        }
        // The registration itself. The scratch is made here, empty; a
        // leftover from a crashed run is reused only while it is empty
        // (`rmdir` cannot remove content).
        if parent.metadata(&scratch.name).ok().flatten().is_some() {
            let _ = parent.remove_empty_dir(&scratch.registered_rel());
            if let Err(err) = parent.remove_empty_dir(&scratch.name) {
                return step_failed(
                    "making room for the worktree registration",
                    format!(
                        "{} is in the way: {}",
                        target.with_file_name(&scratch.name).display(),
                        err.message
                    ),
                    Vec::new(),
                );
            }
        }
        if let Err(err) = parent.create_child_root_exclusive(&scratch.name) {
            return step_failed(
                "making the scratch directory for the worktree registration",
                err.message,
                Vec::new(),
            );
        }
        let registered = target.with_file_name(&scratch.name).join(&scratch.tree);
        let registered = registered.to_string_lossy().into_owned();
        let mut args = vec!["worktree", "add", "--no-checkout"];
        // Locked with the run's reason as git makes it (git 2.35+), or right
        // after on an older git: a crash in between leaves a registration
        // nothing proves is this run's, which a resume never takes.
        let modern = crate::git::version(&attach.common_dir).is_some_and(|v| v >= (2, 35));
        if let (Some(reason), true) = (&attach.lock, modern) {
            args.extend(["--lock", "--reason", reason.as_str()]);
        }
        let what = match &attach.branch {
            Some(branch) if attach.new_branch => {
                args.push("-b");
                args.push(branch.as_str());
                attach.head.as_str()
            }
            Some(branch) => branch.as_str(),
            None => {
                args.push("--detach");
                attach.head.as_str()
            }
        };
        args.push(&registered);
        args.push(what);
        let cwd = attach.cwd.as_deref().unwrap_or(&attach.common_dir);
        if let Err(err) = run_writing(cwd, &args) {
            // A git that got part way (a registration carrying this run's
            // lock is there now, in this run's own scratch, holding only its
            // `.git`) is taken back, and the step is tried again by the next
            // run; so is one that died or could not run without saying
            // anything. Only git's own refusal is an answer (review of the
            // hardening: a killed `worktree add` was taken for a refusal).
            let half_made = attach.lock.as_deref().is_some_and(|reason| {
                registration_of(
                    &target
                        .with_file_name(&scratch.name)
                        .join(&scratch.tree)
                        .join(".git"),
                    &attach.common_dir,
                )
                .is_some_and(|a| locked_with(&a, reason))
            });
            if half_made {
                let _ = run_writing(
                    &attach.common_dir,
                    &["worktree", "remove", "--force", "--force", &registered],
                );
            }
            let _ = parent.remove_empty_dir(&scratch.registered_rel());
            let _ = parent.remove_empty_dir(&scratch.name);
            if half_made || !matches!(err, crate::git::GitError::Failed { .. }) {
                return GitOutcome {
                    kind: "unanswered",
                    detail: format!(
                        "registering the worktree with {} did not finish ({})",
                        attach.common_dir.display(),
                        err.reason()
                    ),
                    commands: Vec::new(),
                };
            }
            return GitOutcome {
                kind: "files_only",
                detail: format!(
                    "registering the worktree with {} failed ({}); the files are restored \
                     without git",
                    attach.common_dir.display(),
                    err.reason()
                ),
                commands: Vec::new(),
            };
        }
        if let (Some(reason), false) = (&attach.lock, modern) {
            // Without its lock nothing would prove the registration is this
            // run's after a stop: none is taken further (review round 7,
            // finding 5).
            if let Err(err) = run_writing(
                &attach.common_dir,
                &["worktree", "lock", "--reason", reason, &registered],
            ) {
                return GitOutcome {
                    kind: "partial",
                    detail: format!(
                        "locking the worktree registration made in {} failed ({}); it is not \
                         provably this run's and was taken no further",
                        target.with_file_name(&scratch.name).display(),
                        err.reason()
                    ),
                    commands: Vec::new(),
                };
            }
        }
        crash_point("ws-restore:git-registered-unmoved");
    }
    // The registration this run made: the one the `.git` this process just
    // made names. A resume (the `.git` in the scratch or already moved into
    // the tree) takes one only when it carries the run's lock, so a
    // registration anybody else made at that path is never taken for it
    // (review round 6, finding 1); without that proof it stops here, before
    // `repair` or anything else touches git.
    let scratch_dotgit = target
        .with_file_name(&scratch.name)
        .join(&scratch.tree)
        .join(".git");
    let found = if dotgit_here {
        admin.clone()
    } else {
        registration_of(&scratch_dotgit, &attach.common_dir)
    };
    let fresh = !dotgit_here && !dotgit_scratch;
    let proven = fresh
        || found.as_ref().is_some_and(|a| {
            attach
                .lock
                .as_deref()
                .is_some_and(|reason| locked_with(a, reason))
        });
    if !proven {
        return GitOutcome {
            kind: "partial",
            detail: format!(
                "the worktree registration {} {} is not provably the one this run made (it does \
                 not carry the run's lock); git was left alone",
                found
                    .as_ref()
                    .map_or("there".to_string(), |a| a.display().to_string()),
                if dotgit_here {
                    format!("that {}'s .git names", target.display())
                } else {
                    format!("in {}", target.with_file_name(&scratch.name).display())
                }
            ),
            commands: Vec::new(),
        };
    }
    let made = found;
    if !dotgit_here {
        // The index is filled while the registration is still in the
        // scratch, before its `.git` moves into the tree: git never works in
        // the tree without a complete index, so an index found there later
        // is this run's, or the owner's staged work on top of it, never a
        // partial one the owner's `git add` made (H157).
        let scratch_tree = target.with_file_name(&scratch.name).join(&scratch.tree);
        if let Err(why) = fill_index(attach, made.as_deref(), &scratch_tree) {
            return step_failed("filling the worktree's index", why, Vec::new());
        }
        crash_point(if attach.cwd.is_some() {
            "ws-new:git-indexed-unmoved"
        } else {
            "ws-restore:git-indexed-unmoved"
        });
        if let Err(err) = parent.rename_noreplace(
            &format!("{}/.git", scratch.registered_rel()),
            &format!("{}/.git", scratch.tree),
        ) {
            return step_failed(
                "moving the worktree's .git into the restored tree",
                err.message,
                Vec::new(),
            );
        }
    }
    crash_point(if attach.cwd.is_some() {
        "ws-new:git-moved-unrepaired"
    } else {
        "ws-restore:git-moved-unrepaired"
    });
    // The scratch goes only once `repair` pointed the registration at the
    // tree: until then its `gitdir` names the scratch, which is how a resume
    // recognises it (review round 7, finding 1).
    let target_text = target.to_string_lossy().into_owned();
    if let Err(err) = run_writing(&attach.common_dir, &["worktree", "repair", &target_text]) {
        return step_failed(
            "pointing the worktree registration at the restored tree",
            err.reason(),
            Vec::new(),
        );
    }
    let _ = parent.remove_empty_dir(&scratch.registered_rel());
    let _ = parent.remove_empty_dir(&scratch.name);
    // `repair` goes by paths: with another registration naming this path
    // it can point the tree at THAT one. The tree must be this run's
    // registration, on the planned ref at the planned commit, before its
    // index is touched (review round 5, finding 1).
    let admin = registration_of(&target.join(".git"), &attach.common_dir);
    let symbolic = run(target, &["symbolic-ref", "-q", "HEAD"]).ok().map(text);
    let head = run(target, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .ok()
        .map(text);
    let want_ref = attach.branch.as_ref().map(|b| format!("refs/heads/{b}"));
    let same_registration = made.is_some()
        && admin.as_ref().and_then(|a| std::fs::canonicalize(a).ok())
            == made.as_ref().and_then(|a| std::fs::canonicalize(a).ok());
    // Said by the check that failed: the registration, the ref, the commit.
    let failed = if !same_registration {
        Some(format!(
            "{}'s .git names {}, not the registration this run made ({}): another registration \
             at this path took the tree over",
            target.display(),
            admin
                .as_ref()
                .map_or("no registration".to_string(), |a| a.display().to_string()),
            made.as_ref()
                .map_or("none".to_string(), |m| m.display().to_string())
        ))
    } else if symbolic != want_ref {
        Some(format!(
            "{} is the registration this run made, but on {}, not {}",
            target.display(),
            symbolic.as_deref().unwrap_or("a detached HEAD"),
            want_ref.as_deref().unwrap_or("a detached HEAD")
        ))
    } else if head.as_deref() != Some(attach.head.as_str()) {
        Some(format!(
            "{} is the registration this run made, but its HEAD is at {}, not {}",
            target.display(),
            head.as_deref().map_or("no commit", short),
            short(&attach.head)
        ))
    } else {
        None
    };
    if let Some(failed) = failed {
        return GitOutcome {
            kind: "partial",
            detail: format!(
                "after `git worktree repair`, {failed}; its index was not touched. Look at `git \
                 -C {} worktree list` before going on",
                q(&attach.common_dir.to_string_lossy())
            ),
            commands: Vec::new(),
        };
    }
    // The index was filled before the move. One missing now was removed by
    // hand (no `git add` could have made a partial one: an index existed the
    // whole time git could work here): it is filled again from HEAD.
    if let Some(admin) = admin.as_ref().filter(|a| !a.join("index").exists()) {
        if let Err(why) = index_from_head(target, admin, attach.durable, false) {
            return step_failed("filling the worktree's index", why, Vec::new());
        }
    }
    // No `update-index --refresh`: it hashes the working files through the
    // repository's clean filters, programs of the repository's choosing
    // (review F4). `git status` refreshes the stat information itself.
    let excluded = crate::registry::exclude_marker_from_git(target) != Some(false);
    GitOutcome {
        kind: "attached",
        detail: format!(
            "registered with {} again {}{}",
            attach.common_dir.display(),
            match &attach.branch {
                Some(branch) => format!("on branch {branch} at {}", short(&attach.head)),
                None => format!("detached at {}", short(&attach.head)),
            },
            if excluded {
                ""
            } else {
                "; the marker could not be added to info/exclude"
            }
        ),
        commands: Vec::new(),
    }
}

/// Fill the index of the registration `admin`, whose tree is still the
/// empty `scratch_tree`, unless it has one already (an earlier run filled it
/// and stopped before the move): the prepared index when there is one, else
/// `git read-tree HEAD` (which reads no working file).
fn fill_index(attach: &Attach, admin: Option<&Path>, scratch_tree: &Path) -> Result<(), String> {
    let Some(admin) = admin else {
        return Err("the registration this run made is not found".to_string());
    };
    if std::fs::symlink_metadata(admin.join("index")).is_ok() {
        return Ok(());
    }
    if let Some(bytes) = &attach.prepared_index {
        match install_index(admin, bytes, attach.durable) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
            // Fall back to git's own fill.
            Err(_) => {}
        }
    }
    index_from_head(scratch_tree, admin, attach.durable, false)
}

/// ckpt's own name for an index it is building in `admin` (git's lock on it
/// is `index.ckpt-new.lock`, ckpt's too).
fn index_temp(admin: &Path) -> std::path::PathBuf {
    admin.join("index.ckpt-new")
}

/// Remove what a crashed run of ckpt left of its own index build.
fn clear_index_temp(admin: &Path) -> std::io::Result<()> {
    let temp = index_temp(admin);
    for path in [temp.clone(), temp.with_file_name("index.ckpt-new.lock")] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Make the built `index.ckpt-new` the registration's `index`: hard-linked
/// (never replacing one that is there), or, for a tree no one else can see
/// yet (`replace`), renamed over it.
fn publish_index(admin: &Path, durable: bool, replace: bool) -> std::io::Result<()> {
    let temp = index_temp(admin);
    let index = admin.join("index");
    if replace {
        std::fs::rename(&temp, &index)?;
    } else {
        let linked = std::fs::hard_link(&temp, &index);
        let _ = std::fs::remove_file(&temp);
        linked?;
    }
    if durable {
        if let Ok(dir) = std::fs::File::open(admin) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// The index of the registration `admin` (whose tree is `tree`) from HEAD,
/// built under ckpt's own name (`GIT_INDEX_FILE`), so git's `index.lock` is
/// never taken (H158, review of the hardening, findings 2 and 4), then
/// published. A git that died after writing it whole (its exit says failure,
/// the index it left says HEAD) counts as done. With `replace` false an
/// index that is there already is kept.
pub(crate) fn index_from_head(
    tree: &Path,
    admin: &Path,
    durable: bool,
    replace: bool,
) -> Result<(), String> {
    clear_index_temp(admin).map_err(|err| err.to_string())?;
    let temp = index_temp(admin);
    if let Err(err) = crate::git::run_writing_on_index(tree, &temp, &["read-tree", "HEAD"]) {
        let whole = temp.is_file()
            && crate::git::run_on_index(
                tree,
                &temp,
                None,
                &["diff", "--cached", "--quiet", "HEAD"],
            )
            .is_ok();
        if !whole {
            let _ = clear_index_temp(admin);
            return Err(err.reason());
        }
    }
    if durable {
        if let Ok(file) = std::fs::File::open(&temp) {
            let _ = file.sync_all();
        }
    }
    match publish_index(admin, durable, replace) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && !replace => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

/// Install `bytes` as `<admin>/index`: written to ckpt's own `index.ckpt-new`
/// (a leftover of a crashed run is ckpt's and is written again), synced when
/// durable, then hard-linked to `index`, which never replaces one that is
/// there (H158: git's `index.lock` is never taken, so a crash cannot leave
/// one in git's way).
fn install_index(admin: &Path, bytes: &[u8], durable: bool) -> std::io::Result<()> {
    use std::io::Write as _;
    clear_index_temp(admin)?;
    let temp = index_temp(admin);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| if durable { file.sync_all() } else { Ok(()) });
    drop(file);
    if let Err(err) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    crash_point("ws-new:index-written-unlinked");
    publish_index(admin, durable, false)
}

/// A plan that refuses a missing scratch name: the caller always has one.
pub(crate) fn no_parent(target: &Path) -> CheckpointError {
    refusal(
        "ws/restore-no-parent",
        format!("{} has no parent directory", target.display()),
        JsonObject::new(),
    )
}

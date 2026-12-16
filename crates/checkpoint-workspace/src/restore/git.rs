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
//!   when the commit is still there). It is registered the way `ws new`
//!   registers ([`crate::register`]; no `git worktree add` or `repair`): a
//!   private registration whose index `git read-tree` of the commit fills
//!   without touching a file, published with one no-replace rename, then the
//!   tree placed behind the `placing` sentinel: `git status` then shows
//!   exactly the edits and untracked files the tree had when it was
//!   reclaimed. No ref is created, moved or deleted. A commit git cannot
//!   vouch for is never taken for gone: the plan refuses, and `--files-only`
//!   is the owner's way to bring the files back without git.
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
//! Every git call goes through [`crate::git::run`] or
//! [`crate::register::gitio`]: the environment that redirects git is
//! removed, fsmonitor and (for the calls that write) hooks are off, and a
//! git that hangs is killed.

use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::registry::{GitRecord, VcsCleanup};

mod ready;
mod registrations;
pub(crate) use ready::*;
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

/// Quote for the shell the advice is for.
pub(crate) fn q(text: &str) -> String {
    checkpoint_format::shell_quote(text)
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

/// Decide what to do about git. Asks git (read-only); writes nothing.
/// `Err`: git did not answer a question the plan asks (it died, could not
/// run, timed out): nothing is decided, and the restore stops.
pub fn plan(
    git: Option<&GitRecord>,
    cleanup: Option<&VcsCleanup>,
    target: &Path,
    files_only: bool,
) -> Result<GitPlan, CheckpointError> {
    // The owner's explicit choice (`--files-only`): git is asked nothing.
    if files_only && git.is_some_and(|g| g.layout == "linked_worktree") {
        return Ok(GitPlan::FilesOnly {
            layout: "linked_worktree",
            reason: "the files are restored without git, as asked (--files-only); ckpt asked git \
                     nothing"
                .to_string(),
            commands: Vec::new(),
        });
    }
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

fn plan_linked(record: &GitRecord, target: &Path) -> Result<GitPlan, CheckpointError> {
    let unanswered = |why: String| {
        refusal(
            "ws/restore-git-unanswered",
            format!("{why}; nothing was changed"),
            JsonObject::new(),
        )
    };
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
    // Gone only when the file system says so: a look that fails is not an
    // answer (the audit's "I/O errors read as absence").
    let gone = match std::fs::metadata(&common) {
        Ok(meta) => !meta.is_dir(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            return Err(unanswered(format!(
                "the repository {} cannot be looked at ({e})",
                common.display()
            )))
        }
    };
    if gone {
        return Ok(files_only(
            format!(
                "the repository {} is gone, so the files are restored without git; clone the \
                 repository again and register them with it by hand",
                common.display()
            ),
            Vec::new(),
        ));
    }
    // Is the commit there? git maps an object it cannot read to the same
    // "missing" as an absent one (R3.3), so only Yes is an answer: anything
    // else stops, and the owner chooses `--files-only` explicitly.
    if let crate::register::gitio::Answer::Unknown(why) =
        crate::register::gitio::commit_present(&common, head)
    {
        let without = if cfg!(windows) {
            "the same command with `--files-only`"
        } else {
            "`ckpt ws restore --files-only`"
        };
        return Err(unanswered(format!(
            "{why}. If the commit is really gone, {without} restores the files without git"
        )));
    }
    // What a registration ckpt makes by hand cannot serve (R2.5).
    crate::create::refuse_unregistrable(&common, &common, "ws/restore")?;
    if let Some(reg) = registered_at(&common, target).map_err(unanswered)? {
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
    let now = match crate::register::gitio::branch_tip(&common, branch) {
        crate::register::gitio::Answer::Yes(tip) => tip,
        crate::register::gitio::Answer::Unknown(why) => {
            return Err(unanswered(format!(
                "git did not answer where branch {branch} is in {} ({why})",
                common.display()
            )))
        }
        crate::register::gitio::Answer::No => {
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
    match crate::register::admin::branch_in_use(&common, branch, None) {
        crate::register::gitio::Answer::Yes(Some(other)) => {
            return Ok(files_only(
                format!(
                    "branch {branch} is checked out in another worktree ({}); the files are \
                     restored without git",
                    other.display()
                ),
                Vec::new(),
            ))
        }
        crate::register::gitio::Answer::Unknown(why) => {
            return Err(unanswered(format!(
                "ckpt could not tell whether branch {branch} is checked out elsewhere ({why})"
            )))
        }
        _ => {}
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

/// A plan that refuses a missing scratch name: the caller always has one.
pub(crate) fn no_parent(target: &Path) -> CheckpointError {
    refusal(
        "ws/restore-no-parent",
        format!("{} has no parent directory", target.display()),
        JsonObject::new(),
    )
}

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
//!   the repository is gone) the files are restored alone and the exact
//!   commands that re-attach them are printed, never run.
//! - **Standalone clone.** Its `.git` was deleted with the tree and was never
//!   in the rescue; nothing here fabricates one. Reclaim refused to run with
//!   unpushed commits, so everything committed is on a remote: the commands
//!   that re-attach the files to a fresh clone are printed (cloning needs the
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

/// The commands that put a linked worktree's git back around restored files
/// by hand, detached at `head` (no ref is moved), then onto `branch`.
fn linked_commands(common: &Path, target: &Path, head: &str, branch: Option<&str>) -> Vec<String> {
    let parent = target.parent().unwrap_or(Path::new("/"));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let scratch = parent.join(format!(".ckpt-reattach-{name}"));
    let c = q(&common.to_string_lossy());
    let t = q(&target.to_string_lossy());
    let s = q(&scratch.to_string_lossy());
    let mut commands = vec![
        "# register the restored files with the repository again (no file in them is changed):"
            .to_string(),
        format!("git -C {c} worktree add --detach --no-checkout {s} {head}"),
        format!("mv {s}/.git {t}/.git"),
        format!("rmdir {s}"),
        format!("git -C {c} worktree repair {t}"),
        format!("git -C {t} read-tree HEAD"),
        format!("git -C {t} status"),
    ];
    if let Some(branch) = branch {
        commands.push(format!(
            "# then, to work on {branch} again (git refuses if that would overwrite an edit):"
        ));
        commands.push(format!("git -C {t} switch {}", q(branch)));
    }
    commands
}

/// The commands that re-attach a standalone clone's restored files to a
/// fresh repository fetched from its remote.
fn clone_commands(target: &Path, record: &GitRecord) -> Vec<String> {
    let t = q(&target.to_string_lossy());
    let url = record
        .remote
        .as_deref()
        .map(q)
        .unwrap_or_else(|| "'<the repository URL>'".to_string());
    let mut commands = vec![
        "# make the restored files a clone again (reclaim refused to run with unpushed commits, \
         so the remote has every commit; no file is changed):"
            .to_string(),
    ];
    match &record.branch {
        Some(branch) => commands.push(format!("git -C {t} init -q -b {}", q(branch))),
        None => commands.push(format!("git -C {t} init -q")),
    }
    commands.push(format!("git -C {t} remote add origin {url}"));
    commands.push(format!("git -C {t} fetch origin"));
    if let Some(head) = &record.head {
        commands.push(format!("git -C {t} reset -q --mixed {head}"));
    }
    if let Some(branch) = &record.branch {
        commands.push(format!(
            "git -C {t} branch -q --set-upstream-to={}",
            q(&format!("origin/{branch}"))
        ));
    }
    commands.push(format!(
        "echo {} >> {t}/.git/info/exclude",
        crate::registry::MARKER_FILE
    ));
    commands.push(format!("git -C {t} status"));
    commands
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
pub fn plan(git: Option<&GitRecord>, cleanup: Option<&VcsCleanup>, target: &Path) -> GitPlan {
    let Some(record) = git else {
        // A record from before the facts were recorded: a linked worktree
        // still says so through its cleanup.
        if let Some(cleanup) = cleanup {
            return GitPlan::FilesOnly {
                layout: "linked_worktree",
                reason: format!(
                    "the workspace was a linked worktree of {}, but its reclaim was recorded \
                     before the branch and commit were, so the files are restored without git",
                    cleanup.common_dir
                ),
                commands: linked_commands(Path::new(&cleanup.common_dir), target, "<commit>", None),
            };
        }
        return GitPlan::NotGit;
    };
    match record.layout.as_str() {
        "linked_worktree" => plan_linked(record, target),
        "standalone_clone" => GitPlan::FilesOnly {
            layout: "standalone_clone",
            reason: "the workspace was a standalone clone: its .git was deleted with the tree \
                     and is not in the rescue (a rescue never holds a repository), so the files \
                     are restored without git"
                .to_string(),
            commands: clone_commands(target, record),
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
    }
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
    }))
}

fn plan_linked(record: &GitRecord, target: &Path) -> GitPlan {
    let files_only = |reason: String, commands: Vec<String>| GitPlan::FilesOnly {
        layout: "linked_worktree",
        reason,
        commands,
    };
    let (Some(common), Some(head)) = (&record.common_dir, &record.head) else {
        return files_only(
            "the workspace was a linked worktree with no commit recorded; the files are \
             restored without git"
                .to_string(),
            Vec::new(),
        );
    };
    let common = PathBuf::from(common);
    let commands = || linked_commands(&common, target, head, record.branch.as_deref());
    if !common.is_dir() {
        return files_only(
            format!(
                "the repository {} is gone, so the files are restored without git; clone the \
                 repository again and register them with it by hand",
                common.display()
            ),
            Vec::new(),
        );
    }
    let commit = format!("{head}^{{commit}}");
    if run(&common, &["cat-file", "-e", &commit]).is_err() {
        return files_only(
            format!(
                "commit {} the worktree was on is no longer in {}; the files are restored \
                 without git",
                short(head),
                common.display()
            ),
            Vec::new(),
        );
    }
    let rows = match worktrees(&common) {
        Ok(rows) => rows,
        Err(why) => {
            return files_only(
                format!("the repository's worktrees could not be listed ({why})"),
                commands(),
            )
        }
    };
    if let Some(reg) = registered_at(&common, target) {
        return files_only(
            format!(
                "{} (left by the reclaim, or by an abandoned recycle?)",
                stale_registration(&common, &reg)
            ),
            commands(),
        );
    }
    let Some(branch) = &record.branch else {
        return GitPlan::Attach(Attach {
            common_dir: common,
            branch: None,
            head: head.clone(),
            new_branch: false,
            prepared_index: None,
            durable: true,
            cwd: None,
        });
    };
    let full = format!("refs/heads/{branch}");
    let now = match run(&common, &["rev-parse", "-q", "--verify", &full]) {
        Ok(out) => text(out),
        Err(_) => {
            return files_only(
                format!(
                    "branch {branch} no longer exists in {}; the files are restored without git",
                    common.display()
                ),
                commands(),
            )
        }
    };
    if &now != head {
        return files_only(
            format!(
                "branch {branch} moved on since the reclaim (it was at {}, it is at {}); \
                 attaching the files to it would show the newer commits as edits, so the files \
                 are restored without git",
                short(head),
                short(&now)
            ),
            commands(),
        );
    }
    if let Some((path, _)) = rows
        .iter()
        .find(|(_, b)| b.as_deref() == Some(full.as_str()))
    {
        return files_only(
            format!(
                "branch {branch} is checked out in another worktree ({path}); the files are \
                 restored without git"
            ),
            commands(),
        );
    }
    GitPlan::Attach(Attach {
        common_dir: common,
        branch: Some(branch.clone()),
        head: head.clone(),
        new_branch: false,
        prepared_index: None,
        durable: true,
        cwd: None,
    })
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
    let manual = || {
        linked_commands(
            &attach.common_dir,
            target,
            &attach.head,
            attach.branch.as_deref(),
        )
    };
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
                        "{} holds a .git that is not the worktree registration this restore \
                         made; git was left alone",
                        target.display()
                    ),
                    commands: if dotgit_scratch {
                        let s = q(&target.with_file_name(&scratch.name).to_string_lossy());
                        vec![
                            "# drop the registration an interrupted run made (it holds the branch):"
                                .to_string(),
                            format!("rm -rf -- {s}"),
                            format!(
                                "git -C {} worktree prune",
                                q(&attach.common_dir.to_string_lossy())
                            ),
                        ]
                    } else {
                        Vec::new()
                    },
                }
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
            if let GitPlan::FilesOnly {
                reason, commands, ..
            } = plan_linked(&record, target)
            {
                return GitOutcome {
                    kind: "files_only",
                    detail: reason,
                    commands,
                };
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
                    manual(),
                );
            }
        }
        if let Err(err) = parent.create_child_root_exclusive(&scratch.name) {
            return step_failed(
                "making the scratch directory for the worktree registration",
                err.message,
                manual(),
            );
        }
        let registered = target.with_file_name(&scratch.name).join(&scratch.tree);
        let registered = registered.to_string_lossy().into_owned();
        let mut args = vec!["worktree", "add", "--no-checkout"];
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
            let _ = parent.remove_empty_dir(&scratch.registered_rel());
            let _ = parent.remove_empty_dir(&scratch.name);
            return GitOutcome {
                kind: "files_only",
                detail: format!(
                    "registering the worktree with {} failed ({}); the files are restored \
                     without git",
                    attach.common_dir.display(),
                    err.reason()
                ),
                commands: manual(),
            };
        }
        crash_point("ws-restore:git-registered-unmoved");
    }
    let t = q(&target.to_string_lossy());
    let c = q(&attach.common_dir.to_string_lossy());
    let rest = |from_move: bool| {
        let mut commands = Vec::new();
        if from_move {
            let s = q(&target.with_file_name(&scratch.name).to_string_lossy());
            commands.push(format!("mv {s}/{}/.git {t}/.git", scratch.tree));
            commands.push(format!("rmdir {s}/{} {s}", scratch.tree));
        }
        commands.push(format!("git -C {c} worktree repair {t}"));
        commands.push(format!("git -C {t} read-tree HEAD"));
        commands
    };
    // The registration this run made: the one its `.git` names before it
    // moves (or, on a resume that finds it moved, the one the tree's `.git`
    // names now, which the check above accepted).
    let made = if dotgit_here {
        admin.clone()
    } else {
        registration_of(
            &target
                .with_file_name(&scratch.name)
                .join(&scratch.tree)
                .join(".git"),
            &attach.common_dir,
        )
    };
    if !dotgit_here {
        if let Err(err) = parent.rename_noreplace(
            &format!("{}/.git", scratch.registered_rel()),
            &format!("{}/.git", scratch.tree),
        ) {
            return step_failed(
                "moving the worktree's .git into the restored tree",
                err.message,
                rest(true),
            );
        }
    }
    let _ = parent.remove_empty_dir(&scratch.registered_rel());
    let _ = parent.remove_empty_dir(&scratch.name);
    let target_text = target.to_string_lossy().into_owned();
    if let Err(err) = run_writing(&attach.common_dir, &["worktree", "repair", &target_text]) {
        return step_failed(
            "pointing the worktree registration at the restored tree",
            err.reason(),
            rest(false),
        );
    }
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
    if made.is_none()
        || admin.as_ref().and_then(|a| std::fs::canonicalize(a).ok())
            != made.as_ref().and_then(|a| std::fs::canonicalize(a).ok())
        || symbolic != want_ref
        || head.as_deref() != Some(attach.head.as_str())
    {
        return GitOutcome {
            kind: "partial",
            detail: format!(
                "after `git worktree repair`, {} is not the registration this run made{} (it \
                 names {}, on {} at {}; this run wants {} at {}); its index was not touched. \
                 Look at `git -C {} worktree list` before going on",
                target.display(),
                made.as_ref()
                    .map(|m| format!(" ({})", m.display()))
                    .unwrap_or_default(),
                admin
                    .as_ref()
                    .map_or("no registration".to_string(), |a| a.display().to_string()),
                symbolic.as_deref().unwrap_or("a detached HEAD"),
                head.as_deref().map_or("?", short),
                want_ref.as_deref().unwrap_or("a detached HEAD"),
                short(&attach.head),
                q(&attach.common_dir.to_string_lossy())
            ),
            commands: Vec::new(),
        };
    }
    // `--no-checkout` makes no index; one that exists was made by an earlier
    // run's `read-tree`, or by the owner since (staged work): never replaced.
    let indexed = admin.as_ref().is_some_and(|a| a.join("index").exists());
    let installed = !indexed
        && match (&attach.prepared_index, &admin) {
            (Some(bytes), Some(admin)) => install_index(admin, bytes, attach.durable).is_ok(),
            _ => false,
        };
    if !indexed && !installed {
        if let Err(err) = run_writing(target, &["read-tree", "HEAD"]) {
            return step_failed(
                "filling the worktree's index",
                err.reason(),
                vec![format!("git -C {t} read-tree HEAD")],
            );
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

/// Install `bytes` as `<admin>/index` the way git does: create
/// `index.lock` exclusively (another git holding it wins), write, optionally
/// sync, rename over `index`. Never replaces an index that appeared since
/// the caller looked: the rename happens only when there is still none.
fn install_index(admin: &Path, bytes: &[u8], durable: bool) -> std::io::Result<()> {
    use std::io::Write as _;
    let lock = admin.join("index.lock");
    let index = admin.join("index");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| if durable { file.sync_all() } else { Ok(()) });
    drop(file);
    if let Err(err) = written {
        let _ = std::fs::remove_file(&lock);
        return Err(err);
    }
    if std::fs::symlink_metadata(&index).is_ok() {
        let _ = std::fs::remove_file(&lock);
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    std::fs::rename(&lock, &index)?;
    if durable {
        if let Ok(dir) = std::fs::File::open(admin) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// The worktree registration `dotgit` (a `.git` FILE) points at, when it is
/// one of `common`'s: `gitdir: <common>/worktrees/<name>`, a directory.
///
/// The registration must also point BACK at this `.git` (its `gitdir` file
/// names it), so a `.git` file copied from another worktree is never taken
/// for this one's: acting on it would move that worktree's HEAD and index.
/// The one other back-pointer accepted is a `.git` in a ckpt scratch
/// directory beside the tree (`.ckpt-*/<tree name>/.git`): where `ws new`
/// and `ws restore` register a worktree before its `.git` moves in, so a run
/// that stopped between the move and `git worktree repair` is recognised.
pub(crate) fn registration_of(dotgit: &Path, common: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(dotgit).ok()?;
    if !meta.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(dotgit).ok()?;
    // A relative `gitdir:` (`worktree.useRelativePaths`) is relative to the
    // `.git` file's directory, and the back-pointer to the admin directory:
    // never to this process's working directory (review round 2, 7b).
    let admin = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    let admin = if admin.is_relative() {
        dotgit.parent()?.join(admin)
    } else {
        admin
    };
    let worktrees = std::fs::canonicalize(common.join("worktrees")).ok()?;
    let real = std::fs::canonicalize(&admin).ok()?;
    if real.parent() != Some(worktrees.as_path()) || !real.is_dir() {
        return None;
    }
    let back = std::fs::read_to_string(real.join("gitdir")).ok()?;
    let back = PathBuf::from(back.trim());
    let back = if back.is_relative() {
        real.join(back)
    } else {
        back
    };
    let here = place_of(dotgit)?;
    let there = place_of(&back)?;
    if there == here {
        return Some(real);
    }
    // `<tree parent>/.ckpt-*/<tree name>/.git`.
    let tree = here.parent()?;
    let scratch_tree = there.parent()?;
    let scratch = scratch_tree.parent()?;
    let from_scratch = scratch.parent() == tree.parent()
        && scratch_tree.file_name() == tree.file_name()
        && scratch
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(".ckpt-"));
    from_scratch.then_some(real)
}

/// Where `p` lies, for comparing paths: resolved lexically, its parent
/// resolved through the filesystem (the leaf itself may be gone).
pub(crate) fn place_of(p: &Path) -> Option<PathBuf> {
    let p = checkpoint_fs::lexical_resolve(p);
    let parent = std::fs::canonicalize(p.parent()?).ok()?;
    Some(parent.join(p.file_name()?))
}

/// One worktree registration of a repository, read from its admin
/// directory `<common>/worktrees/<entry>/`.
#[derive(Debug, Clone)]
pub(crate) struct Registration {
    /// The admin directory.
    pub admin: PathBuf,
    /// The tree its `gitdir` names (that file's directory).
    pub tree: PathBuf,
    /// `git worktree lock` was run on it: git keeps it whatever is there.
    pub locked: bool,
}

/// Every worktree registration of `common`, read from the files (no git
/// process). A relative `gitdir` (`worktree.useRelativePaths`) is relative
/// to the admin directory, as in [`registration_of`]. Best effort: what
/// cannot be read is left out.
pub(crate) fn registrations(common: &Path) -> Vec<Registration> {
    let Ok(entries) = std::fs::read_dir(common.join("worktrees")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let admin = entry.path();
            let text = std::fs::read_to_string(admin.join("gitdir")).ok()?;
            let back = PathBuf::from(text.trim_end_matches(['\n', '\r']));
            let back = if back.is_relative() {
                admin.join(back)
            } else {
                back
            };
            let tree = checkpoint_fs::lexical_resolve(&back)
                .parent()?
                .to_path_buf();
            Some(Registration {
                locked: std::fs::symlink_metadata(admin.join("locked")).is_ok(),
                admin,
                tree,
            })
        })
        .collect()
}

/// The registration of `common` whose tree is at `path` (compared as
/// written and as resolved through the filesystem).
pub(crate) fn registered_at(common: &Path, path: &Path) -> Option<Registration> {
    let want = place_of(path);
    let lexical = checkpoint_fs::lexical_resolve(path);
    registrations(common)
        .into_iter()
        .find(|r| r.tree == lexical || (want.is_some() && place_of(&r.tree) == want))
}

/// What to say of a registration that stands where a tree is to go: what
/// it is, and how to drop it without losing anything.
pub(crate) fn stale_registration(common: &Path, reg: &Registration) -> String {
    let c = q(&common.to_string_lossy());
    let p = q(&reg.tree.to_string_lossy());
    let present = std::fs::symlink_metadata(&reg.tree).is_ok();
    format!(
        "{} has a worktree registered at {} ({}{}); a tree attached there would be taken for \
         that worktree (its branch, its index). {}",
        common.display(),
        reg.tree.display(),
        reg.admin.display(),
        if reg.locked { ", LOCKED" } else { "" },
        if present {
            "Something is at that path: it may be that worktree; look at it first".to_string()
        } else if reg.locked {
            format!(
                "Its tree is gone; once you are sure nothing you want was there, `git -C {c} \
                 worktree unlock {p} && git -C {c} worktree prune` drops it (git keeps a \
                 locked registration whatever is there)"
            )
        } else {
            format!(
                "Its tree is gone; once you are sure nothing you want was there, `git -C {c} \
                 worktree prune` drops it"
            )
        }
    )
}

/// A plan that refuses a missing scratch name: the caller always has one.
pub(crate) fn no_parent(target: &Path) -> CheckpointError {
    refusal(
        "ws/restore-no-parent",
        format!("{} has no parent directory", target.display()),
        JsonObject::new(),
    )
}

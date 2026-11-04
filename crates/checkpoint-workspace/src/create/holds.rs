//! What git still holds of a tree an interrupted run placed, and how the
//! refusals and release notes say so.

use super::*;

/// The name of the sentinel written (durably) into the staging container
/// just before the placement rename: while it is there, the container's
/// `tree` is a tree being placed, never staging to delete (H148).
pub(super) const PLACING: &str = "placing";

/// What git holds of this run's target.
pub(super) struct GitHolds {
    /// The target's `.git` is a registration of this repository (a
    /// worktree's `gitdir:` file into its `worktrees/`).
    pub(super) registered: bool,
    /// The target holds a `.git` that is not one (the owner's `git init`).
    pub(super) foreign_git: bool,
    /// `git worktree add` made a registration in the scratch whose `.git`
    /// was not moved in yet.
    pub(super) scratch: bool,
    /// The new branch exists (made by an interrupted `worktree add`, or by
    /// someone else), though git holds nothing of the tree: left alone and
    /// reported. With its tip.
    pub(super) branch_left: Option<(String, String)>,
}

impl GitHolds {
    pub(super) fn has_it(&self) -> bool {
        self.registered || self.scratch
    }

    /// The sentences that tell the owner what git still has.
    pub(super) fn told(&self, run: &Run<'_>) -> String {
        let mut out = String::new();
        if self.registered {
            out.push_str(&format!(
                " git has it registered as a worktree of {}.",
                run.plan.common_dir.display()
            ));
        }
        if self.scratch {
            out.push_str(&format!(
                " git registered a worktree for it in {} (its .git was not moved in yet).",
                run.parent_path().join(run.git_temp_name()).display()
            ));
        }
        if self.foreign_git {
            out.push_str(
                " It holds a .git of its own, which is not this repository's; it is kept.",
            );
        }
        if let Some((branch, tip)) = &self.branch_left {
            let common = crate::restore::git::q(&run.plan.common_dir.to_string_lossy());
            // Checked out in a worktree, deleting it would leave that
            // worktree on a branch that does not exist (review round 5,
            // finding 4): named, never offered.
            let elsewhere = crate::recycle::checked_out_elsewhere(
                &run.plan.common_dir,
                &format!("refs/heads/{branch}"),
                &run.plan.target,
            );
            if let Some(path) = elsewhere {
                out.push_str(&format!(
                    " The branch {branch} exists in {} at {} and is checked out in {path}; it is \
                     left alone (deleting it would leave that worktree on a branch that does not \
                     exist). Give this workspace another --branch.",
                    run.plan.common_dir.display(),
                    short(tip)
                ));
            } else if *tip == run.plan.commit {
                // At the very commit the workspace starts from, it holds
                // nothing that commit does not; the compare-and-delete
                // refuses if it moved since.
                out.push_str(&format!(
                    " The branch {branch} exists in {} at {} (an interrupted `git worktree add` \
                     may have made it); it is left alone. It holds no commit of its own, so \
                     `git -C {common} update-ref -d {} {}` removes it if it is not wanted (git \
                     refuses if it moved since).",
                    run.plan.common_dir.display(),
                    short(tip),
                    crate::restore::git::q(&format!("refs/heads/{branch}")),
                    run.plan.commit
                ));
            } else {
                out.push_str(&format!(
                    " The branch {branch} exists in {} at {}, not at this workspace's commit {}: \
                     someone else made it or moved it, and it may hold commits nothing else does. \
                     It is left alone; keep it, and give this workspace another --branch.",
                    run.plan.common_dir.display(),
                    short(tip),
                    short(&run.plan.commit)
                ));
            }
        }
        out
    }
}

/// Look at what git holds of the target (and the scratch, and the branch).
pub(super) fn git_holds(run: &Run<'_>) -> GitHolds {
    let dotgit = run.plan.target.join(".git");
    let present = std::fs::symlink_metadata(&dotgit).is_ok();
    let registered =
        present && crate::restore::git::registration_of(&dotgit, &run.plan.common_dir).is_some();
    let scratch = PlatformRootedDir::open(&run.parent_path())
        .map(|parent| {
            !matches!(
                parent.metadata(&format!(
                    "{}/{}/.git",
                    run.git_temp_name(),
                    run.target_name()
                )),
                Ok(None)
            )
        })
        .unwrap_or(false);
    let branch_left = match (&run.plan.branch, run.plan.new_branch, registered || scratch) {
        (Some(branch), true, false) => {
            let full = format!("refs/heads/{branch}");
            git_run(
                &run.plan.common_dir,
                &["rev-parse", "--verify", "--quiet", &full],
            )
            .ok()
            .map(|tip| (branch.clone(), git_text(tip)))
        }
        _ => None,
    };
    GitHolds {
        registered,
        foreign_git: present && !registered,
        scratch,
        branch_left,
    }
}

/// Remove ckpt's marker from `tree` only if it is still the one this run
/// wrote: judged on the open handle of the very entry the unlink acts on
/// (anything else, swapped in meanwhile, is put back untouched).
pub(super) fn remove_own_marker(run: &Run<'_>, tree: &PlatformRootedDir) -> bool {
    let id = run.record.workspace_id.clone();
    let nonce = run.create().marker_nonce.clone();
    let guard = |existing: checkpoint_fs::Existing<'_>| -> Result<(), CheckpointError> {
        use std::io::Read as _;
        let not_ours = || fail("ws/new-marker-not-ours", "the marker is not this run's");
        match existing {
            checkpoint_fs::Existing::File(file) => {
                let mut bytes = Vec::new();
                file.take(16 * 1024)
                    .read_to_end(&mut bytes)
                    .map_err(|_| not_ours())?;
                match crate::registry::Marker::parse(&bytes) {
                    Some(m) if m.workspace_id == id && m.marker_nonce == nonce => Ok(()),
                    _ => Err(not_ours()),
                }
            }
            _ => Err(not_ours()),
        }
    };
    tree.remove_entry_no_xdev_guarded(MARKER_FILE, &guard)
        .is_ok()
        && !matches!(tree.metadata(MARKER_FILE), Ok(Some(_)))
}

/// A placed tree git does not hold: ckpt lets go of it and keeps every file
/// (H148). Its own marker is removed when it is still the one this run wrote
/// (a marker of this store in an unregistered tree would make every `ckpt`
/// run inside it act on this store as a workspace of it); anything else in
/// the tree, the owner's files and a `.git` of their own included, is never
/// touched. Returns what the owner is told.
/// What to do with a tree ws new let go of. No checkpoint holds what was
/// changed or added in it, so removing it is said to be for good.
pub(super) const UNSAVED_TREE: &str =
    "No checkpoint holds it as it is now (anything changed or added in \
     it is nowhere else), so removing it cannot be undone: copy out what you want, or `ckpt ws \
     adopt` it and `ckpt ws save` it, before you remove it. Or keep it.";

pub(super) fn release_placed(
    run: &Run<'_>,
    holds: &GitHolds,
    git_said_text: Option<&str>,
) -> String {
    let marker_removed = PlatformRootedDir::open(&run.plan.target)
        .map(|tree| remove_own_marker(run, &tree))
        .unwrap_or(false);
    format!(
        "{} holds the files of {}{}{}; nothing in it was removed{} and it is not a registered \
         workspace. {UNSAVED_TREE}{}",
        run.plan.target.display(),
        run.plan.rev,
        if holds.registered {
            ""
        } else {
            " but is not a git worktree"
        },
        git_said_text
            .map(|t| format!(" (git said: {t})"))
            .unwrap_or_default(),
        if marker_removed {
            " but ckpt's own marker"
        } else {
            ""
        },
        holds.told(run)
    )
}

/// git refusals that another attempt cannot change: the tree is let go of.
/// Anything else (a timeout, a lock, a full disk) keeps the record for
/// another `--continue`.
pub(super) fn permanent_git_refusal(detail: &str) -> bool {
    [
        "already exists",
        "is not a valid branch name",
        "already checked out",
        "is already used by worktree",
        "already registered",
        "not a valid object name",
        "invalid reference",
        "holds a .git that is not the worktree registration",
    ]
    .iter()
    .any(|needle| detail.contains(needle))
}

/// What git said, out of an attach outcome's detail.
pub(super) fn git_said(detail: &str) -> &str {
    detail
        .split_once("git failed: ")
        .map(|(_, rest)| rest.split(')').next().unwrap_or(rest))
        .unwrap_or(detail)
}

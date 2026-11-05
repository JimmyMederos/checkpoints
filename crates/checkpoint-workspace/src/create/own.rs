//! What proves a tree is the one this run made, and how the run lets go of
//! one that is not.
//!
//! Both paths make their `git worktree add` under a lock whose reason is the
//! run's nonce (`ckpt <nonce>`, durable in the `creating` record before the
//! add): only this run writes it. The lock stays on until the record says
//! `ready`, and goes last. The one rule ([`crate::restore::git::verdict`],
//! shared with `ws restore`): a tree is this run's if and only if its
//! registration carries that lock, HEAD, the ref and the commit are the
//! planned ones, and nothing at the target is a `.git` other than that
//! registration (review round 8). Every `--continue` asks it; anything not
//! the run's is never marked, adopted or finished: `--continue` names only
//! `--abandon`, and `--abandon` lets go of it ([`release`]), deleting
//! nothing but ckpt's own marker and lock.

use super::*;
use crate::restore::git::{locked_by, locked_with, registration_of, unlock_admin, Registration};

/// The reason this run's `git worktree add` locks its registration with.
pub(super) fn lock_reason(run: &Run<'_>) -> String {
    format!("ckpt {}", run.create().marker_nonce)
}

/// The registration at the target (the tree's `.git` names it), when it
/// carries this run's lock.
pub(super) fn ours_at_target(run: &Run<'_>) -> Option<PathBuf> {
    let admin = registration_of(&run.plan.target.join(".git"), &run.plan.common_dir)?;
    locked_with(&admin, &lock_reason(run)).then_some(admin)
}

/// Every registration of the repository carrying this run's lock.
pub(super) fn our_locks(run: &Run<'_>) -> Vec<Registration> {
    locked_by(&run.plan.common_dir, &lock_reason(run))
}

/// The last step of a run whose record is `ready`: this run's lock goes,
/// by admin directory. One that cannot be removed now is removed by the
/// next verb that loads the record ([`crate::restore::git::clear_ready_lock`]);
/// the note says so.
pub(super) fn unlock_after_ready(run: &mut Run<'_>) {
    for reg in our_locks(run) {
        if let Err(why) = unlock_admin(&reg.admin, &lock_reason(run)) {
            run.notes.push(format!(
                "ckpt's lock on the worktree registered at {} could not be removed yet ({why}); \
                 the next ckpt command that reads this workspace removes it",
                reg.tree.display()
            ));
        }
    }
}

/// Drop the record of a run that made nothing, unless a registration
/// carries this run's lock: no lock may outlive the record that names it
/// (review round 9). `true`: dropped.
pub(super) fn discard_unless_locked(run: &Run<'_>) -> bool {
    if !our_locks(run).is_empty() {
        return false;
    }
    let op = run.create().op.clone();
    run.registry
        .discard_create(&run.record.workspace_id, &op)
        .is_ok()
}

/// Whose the tree at the target, and what git holds of it, are.
pub(super) enum Owned {
    /// This run's (or git holds nothing of it yet, on the fast path).
    Proven,
    /// Not this run's, and why.
    NotOurs(String),
}

/// The one rule, for this run. The fast path's registration may still be
/// in its scratch, which counts only while the tree carries this run's
/// marker; the slow path registers at the target, so a placed slow tree
/// git holds nothing of is not this run's either.
pub(super) fn ownership(run: &Run<'_>, holds: &GitHolds) -> Owned {
    let scratch_tree = run
        .parent_path()
        .join(run.git_temp_name())
        .join(run.target_name());
    let fast = run.plan.method == Method::Fast;
    let reason = lock_reason(run);
    // Both paths register in the scratch first (the slow path checks the
    // whole tree out there): a registration there that carries the run's
    // lock is the run's.
    let claim = crate::restore::git::Claim {
        common: &run.plan.common_dir,
        target: &run.plan.target,
        scratch_tree: Some(scratch_tree.as_path()),
        reason: &reason,
        head: &run.plan.commit,
        branch: run.plan.branch.as_deref(),
    };
    match crate::restore::git::verdict(&claim) {
        crate::restore::git::Verdict::NotOurs(why) => Owned::NotOurs(why),
        crate::restore::git::Verdict::Ours(true) if fast && !run.placed() => {
            Owned::NotOurs(format!(
            "the worktree git registered in {} carries this run's lock, but the tree at {} does \
             not carry this run's marker",
            run.parent_path().join(run.git_temp_name()).display(),
            run.plan.target.display()
        ))
        }
        crate::restore::git::Verdict::Nothing if !fast && run.placed() => Owned::NotOurs(format!(
            "git holds no registration of {} any more{}",
            run.plan.target.display(),
            if holds.foreign_git {
                ""
            } else {
                " (its .git is gone)"
            }
        )),
        _ => Owned::Proven,
    }
}

/// The refusal for a tree this run cannot prove is its own: nothing is
/// touched, and the only way out named is `--abandon`, which keeps it.
pub(super) fn not_this_runs(run: &Run<'_>, why: Option<String>) -> CheckpointError {
    let holds = git_holds(run);
    let why = why.unwrap_or_else(|| {
        format!(
            "{} exists but holds no marker of this run and git holds no registration of it this \
             run made, so nothing tells it is this workspace's tree",
            run.plan.target.display()
        )
    });
    fail(
        "ws/new-target-exists",
        format!(
            "{why}; nothing was touched, and `--continue` cannot finish it: `ckpt ws new {} \
             --abandon` lets go of this run and keeps what is there as it is.{}",
            run.record.name,
            holds.told(run)
        ),
    )
}

/// Let go of this run, the one way every path does: the git side through
/// [`crate::restore::git::release_git`] (this run's locks off, by admin
/// directory; its own registration at the target pointed at the tree when
/// it still names the scratch; a registration left in its scratch named
/// with its guarded removal), ckpt's marker removed when it is still this
/// run's (guarded), nothing else deleted: the tree, its branch and commits,
/// any `.git` and any other registration stay. The record is discarded
/// last. What the owner is told, every command ckpt did not run included.
pub(super) fn release(
    run: &Run<'_>,
    holds: &GitHolds,
    why: Option<&str>,
    git_said: Option<&str>,
) -> Result<String, CheckpointError> {
    let target = &run.plan.target;
    let placed = run.placed();
    let reason = lock_reason(run);
    let scratch_tree = run
        .parent_path()
        .join(run.git_temp_name())
        .join(run.target_name());
    let claim = crate::restore::git::Claim {
        common: &run.plan.common_dir,
        target,
        scratch_tree: Some(&scratch_tree),
        reason: &reason,
        head: &run.plan.commit,
        branch: run.plan.branch.as_deref(),
    };
    let (mut done, commands) = crate::restore::git::release_git(&claim);
    // A lock of this run's that could not be removed keeps the record: no
    // lock may outlive the record that names it (review round 9).
    if !commands.is_empty() {
        return Err(fail(
            "ws/new-git-failed",
            format!(
                "ckpt could not remove its own lock from the worktree registration this run made \
                 ({}), so the run is kept `creating`: remove the lock by hand (`{}`), then `ckpt \
                 ws new {} --abandon` again. Nothing was removed",
                done.join("; "),
                commands.join("`; `"),
                run.record.name
            ),
        ));
    }
    // The registration left in this run's own scratch, described.
    if holds.scratch && !done.iter().any(|d| d.contains(&run.git_temp_name())) {
        done.push(format!(
            "the worktree registration git made in {} (holding only its .git) is left as it is: \
             whether to keep or drop it is yours to decide",
            run.parent_path().join(run.git_temp_name()).display()
        ));
    }
    let marker_removed = placed
        && PlatformRootedDir::open(target)
            .map(|tree| remove_own_marker(run, &tree))
            .unwrap_or(false);
    let mut text = if placed {
        format!(
            "{} holds the files of {}{}{}; nothing in it was removed{} and it is not a \
             registered workspace. {UNSAVED_TREE}",
            target.display(),
            run.plan.rev,
            if holds.registered {
                ""
            } else {
                " but is not a git worktree"
            },
            git_said
                .map(|t| format!(" (git said: {t})"))
                .unwrap_or_default(),
            if marker_removed {
                " but ckpt's own marker"
            } else {
                ""
            },
        )
    } else if std::fs::symlink_metadata(target).is_ok() {
        format!(
            "{} exists and is kept as it is (it holds no marker of this run, so it may be this \
             workspace's tree with its marker removed, or something else); nothing in it was \
             touched and it is not a registered workspace. {UNSAVED_TREE}",
            target.display()
        )
    } else {
        String::new()
    };
    text.push_str(&holds.told(run));
    if let Some(why) = why {
        text.push_str(&format!(
            " {why}; it is let go of as it is: no file, branch or commit of it was touched, and \
             git is yours to keep or change."
        ));
    }
    for line in done {
        text.push_str(&format!(" {line}."));
    }
    let op = run.create().op.clone();
    run.registry.discard_create(&run.record.workspace_id, &op)?;
    Ok(text.trim().to_string())
}

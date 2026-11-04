//! What proves a tree, or a worktree registration, is the one this run
//! made, and ckpt's lock on the registration that carries the proof.
//!
//! Both paths make their `git worktree add` under a lock whose reason is the
//! run's nonce (`ckpt <nonce>`, durable in the `creating` record before the
//! add): only this run writes it, so a registration that carries it is this
//! run's, and one that does not may be anybody's (the owner's own `git
//! worktree add` at the target after a run stopped before placement: review
//! round 6, finding 1). The lock is read from the registration's `locked`
//! file, so on any git version (finding 7b). On the fast path the lock goes
//! once the attach is recorded (`create.phase` `attached`); from then on the
//! tree's marker and that record are the proof. Anything not proven is never
//! marked, adopted, finished or reported as created: `--abandon` lets go of
//! it, keeping the tree and the branch (findings 2 and 3).

use super::*;
use crate::restore::git::{locked_by, locked_with, registration_of, unlock, Registration};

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

/// Every registration of the repository carrying this run's lock, wherever
/// its tree is or was (the target, the scratch, or a path a stale
/// registration took the tree over from).
pub(super) fn our_locks(run: &Run<'_>) -> Vec<Registration> {
    locked_by(&run.plan.common_dir, &lock_reason(run))
}

/// Let go of this run's lock, wherever a registration still carries it.
pub(super) fn unlock_ours(run: &Run<'_>) -> Result<(), CheckpointError> {
    for reg in our_locks(run) {
        unlock(&run.plan.common_dir, &reg).map_err(|why| {
            fail(
                "ws/new-git-failed",
                format!(
                    "`git worktree unlock {}` failed ({why}); the workspace is recorded as \
                     `creating`: `ckpt ws new {} --continue` tries again",
                    reg.tree.display(),
                    run.record.name
                ),
            )
        })?;
    }
    Ok(())
}

/// `--abandon`: let go of this run's lock, whatever git's version. What the
/// owner is told: that it went, or the command that removes it.
pub(super) fn release_lock(run: &Run<'_>) -> Vec<String> {
    our_locks(run)
        .into_iter()
        .map(|reg| match unlock(&run.plan.common_dir, &reg) {
            Ok(()) => format!(
                "ckpt's lock on the worktree registered at {} was removed",
                reg.tree.display()
            ),
            Err(why) => format!(
                "ckpt's lock on the worktree registered at {} could not be removed ({why}): `git \
                 -C {} worktree unlock {}` removes it",
                reg.tree.display(),
                crate::restore::git::q(&run.plan.common_dir.to_string_lossy()),
                crate::restore::git::q(&reg.tree.to_string_lossy())
            ),
        })
        .collect()
}

/// Whose the tree at the target, and what git holds of it, are.
pub(super) enum Owned {
    /// This run's, at the planned ref and commit: `--continue` finishes.
    Proven,
    /// This run's registration, but its HEAD or branch moved since (someone
    /// worked in it), or nothing proves it is this run's: said why.
    NotOurs(String),
}

/// The fast path's verdict on what git holds of the target. A registration
/// at the target is this run's when it carries the run's lock, or when the
/// record says this run attached it (`attached`) and the tree still carries
/// this run's marker; one in the scratch only when it carries the lock and
/// the tree is this run's.
pub(super) fn fast_ownership(run: &Run<'_>, holds: &GitHolds) -> Owned {
    let reason = lock_reason(run);
    let placed = run.placed();
    let target = run.plan.target.display();
    if holds.registered {
        let by_lock = ours_at_target(run).is_some();
        let by_record = placed && run.create().phase == CREATE_ATTACHED;
        if !by_lock && !by_record {
            return Owned::NotOurs(format!(
                "{target} is a worktree registered with git, but nothing proves it is the one \
                 this run made (it carries neither this run's lock nor{} a record of this run \
                 attaching it)",
                if placed {
                    ""
                } else {
                    " this run's marker, nor"
                }
            ));
        }
        // The lock alone (the marker went: `git clean -fdx`) proves the
        // registration too: `--continue` writes the marker again.
        let symbolic = git_run(&run.plan.target, &["symbolic-ref", "--quiet", "HEAD"])
            .ok()
            .map(git_text);
        let head = git_run(
            &run.plan.target,
            &["rev-parse", "--verify", "--quiet", "HEAD"],
        )
        .ok()
        .map(git_text);
        let want = run.plan.branch.as_ref().map(|b| format!("refs/heads/{b}"));
        if symbolic != want || head.as_deref() != Some(run.plan.commit.as_str()) {
            return Owned::NotOurs(format!(
                "{target} is the worktree this run registered, but its HEAD moved since: it is \
                 {} at {}, this run made {} at {} (someone worked in it)",
                symbolic.as_deref().unwrap_or("detached"),
                head.as_deref().map_or("no commit", short),
                want.as_deref().unwrap_or("a detached HEAD"),
                short(&run.plan.commit)
            ));
        }
        return Owned::Proven;
    }
    if holds.scratch {
        let dotgit = run
            .parent_path()
            .join(run.git_temp_name())
            .join(run.target_name())
            .join(".git");
        let by_lock = registration_of(&dotgit, &run.plan.common_dir)
            .is_some_and(|admin| locked_with(&admin, &reason));
        if !by_lock || !placed {
            return Owned::NotOurs(format!(
                "the worktree git registered in {} is not provably the one this run made ({})",
                run.parent_path().join(run.git_temp_name()).display(),
                if by_lock {
                    "the tree at the target does not carry this run's marker"
                } else {
                    "it does not carry this run's lock"
                }
            ));
        }
    }
    Owned::Proven
}

/// The refusal for a tree at the target this run cannot prove is its own:
/// nothing is touched, and the way out keeps it.
pub(super) fn not_this_runs(run: &Run<'_>) -> CheckpointError {
    let holds = git_holds(run);
    let away = if holds.registered {
        format!(
            "To keep it and go on, move it with `git -C {} worktree move {} <elsewhere>` (a plain \
             `mv` breaks its registration) and run --continue again",
            crate::restore::git::q(&run.plan.common_dir.to_string_lossy()),
            crate::restore::git::q(&run.plan.target.to_string_lossy())
        )
    } else {
        "Move it away and run --continue again".to_string()
    };
    fail(
        "ws/new-target-exists",
        format!(
            "{} exists but holds no marker of this run and is not a worktree registration this \
             run made (none there carries this run's lock), so nothing tells it is this \
             workspace's tree; nothing was touched. {away}, or `ckpt ws new {} --abandon`, which \
             lets go of this run and keeps it as it is.{}",
            run.plan.target.display(),
            run.record.name,
            holds.told(run)
        ),
    )
}

/// `--continue` of a fast run that attached git and recorded so: the lock
/// goes and the record becomes ready, once the tree is still this run's
/// registration at the planned ref and commit. Anything else refuses and
/// says `--abandon` is the way out (it keeps the tree and the branch): a
/// commit made in the tree since is never finished as this workspace's
/// start (review round 6, finding 3).
pub(super) fn finish_attached(run: &mut Run<'_>) -> Result<NewReport, CheckpointError> {
    let holds = git_holds(run);
    let verdict = if holds.registered {
        fast_ownership(run, &holds)
    } else {
        Owned::NotOurs(format!(
            "git has no registration of {} any more",
            run.plan.target.display()
        ))
    };
    if let Owned::NotOurs(why) = verdict {
        return Err(refusal(
            "ws/new-git-failed",
            format!(
                "the interrupted run attached git to the files at {}; since then, {why}. \
                 `--continue` does not take it over and nothing was touched: `ckpt ws new {} \
                 --abandon` lets go of it and keeps the tree, its branch and every commit",
                run.plan.target.display(),
                run.record.name
            ),
            JsonObject::from([(
                "target",
                JsonValue::from(run.plan.target.to_string_lossy().as_ref()),
            )]),
        ));
    }
    unlock_ours(run)?;
    let t = Instant::now();
    let checkpoint = run.create().checkpoint.clone();
    let record = ready(run, checkpoint.clone())?;
    run.timings.push(("record", t.elapsed().as_millis() as u64));
    run.notes
        .push("git was attached by the interrupted run; the record was finished".to_string());
    Ok(NewReport {
        record,
        method: Method::Fast,
        commit: run.plan.commit.clone(),
        branch: run.plan.branch.clone(),
        checkpoint,
        imported: false,
        files: 0,
        links: 0,
        bytes: 0,
        synced: false,
        resumed: true,
        index_prepared: false,
        git: GitOutcome {
            kind: "attached",
            detail: format!(
                "registered with {} by the interrupted run",
                run.plan.common_dir.display()
            ),
            commands: Vec::new(),
        },
        timings: run.timings.clone(),
        notes: run.notes.clone(),
    })
}

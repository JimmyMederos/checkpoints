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
use crate::restore::git::{
    dangling, locked_by, locked_with, q, registration_of, remove_command, scratch_drop_commands,
    unlock_admin, unlock_command, Registration,
};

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

/// Let go of this run's lock, wherever a registration still carries it, by
/// its admin directory (review round 7, finding 6). A failure keeps the
/// record: `--continue` tries again.
pub(super) fn unlock_ours(run: &Run<'_>) -> Result<(), CheckpointError> {
    for reg in our_locks(run) {
        unlock_admin(&reg.admin, &lock_reason(run)).map_err(|why| {
            fail(
                "ws/new-git-failed",
                format!(
                    "ckpt's lock on the worktree registered at {} could not be removed ({why}); \
                     the workspace is recorded as `creating`: `ckpt ws new {} --continue` tries \
                     again",
                    reg.tree.display(),
                    run.record.name
                ),
            )
        })?;
    }
    Ok(())
}

/// Whose the tree at the target, and what git holds of it, are.
pub(super) enum Owned {
    /// This run's, at the planned ref and commit: `--continue` finishes.
    Proven,
    /// This run's registration, but its HEAD or branch moved since (someone
    /// worked in it), or nothing proves it is this run's: said why.
    NotOurs(String),
}

/// The one verdict on what git holds of the target, behind every
/// `--continue`, every `--abandon` and every release (review round 7): a
/// `.git` at the target that is not a registration of this repository (the
/// owner's `git init`) is never this run's, whatever else there is. A
/// registration at the target is this run's when it carries the run's
/// lock, or when the record says this run attached it (`attached`) and the
/// tree still carries this run's marker, and then only at the planned ref
/// and commit; one in the scratch only when it carries the lock and the
/// tree is this run's. When in doubt it is not this run's.
pub(super) fn ownership(run: &Run<'_>, holds: &GitHolds) -> Owned {
    let reason = lock_reason(run);
    let placed = run.placed();
    let target = run.plan.target.display();
    if holds.foreign_git {
        return Owned::NotOurs(format!(
            "{target} holds a .git of its own that is not a worktree registration of {} (a `git \
             init` in it, say), so it is not this run's worktree",
            run.plan.common_dir.display()
        ));
    }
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

/// The refusal for a tree at the target this run cannot prove is its own
/// (or, once the attach was recorded, for one no longer there): nothing is
/// touched, and the way out keeps it. After the attach the only way out is
/// `--abandon`: nothing is built again (review round 7, finding 3).
pub(super) fn not_this_runs(run: &Run<'_>) -> CheckpointError {
    let holds = git_holds(run);
    let target = run.plan.target.display();
    let abandon = format!(
        "`ckpt ws new {} --abandon` lets go of this run and keeps what is there as it is",
        run.record.name
    );
    if run.create().phase != CREATE_INTENT {
        let what = if std::fs::symlink_metadata(&run.plan.target).is_ok() {
            format!(
                "{target} no longer carries this run's marker, and its registration no longer \
                 carries the run's lock, so nothing tells it is this workspace's tree"
            )
        } else {
            format!("{target} is not there any more")
        };
        return fail(
            "ws/new-target-exists",
            format!(
                "the interrupted run placed this workspace's tree and attached git to it, but \
                 {what}; nothing was touched, and `--continue` cannot finish it. {abandon}.{}",
                holds.told(run)
            ),
        );
    }
    let away = if holds.registered {
        format!(
            "To keep it and go on, move it with `git -C {} worktree move {} <elsewhere>` (a plain \
             `mv` breaks its registration) and run --continue again",
            q(&run.plan.common_dir.to_string_lossy()),
            q(&run.plan.target.to_string_lossy())
        )
    } else {
        "Move it away and run --continue again".to_string()
    };
    fail(
        "ws/new-target-exists",
        format!(
            "{target} exists but holds no marker of this run and is not a worktree registration \
             this run made (none there carries this run's lock), so nothing tells it is this \
             workspace's tree; nothing was touched. {away}, or {abandon}.{}",
            holds.told(run)
        ),
    )
}

/// Let go of this run, the one way every path does (review round 7): every
/// lock carrying this run's nonce comes off, by its admin directory; this
/// run's registration at the target, when its `gitdir` still names the gone
/// scratch, is pointed at the tree first (`git worktree repair`), so no
/// prune can take its index and HEAD; ckpt's marker is removed when it is
/// still this run's (guarded); nothing else is deleted: the tree, its
/// branch and commits, any `.git` and any other registration stay. The
/// record is discarded last. What the owner is told, every command ckpt
/// did not run itself included.
pub(super) fn release(
    run: &Run<'_>,
    holds: &GitHolds,
    why: Option<&str>,
    git_said: Option<&str>,
) -> Result<String, CheckpointError> {
    let reason = lock_reason(run);
    let common = &run.plan.common_dir;
    let target = &run.plan.target;
    let placed = run.placed();
    let mut done: Vec<String> = Vec::new();
    let mut commands: Vec<String> = Vec::new();
    if let Some(admin) = ours_at_target(run) {
        if dangling(&admin, &target.join(".git")) {
            let t = target.to_string_lossy().into_owned();
            if run_writing(common, &["worktree", "repair", &t]).is_err() {
                commands.push(format!(
                    "git -C {} worktree repair {}",
                    q(&common.to_string_lossy()),
                    q(&t)
                ));
            }
        }
    }
    let scratch = run.parent_path().join(run.git_temp_name());
    let scratch_tree = scratch.join(run.target_name());
    for reg in our_locks(run) {
        match unlock_admin(&reg.admin, &reason) {
            Ok(_) => done.push(format!(
                "ckpt's lock on the worktree registered at {} was removed",
                reg.tree.display()
            )),
            Err(e) => commands.push(format!(
                "{}  # ckpt's lock on {} ({e})",
                unlock_command(&reg.admin),
                reg.tree.display()
            )),
        }
        // A registration this run made whose tree is gone (one a stale
        // registration took the tree over from) holds a branch and nothing
        // else: its targeted removal is named, never run.
        let gone = std::fs::symlink_metadata(&reg.tree).is_err();
        if gone && reg.tree != scratch_tree && !same_registration(&reg, target, common) {
            commands.push(remove_command(common, &reg.tree, None));
        }
    }
    if holds.scratch {
        commands.extend(scratch_drop_commands(common, &scratch, &run.target_name()));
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
            " {why}; it is let go of as it is: no file, branch or commit of it was touched."
        ));
    }
    for line in done {
        text.push_str(&format!(" {line}."));
    }
    if !commands.is_empty() {
        text.push_str(&format!(
            " ckpt did not run these; run them if you want them: `{}`",
            commands.join("`; `")
        ));
    }
    let op = run.create().op.clone();
    run.registry.discard_create(&run.record.workspace_id, &op)?;
    Ok(text.trim().to_string())
}

/// Whether `reg` is the registration the target's `.git` names.
fn same_registration(reg: &Registration, target: &Path, common: &Path) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).ok();
    registration_of(&target.join(".git"), common).is_some_and(|a| canon(&a) == canon(&reg.admin))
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
        ownership(run, &holds)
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

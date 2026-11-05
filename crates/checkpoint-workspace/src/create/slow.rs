//! The slow path: `git worktree add` does the checkout, in this run's
//! private scratch and under its lock; the finished tree is renamed into
//! place in one step and git pointed at it. A resume takes up only what the
//! lock proves is this run's, and nothing is at the target before the tree
//! is whole.

use super::*;
use crate::restore::git::{dangling, index_from_head, locked_with, registration_of};

/// Where this run's `git worktree add` checks out: `<parent>/<scratch>/<name>`,
/// ckpt's own private directory beside the target. Nothing is at the target
/// before the tree is whole (as on the fast path: review of the hardening,
/// findings 1 to 3).
pub(super) fn scratch_tree(run: &Run<'_>) -> PathBuf {
    run.parent_path()
        .join(run.git_temp_name())
        .join(run.target_name())
}

/// The registration this run's add made in its scratch, while it carries the
/// run's lock.
pub(super) fn ours_in_scratch(run: &Run<'_>) -> Option<PathBuf> {
    let admin = registration_of(&scratch_tree(run).join(".git"), &run.plan.common_dir)?;
    locked_with(&admin, &lock_reason(run)).then_some(admin)
}

/// A checkout this run's git began in the private scratch and did not end
/// (killed inside git, H163). What is there was written by git or by this
/// run and never seen by anyone, so it is made exactly HEAD's: the index
/// built from HEAD under ckpt's own name (git's `index.lock` is never
/// taken), every file written from it, and anything else in the scratch
/// tree (a temporary of git's or of the marker's write) removed.
fn complete_private(run: &Run<'_>, admin: &Path) -> Result<(), CheckpointError> {
    let tree = scratch_tree(run);
    let failed = |what: &str, why: String| {
        fail(
            "ws/new-git-failed",
            format!(
                "finishing the checkout an earlier run's git began in {} ({what}) failed: {why}; \
                 the workspace stays `creating`: `ckpt ws new {} --continue` tries again, \
                 `--abandon` lets go of it",
                tree.display(),
                run.record.name
            ),
        )
    };
    index_from_head(&tree, admin, true, true).map_err(|why| failed("its index", why))?;
    run_writing(&tree, &["checkout-index", "--all", "--force"])
        .map_err(|err| failed("its files", err.reason()))?;
    run_writing(&tree, &["clean", "-ffdxq"])
        .map_err(|err| failed("what git did not write", err.reason()))?;
    Ok(())
}

/// Whether the branch this run's `git worktree add -b` was to make exists, at
/// the planned commit: an add that died after making it (git takes back the
/// worktree, not the branch). Then the record is kept and a resume takes the
/// branch up (review of the hardening, finding 1); it is never deleted.
fn branch_left_by_this_run(run: &Run<'_>) -> bool {
    let (true, Some(branch)) = (run.plan.new_branch, &run.plan.branch) else {
        return false;
    };
    git_run(
        &run.plan.common_dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .ok()
    .map(git_text)
        == Some(run.plan.commit.clone())
}

/// git pointed at the placed tree (`repair`, while the registration still
/// names the scratch), then the registration checked: this run's lock, the
/// planned ref and commit, and an index.
fn attach_placed(run: &Run<'_>) -> Result<(), CheckpointError> {
    let target = &run.plan.target;
    let dotgit = target.join(".git");
    let common = &run.plan.common_dir;
    let stays = |why: String| {
        fail(
            "ws/new-git-failed",
            format!(
                "{why}; the workspace stays `creating`: fix what git reported, then `ckpt ws \
                 new {} --continue`, or `--abandon` (which keeps the tree)",
                run.record.name
            ),
        )
    };
    if registration_of(&dotgit, common).is_some_and(|a| dangling(&a, &dotgit)) {
        let target_text = target.to_string_lossy().into_owned();
        run_writing(common, &["worktree", "repair", &target_text]).map_err(|err| {
            stays(format!(
                "pointing the worktree registration at {} failed ({})",
                target.display(),
                err.reason()
            ))
        })?;
    }
    let Some(admin) = ours_at_target(run) else {
        return Err(not_this_runs(run, None));
    };
    let head = git_run(target, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .ok()
        .map(git_text);
    let symbolic = git_run(target, &["symbolic-ref", "--quiet", "HEAD"])
        .ok()
        .map(git_text);
    if head.as_deref() != Some(run.plan.commit.as_str())
        || symbolic != run.plan.branch.as_ref().map(|b| format!("refs/heads/{b}"))
    {
        return Err(not_this_runs(run, None));
    }
    if !admin.join("index").exists() {
        index_from_head(target, &admin, true, false)
            .map_err(|why| stays(format!("filling the worktree's index failed ({why})")))?;
    }
    Ok(())
}

/// The slow path: `git worktree add` does the checkout, in this run's
/// private scratch; the whole tree is renamed into place and git pointed at
/// it.
pub(super) fn slow(
    run: &mut Run<'_>,
    reason: &str,
    resumed: bool,
) -> Result<NewReport, CheckpointError> {
    run.notes.push(format!(
        "checked out by `git worktree add` (slower): {reason}"
    ));
    let target = run.plan.target.clone();
    // Every resume asks the one rule (review rounds 8 and 9): what git holds
    // that is not provably this run's names only `--abandon`.
    if resumed {
        let holds = git_holds(run);
        if let Owned::NotOurs(why) = ownership(run, &holds) {
            return Err(not_this_runs(run, Some(why)));
        }
    }
    let placed = resumed && run.placed();
    let t = Instant::now();
    if !placed {
        if std::fs::symlink_metadata(&target).is_ok() {
            return Err(not_this_runs(run, None));
        }
        if run.plan.make_parent {
            let parent = run.parent_path();
            if let Err(err) = std::fs::create_dir(&parent) {
                if err.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(fail(
                        "ws/new-no-parent",
                        format!("cannot create {}: {err}", parent.display()),
                    ));
                }
            }
            refuse_unsafe_parent(&parent)?;
        }
        let parent = PlatformRootedDir::open(&run.parent_path())?;
        let sname = run.git_temp_name();
        let stree = scratch_tree(run);
        let lock = lock_reason(run);
        if let Some(admin) = ours_in_scratch(run) {
            // A checkout this run's add began: finished in private.
            complete_private(run, &admin)?;
            run.notes.push(format!(
                "the checkout an earlier run's `git worktree add` began in {} was finished",
                stree.display()
            ));
        } else {
            // Nothing of this run is registered: what the scratch holds (git
            // took its worktree back, or an earlier run stopped first) was
            // never public, and goes.
            if parent.metadata(&sname)?.is_some() {
                let container = parent.open_child_root(&sname)?;
                crate::reclaim::delete::remove_contents(&container, &mut |_| {})?;
                drop(container);
                parent.remove_empty_dir(&sname)?;
            }
            parent.create_child_root_exclusive(&sname)?;
            let stree_text = stree.to_string_lossy().into_owned();
            // Locked with the run's reason as git makes it (git 2.35+), or
            // right after on an older git.
            let modern = crate::git::version(&run.plan.common_dir).is_some_and(|v| v >= (2, 35));
            let mut args: Vec<&str> = vec!["worktree", "add", "--quiet"];
            if modern {
                args.extend(["--lock", "--reason", lock.as_str()]);
            }
            let new_branch = run.plan.new_branch && !branch_left_by_this_run(run);
            let commit = run.plan.commit.clone();
            match &run.plan.branch {
                Some(branch) if new_branch => {
                    args.extend(["-b", branch.as_str(), stree_text.as_str(), commit.as_str()])
                }
                Some(branch) => args.extend([stree_text.as_str(), branch.as_str()]),
                None => args.extend(["--detach", stree_text.as_str(), commit.as_str()]),
            }
            if let Err(err) = run_writing(&run.plan.request.project_root, &args) {
                // The record is kept while anything of this run is left in
                // git (a lock, a branch its add made); otherwise it goes.
                let kept = branch_left_by_this_run(run) || !discard_unless_locked(run);
                if !kept {
                    let _ = parent.remove_empty_dir(&format!("{sname}/{}", run.target_name()));
                    let _ = parent.remove_empty_dir(&sname);
                }
                return Err(fail(
                    "ws/new-git-failed",
                    format!(
                        "`git worktree add` failed: {}{}",
                        err.reason(),
                        if kept {
                            format!(
                                "; the workspace is recorded as `creating`: `ckpt ws new {0} \
                                 --continue` tries again (taking up what git made), `ckpt ws \
                                 new {0} --abandon` lets go of it",
                                run.record.name
                            )
                        } else {
                            String::new()
                        }
                    ),
                ));
            }
            if !modern {
                if let Err(err) = run_writing(
                    &run.plan.common_dir,
                    &["worktree", "lock", "--reason", &lock, &stree_text],
                ) {
                    return Err(fail(
                        "ws/new-git-failed",
                        format!(
                            "`git worktree lock` of the worktree just made in {} failed ({}); \
                             nothing proves it is this run's, so the run goes no further. `ckpt \
                             ws new {} --abandon` lets go of it",
                            stree.display(),
                            err.reason(),
                            run.record.name
                        ),
                    ));
                }
            }
        }
        crash_point("ws-new:git-added-unmarked");
        // Excluded from git before it exists, so `git add -A` never takes it
        // (H159); written while the tree is still private.
        crate::registry::exclude_marker_from_git(&stree);
        crash_point("ws-new:excluded-unmarked");
        let marker = run
            .registry
            .marker_bytes(&run.record.workspace_id, &run.create().marker_nonce)?;
        PlatformRootedDir::open(&stree)?.durable_write(
            MARKER_FILE,
            &marker,
            PublishOptions::DURABLE,
        )?;
        crash_point("ws-new:marked-unplaced");
        // The whole tree, in one rename: the target holds nothing, or all
        // of it.
        parent.rename_noreplace(
            &format!("{sname}/{}", run.target_name()),
            &run.target_name(),
        )?;
        parent.sync_directory("").map_err(|err| {
            fail(
                "ws/new-placed-not-durable",
                format!(
                    "the tree was placed at {} but the directory could not be synced ({})",
                    target.display(),
                    err.message
                ),
            )
        })?;
        crash_point("ws-new:placed-unrepaired");
    }
    attach_placed(run)?;
    if let Ok(parent) = PlatformRootedDir::open(&run.parent_path()) {
        let _ = parent.remove_empty_dir(&run.git_temp_name());
    }
    // And on every finish (idempotent).
    crate::registry::exclude_marker_from_git(&target);
    run.timings.push(("git", t.elapsed().as_millis() as u64));
    crash_point("ws-new:attached-record-unfinished");
    let t = Instant::now();
    let record = ready(run, None)?;
    run.timings.push(("record", t.elapsed().as_millis() as u64));
    // The lock the add was made under goes last, once the record says
    // `ready` (review round 8).
    crash_point("ws-new:ready-lock-unremoved");
    unlock_after_ready(run);
    Ok(NewReport {
        record,
        method: Method::Git {
            reason: reason.to_string(),
        },
        commit: run.plan.commit.clone(),
        branch: run.plan.branch.clone(),
        checkpoint: None,
        imported: false,
        files: 0,
        links: 0,
        bytes: 0,
        synced: false,
        resumed,
        git: GitOutcome {
            kind: "attached",
            detail: "checked out by git worktree add".to_string(),
            commands: Vec::new(),
        },
        index_prepared: false,
        timings: run.timings.clone(),
        notes: run.notes.clone(),
    })
}

/// The record becomes `ready`.
pub(super) fn ready(run: &Run<'_>, checkpoint: Option<String>) -> Result<Record, CheckpointError> {
    let op = run.create().op.clone();
    let policy = crate::policy::effective_hash(&run.plan.target, &run.plan.request.store);
    let now = now_iso();
    let (record, ()) = run
        .registry
        .update("ws-new", &run.record.workspace_id, |r| {
            if r.state != STATE_CREATING || r.create.as_ref().map(|c| &c.op) != Some(&op) {
                return Err(fail("ws/busy", "the ws new record changed under this run"));
            }
            r.state = STATE_READY.to_string();
            r.policy_hash = policy.clone();
            r.last_seen_at = now.clone();
            if checkpoint.is_some() {
                r.base_checkpoint = checkpoint.clone();
            }
            if let Some(c) = r.create.as_mut() {
                c.phase = CREATE_DONE.to_string();
                c.finished_at = Some(now.clone());
                c.staging = None;
                c.git_temp = None;
            }
            Ok(())
        })?;
    Ok(record)
}

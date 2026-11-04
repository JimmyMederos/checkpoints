//! The slow path: `git worktree add` does the checkout, under this run's
//! lock, and a resume adopts only the worktree that lock proves is its own.

use super::*;

/// A resumed slow path whose target is the registration THIS run's `git
/// worktree add` made: it carries the run's lock (`ckpt <nonce>`), it is at
/// the planned commit and ref, and it holds nothing git did not write (no
/// change, no untracked or ignored file: hooks are off, so git's own add
/// makes none). Then the add finished and the run stopped before the
/// marker: the marker is written and the run goes on. Anything else is not
/// recognised and kept; a marker that is not this run's refuses.
pub(super) fn own_slow_tree(run: &Run<'_>) -> Result<Option<String>, CheckpointError> {
    let target = run.plan.target.clone();
    if ours_at_target(run).is_none() {
        return Ok(None);
    }
    if std::fs::symlink_metadata(target.join(MARKER_FILE)).is_ok() {
        return Err(fail(
            "ws/new-marker-not-ours",
            format!(
                "{} carries a ckpt marker that is not this run's; nothing was touched",
                target.display()
            ),
        ));
    }
    let head = git_run(&target, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .ok()
        .map(git_text);
    let symbolic = git_run(&target, &["symbolic-ref", "--quiet", "HEAD"])
        .ok()
        .map(git_text);
    let clean = git_run(
        &target,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
        ],
    )
    .ok()
    .is_some_and(|out| out.is_empty());
    if head.as_deref() != Some(run.plan.commit.as_str())
        || symbolic != run.plan.branch.as_ref().map(|b| format!("refs/heads/{b}"))
        || !clean
    {
        return Ok(None);
    }
    let tree = PlatformRootedDir::open(&target)?;
    let marker = run
        .registry
        .marker_bytes(&run.record.workspace_id, &run.create().marker_nonce)?;
    tree.durable_write(MARKER_FILE, &marker, PublishOptions::DURABLE)?;
    crate::registry::exclude_marker_from_git(&target);
    Ok(Some(format!(
        "{} is the worktree this run's `git worktree add` made (it carries the run's lock), \
         at this workspace's commit with nothing in it git did not write; its marker was \
         written and the run goes on",
        target.display()
    )))
}

/// The slow path: `git worktree add` does the checkout.
pub(super) fn slow(
    run: &mut Run<'_>,
    reason: &str,
    resumed: bool,
) -> Result<NewReport, CheckpointError> {
    run.notes.push(format!(
        "checked out by `git worktree add` (slower): {reason}"
    ));
    let target = run.plan.target.clone();
    if resumed && !run.placed() && std::fs::symlink_metadata(&target).is_ok() {
        if let Some(note) = own_slow_tree(run)? {
            run.notes.push(note);
        }
    }
    let placed = resumed && run.placed();
    let t = Instant::now();
    if !placed {
        if std::fs::symlink_metadata(&target).is_ok() {
            let holds = git_holds(run);
            // A registered worktree moves with `git worktree move`: a plain
            // `mv` leaves git's registration pointing at the old path.
            let away = if holds.registered {
                let c = crate::restore::git::q(&run.plan.common_dir.to_string_lossy());
                let t = crate::restore::git::q(&target.to_string_lossy());
                // git refuses to move a locked worktree: the run's own lock
                // goes first (review round 6, finding 6).
                let ours = ours_at_target(run).is_some();
                format!(
                    "It is a registered worktree of {}{}: move it with `{}git -C {c} worktree \
                     move {t} <elsewhere>` (a plain `mv` breaks the registration)",
                    run.plan.common_dir.display(),
                    if ours {
                        ", locked by this run (git moves no locked worktree; the unlock below \
                         removes that lock, and so does `--abandon`)"
                    } else {
                        ""
                    },
                    if ours {
                        format!("git -C {c} worktree unlock {t} && ")
                    } else {
                        String::new()
                    }
                )
            } else {
                "Move it away".to_string()
            };
            return Err(fail(
                "ws/new-target-exists",
                format!(
                    "{} exists but holds no marker of this run and is not the worktree this \
                     run's `git worktree add` made, so nothing tells it is this workspace's \
                     tree; nothing was touched. {away} and run --continue again, or `ckpt ws \
                     new {} --abandon` (which keeps it).{}",
                    target.display(),
                    run.record.name,
                    holds.told(run)
                ),
            ));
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
        let target_text = target.to_string_lossy().into_owned();
        // Locked with the run's reason as git makes it (git 2.35+), or right
        // after on an older git (a crash in between leaves a worktree nothing
        // proves is this run's, which a resume never adopts).
        let lock = lock_reason(run);
        let modern = crate::git::version(&run.plan.common_dir).is_some_and(|v| v >= (2, 35));
        let mut args: Vec<&str> = vec!["worktree", "add", "--quiet"];
        if modern {
            args.extend(["--lock", "--reason", lock.as_str()]);
        }
        let mut new_branch = run.plan.new_branch;
        if resumed && new_branch {
            if let Some(branch) = &run.plan.branch {
                let full = format!("refs/heads/{branch}");
                if run_git_ok(
                    &run.plan.common_dir,
                    &["rev-parse", "--verify", "--quiet", &full],
                ) {
                    new_branch = false;
                }
            }
        }
        let commit = run.plan.commit.clone();
        match &run.plan.branch {
            Some(branch) if new_branch => {
                args.extend(["-b", branch.as_str(), target_text.as_str(), commit.as_str()])
            }
            Some(branch) => args.extend([target_text.as_str(), branch.as_str()]),
            None => args.extend(["--detach", target_text.as_str(), commit.as_str()]),
        }
        if let Err(err) = run_writing(&run.plan.request.project_root, &args) {
            let op = run.create().op.clone();
            if std::fs::symlink_metadata(&target).is_err() {
                let _ = run.registry.discard_create(&run.record.workspace_id, &op);
            }
            return Err(fail(
                "ws/new-git-failed",
                format!("`git worktree add` failed: {}", err.reason()),
            ));
        }
        if !modern {
            // Without its lock nothing proves the worktree is this run's
            // after a stop: the run goes no further (review round 7, finding
            // 5); `--abandon` lets go of it.
            if let Err(err) = run_writing(
                &run.plan.common_dir,
                &["worktree", "lock", "--reason", &lock, &target_text],
            ) {
                return Err(fail(
                    "ws/new-git-failed",
                    format!(
                        "`git worktree lock` of the worktree just made at {} failed ({}); \
                         nothing proves it is this run's, so the run goes no further. `ckpt ws \
                         new {} --abandon` lets go of it and keeps it",
                        target.display(),
                        err.reason(),
                        run.record.name
                    ),
                ));
            }
        }
        crash_point("ws-new:git-added-unmarked");
        let tree = PlatformRootedDir::open(&target)?;
        let marker = run
            .registry
            .marker_bytes(&run.record.workspace_id, &run.create().marker_nonce)?;
        tree.durable_write(MARKER_FILE, &marker, PublishOptions::DURABLE)?;
        crate::registry::exclude_marker_from_git(&target);
    }
    // The lock the add was made under goes once the marker says the tree is
    // this workspace's (a resume that finds it still there lets it go).
    unlock_ours(run)?;
    run.timings.push(("git", t.elapsed().as_millis() as u64));
    crash_point("ws-new:attached-record-unfinished");
    let t = Instant::now();
    let record = ready(run, None)?;
    run.timings.push(("record", t.elapsed().as_millis() as u64));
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

pub(super) fn run_git_ok(root: &Path, args: &[&str]) -> bool {
    git_run(root, args).is_ok()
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

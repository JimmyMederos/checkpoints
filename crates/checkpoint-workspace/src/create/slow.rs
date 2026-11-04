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
    // A link left where the tree was is not the tree (H160).
    if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
        return Ok(None);
    }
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
    if head.as_deref() != Some(run.plan.commit.as_str())
        || symbolic != run.plan.branch.as_ref().map(|b| format!("refs/heads/{b}"))
    {
        return Ok(None);
    }
    let status = |target: &Path| {
        git_run(
            target,
            &[
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignored",
            ],
        )
        .ok()
        .map(git_text)
    };
    if status(&target).as_deref() != Some("") && !finish_checkout(&target, &status)? {
        return Ok(None);
    }
    let tree = PlatformRootedDir::open(&target)?;
    let marker = run
        .registry
        .marker_bytes(&run.record.workspace_id, &run.create().marker_nonce)?;
    // Excluded from git before it exists, so `git add -A` never takes it
    // (H159).
    crate::registry::exclude_marker_from_git(&target);
    tree.durable_write(MARKER_FILE, &marker, PublishOptions::DURABLE)?;
    Ok(Some(format!(
        "{} is the worktree this run's `git worktree add` made (it carries the run's lock), \
         at this workspace's commit with nothing in it git did not write; its marker was \
         written and the run goes on",
        target.display()
    )))
}

/// `git worktree add` killed inside git, after it registered the worktree
/// under this run's lock (H163): before the checkout, part way through it,
/// or before its index. What git had not written yet is written, and only
/// that: the index from HEAD when there is none, then the files HEAD has that
/// are missing (`checkout-index` without `--force` never writes over a
/// file). Only while the index is HEAD's and nothing in the tree differs from
/// HEAD but missing files; `false` (the tree is left to `--abandon`)
/// otherwise, or when it is not clean after.
fn finish_checkout(
    target: &Path,
    status: &dyn Fn(&Path) -> Option<String>,
) -> Result<bool, CheckpointError> {
    let index = git_run(target, &["rev-parse", "--git-path", "index"])
        .ok()
        .map(git_text)
        .map(|p| target.join(p));
    let Some(index) = index else {
        return Ok(false);
    };
    if std::fs::symlink_metadata(&index).is_err() {
        if run_writing(target, &["read-tree", "HEAD"]).is_err() {
            return Ok(false);
        }
    } else if git_run(target, &["diff", "--cached", "--quiet", "HEAD"]).is_err() {
        // An index that is not HEAD's: staged by someone, not git's own.
        return Ok(false);
    }
    // Exactly what differs, NUL-separated and untrimmed: only files HEAD has
    // and the tree lacks (` D <path>`) may be written.
    let Ok(raw) = git_run(
        target,
        &[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
            "--ignored",
        ],
    ) else {
        return Ok(false);
    };
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let mut missing: Vec<&str> = Vec::new();
    for entry in raw.split('\0').filter(|e| !e.is_empty()) {
        match entry.strip_prefix(" D ") {
            Some(path) => missing.push(path),
            None => return Ok(false),
        }
    }
    if !missing.is_empty() {
        let mut args = vec!["checkout-index", "--"];
        args.extend(missing.iter().copied());
        if run_writing(target, &args).is_err() {
            return Ok(false);
        }
    }
    Ok(status(target).as_deref() == Some(""))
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
    // Every resume asks the one rule (review rounds 8 and 9), the target
    // there or not: a registration that carries this run's lock somewhere
    // other than a tree this run can finish, a moved HEAD or another `.git`
    // names only `--abandon`, and the record is kept while the lock is on.
    if resumed {
        let holds = git_holds(run);
        if let Owned::NotOurs(why) = ownership(run, &holds) {
            return Err(not_this_runs(run, Some(why)));
        }
        if !placed && std::fs::symlink_metadata(&target).is_ok() {
            // The worktree this run's add made, but holding changes or
            // files git did not write: not finished as this workspace.
            let why = (holds.registered && ours_at_target(run).is_some()).then(|| {
                format!(
                    "{} is the worktree this run's `git worktree add` made (it carries the \
                     run's lock), but it holds changes or files git did not write, so ckpt does \
                     not finish it as this workspace",
                    target.display()
                )
            });
            return Err(not_this_runs(run, why));
        }
    }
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
            // Nothing made: the record goes, unless a registration carries
            // this run's lock (then only `--abandon` lets go of it).
            let kept = std::fs::symlink_metadata(&target).is_ok() || !discard_unless_locked(run);
            return Err(fail(
                "ws/new-git-failed",
                format!(
                    "`git worktree add` failed: {}{}",
                    err.reason(),
                    if kept {
                        format!(
                            "; the workspace is recorded as `creating`: `ckpt ws new {} \
                             --abandon` lets go of it",
                            run.record.name
                        )
                    } else {
                        String::new()
                    }
                ),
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
        // Excluded from git before it exists, so a crash between the two
        // never leaves `?? .checkpoint-workspace` for `git add -A` (H159).
        crate::registry::exclude_marker_from_git(&target);
        crash_point("ws-new:excluded-unmarked");
        tree.durable_write(MARKER_FILE, &marker, PublishOptions::DURABLE)?;
    }
    // And on every finish (idempotent): a tree an older run marked before it
    // excluded is put right here.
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

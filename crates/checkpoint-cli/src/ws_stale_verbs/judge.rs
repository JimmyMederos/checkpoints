//! What a stale reclaim makes of one workspace.

use super::*;
use checkpoint_workspace::registry::{ReclaimInfo, PHASE_DELETING, PHASE_INTENT, STATE_RECLAIMING};

/// Share the resume criteria with the purge-only preview. A deadline
/// alone can refer to a live tree whose move was interrupted.
pub(super) fn interrupted_purge(record: &Record) -> Option<&ReclaimInfo> {
    record.reclaim.as_ref().filter(|info| {
        record.state == STATE_RECLAIMING
            && info.due_at.is_some()
            && ((info.phase == PHASE_DELETING && info.delete_started)
                || reclaim::purge_not_begun(info))
    })
}

/// Is there something at `path`? One that cannot be looked at is no answer.
fn there(path: &Path) -> std::io::Result<bool> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if matches!(err.kind(), NotFound | NotADirectory) => Ok(false),
        Err(err) => Err(err),
    }
}

pub(crate) fn judge(
    registry: &Registry,
    record: &Record,
    idle: Duration,
    released_only: bool,
    sudo_scan: bool,
    now: SystemTime,
) -> Judged {
    let mut judged = Judged {
        record: record.clone(),
        #[cfg(target_os = "linux")]
        pick: None,
        activity: None,
        idle_for: None,
        reasons: Vec::new(),
        sizes: None,
        plan_verdict: None,
        stage: None,
        ended_session: None,
        in_use: None,
    };
    // What is reclaimed is only reported, so nothing is asked of it.
    if !checkpoint_workspace::registry::is_history(&record.state) {
        if let Err(err) = registry.refuse_unless_ours(record) {
            let reason = if err.code == "ws/cannot-tell" {
                Reason::unknown
            } else {
                Reason::skip
            };
            judged.reasons.push(reason(err.code, err.message));
            return judged;
        }
    }
    if record.state == STATE_QUARANTINED || record.state == STATE_HELD {
        let info = record.reclaim.as_ref();
        let due_at = info.and_then(|i| i.due_at.clone()).unwrap_or_default();
        if record.state == STATE_HELD {
            judged.stage = Some("held");
            judged.reasons.push(Reason::skip(
                "ws/stale-held",
                format!(
                    "held in {}: {}; {} returns it",
                    info.map_or("", |i| i.trash_path.as_str()),
                    info.and_then(|i| i.note.as_deref())
                        .unwrap_or("no reason recorded"),
                    reclaim::move_back_command(registry.store(), reclaim::selector(record))
                ),
            ));
        } else {
            let due = due(&due_at, now);
            judged.stage = Some(if due { "due" } else { "quarantined" });
            judged.reasons.push(Reason::skip(
                "ws/quarantined",
                if due {
                    format!("quarantined, due since {due_at}: a purge compares it with its rescue and deletes it if unchanged")
                } else {
                    format!("quarantined until {due_at}")
                },
            ));
        }
        return judged;
    }
    if let Some(info) = interrupted_purge(record) {
        // Older versions recorded deleting before the last check (H116).
        // Until deletion actually starts, every check must run again.
        let (stage, message) = if info.delete_started {
            ("finish", "the purge matched the rescue and stopped during deletion. A store-wide purge can finish it")
        } else {
            (
                "due",
                "the purge stopped before deletion. A store-wide purge repeats every check",
            )
        };
        judged.stage = Some(stage);
        judged
            .reasons
            .push(Reason::skip("ws/quarantined", message.into()));
        return judged;
    }
    let stale_info = record.reclaim.as_ref().filter(|i| i.due_at.is_some());
    let interrupted =
        record.state == STATE_RECLAIMING && stale_info.is_some_and(|i| i.phase == PHASE_INTENT);
    let trash = stale_info.filter(|_| interrupted).map(|i| &i.trash_path);
    let in_trash = trash.map_or(Ok(false), |path| there(Path::new(path)));
    if let Err(err) = &in_trash {
        judged.reasons.push(Reason::unknown(
            "ws/cannot-tell",
            format!(
                "a stale reclaim of it stopped, and whether its tree is in the trash area at {} \
                 already could not be found out ({err})",
                trash.map_or("", String::as_str)
            ),
        ));
        return judged;
    }
    if in_trash.unwrap_or(false) {
        // Stopped after its move, before its quarantine was recorded: the
        // quarantine is finished (it looks for activity again after the move).
        judged.stage = Some("interrupted");
        judged.reasons.push(Reason::skip(
            "ws/quarantined",
            "a stale reclaim of it stopped before its quarantine was recorded; this run finishes the quarantine".to_string(),
        ));
        return judged;
    }
    // Stopped before its move, the tree still at its path: judged like any
    // ready workspace (idle, holders, ownership, release, the plan).
    if record.state != STATE_READY && !interrupted {
        judged.reasons.push(Reason::skip(
            "stale/not-ready",
            format!("it is {}, not ready", record.state),
        ));
        return judged;
    }
    if !liveness(record).is_ok() {
        judged.reasons.push(Reason::skip(
            "stale/not-present",
            "its tree is missing or its marker does not agree (see `ckpt ws list`)".to_string(),
        ));
        return judged;
    }
    // A `ws run` session: in session is in use; ended is released.
    if let Some(current) = &record.session {
        match session::session_state(current) {
            // Ended: a release, unless `--undo` said to keep it.
            ScopeState::Ended if !current.keep => {
                judged.ended_session = Some(current.unit.clone());
            }
            ScopeState::Ended => {}
            ScopeState::Running { processes } => judged.reasons.push(Reason::skip(
                "stale/in-session",
                format!(
                    "its `ws run` session is running ({})",
                    session::processes_in(processes, &current.unit)
                ),
            )),
            ScopeState::CannotTell(why) => judged.reasons.push(Reason::unknown(
                "stale/session-unknown",
                format!("whether its `ws run` session ended cannot be told: {why}"),
            )),
        }
    }
    let released = record.released_at.is_some() || judged.ended_session.is_some();
    if released_only && !released {
        judged.reasons.push(Reason::skip(
            "stale/not-released",
            format!(
                "it has not been released: {} approves it",
                reclaim::release_command(registry.store(), reclaim::selector(record))
            ),
        ));
    }
    let (seen, idle_for) = observe_activity(
        registry,
        Path::new(&record.path),
        idle,
        sudo_scan,
        now,
        &mut judged.reasons,
    );
    judged.idle_for = idle_for;
    judged.activity = Some(seen);
    // The existing reclaim checks: uncommitted and unpushed work, stashes,
    // nested repositories, mounts, what is saved and what is freed. A plan
    // writes nothing.
    match reclaim::plan(registry, record.clone(), &STALE_PLAN) {
        Ok(Plan::Fresh(plan)) => {
            judged.plan_verdict = Some(plan.verdict());
            let (saved_files, saved_bytes) = plan.saved_totals();
            if let Some(status) = &plan.status {
                let ignored = &status.classification.ignored;
                judged.sizes = Some((saved_files, saved_bytes, ignored.files, ignored.bytes));
            }
            if let Some(b) = reclaim::undisclosed_streams(registry.store(), &plan) {
                judged.reasons.push(Reason::skip(b.code, b.message));
            }
            judged.in_use = plan.blockers.iter().find_map(|b| b.in_use.clone());
            for blocker in &plan.blockers {
                // The plan's own text offers --keep-branch, which a stale
                // run does not take.
                let message = match (&plan.vcs, blocker.code) {
                    (VcsReclaim::Git(git), "ws/unpushed-commits") => format!(
                        "{} commit(s) on {} are not on any remote, and a stale reclaim never \
                         keeps a branch: push them, or reclaim it by hand with {}",
                        git.unpushed_head,
                        git.branch
                            .as_deref()
                            .map_or("its detached HEAD".to_string(), |b| format!("branch {b}")),
                        reclaim::keep_branch_command(registry.store(), reclaim::selector(record))
                    ),
                    _ => blocker.message.clone(),
                };
                judged.reasons.push(Reason {
                    code: blocker.code,
                    message,
                    cannot_tell: blocker.cannot_tell,
                });
            }
        }
        Ok(_) => judged.reasons.push(Reason::skip(
            "stale/not-ready",
            "a reclaim of it has already begun".to_string(),
        )),
        Err(err) => judged.reasons.push(Reason::unknown(err.code, err.message)),
    }
    on_windows::look_for_programs(&mut judged);
    // (c): everything but a release says it may go. `ws release` approves.
    if judged.reasons.len() == 1 && judged.reasons[0].code == "stale/not-released" {
        judged.stage = Some("approve");
    }
    judged
}

/// A worktree needs the same process, ownership and idle checks even
/// before an explicit handoff has given it a registry record.
#[cfg(target_os = "linux")]
pub(crate) fn activity_checks(
    registry: &Registry,
    tree: &Path,
    idle: Duration,
    sudo_scan: bool,
    now: SystemTime,
) -> (Activity, Vec<Reason>) {
    // Even a bind mount on the same device can lead out of the tree.
    use checkpoint_fs::mounts;
    let reason = match (mounts::is_mount_point(tree), mounts::nested_mounts(tree)) {
        (Err(e), _) | (_, Err(e)) => Reason::unknown("ws/cannot-tell", e.0),
        (Ok(true), _) => Reason::skip(
            "ws/tree-is-mount",
            "the worktree itself is a mount point".into(),
        ),
        (_, Ok(paths)) if !paths.is_empty() => Reason::skip(
            "ws/nested-mount",
            format!("mount inside the worktree at {:?}", paths[0]),
        ),
        _ => {
            let mut reasons = Vec::new();
            let (seen, _) = observe_activity(registry, tree, idle, sudo_scan, now, &mut reasons);
            return (seen, reasons);
        }
    };
    (Activity::default(), vec![reason])
}

fn observe_activity(
    registry: &Registry,
    tree: &Path,
    idle: Duration,
    sudo_scan: bool,
    now: SystemTime,
    reasons: &mut Vec<Reason>,
) -> (Activity, Option<Duration>) {
    let (seen, asked) = activity::observe(registry, tree, sudo_scan);
    let scan = match asked {
        _ if !sudo_scan => activity::SudoScan::Off,
        Ok(()) => activity::SudoScan::Ran,
        Err(why) => {
            reasons.push(Reason::unknown("stale/sudo-scan-failed", why));
            activity::SudoScan::Failed
        }
    };
    let now = on_windows::after_the_look(now);
    activity_reasons(&seen, now, idle, scan, reasons);
    let elapsed = seen.idle_for(now);
    (seen, elapsed)
}

fn activity_reasons(
    seen: &Activity,
    now: SystemTime,
    idle: Duration,
    scan: activity::SudoScan,
    reasons: &mut Vec<Reason>,
) {
    for holder in &seen.holders {
        let what = match holder.how {
            "cwd" => "works in",
            "root" => "has its root in",
            "fd" => "has open",
            _ => "has mapped",
        };
        reasons.push(Reason::skip(
            "stale/in-use",
            format!(
                "{} (pid {}) {what} {}",
                if holder.command.is_empty() {
                    "a process"
                } else {
                    &holder.command
                },
                holder.pid,
                holder.path
            ),
        ));
    }
    if !seen.process_scan && !cfg!(windows) {
        reasons.push(Reason::unknown(
            "stale/process-scan-unavailable",
            "the processes using it could not be listed (no /proc)".to_string(),
        ));
    }
    if !seen.unreadable_processes.is_empty() {
        reasons.push(Reason::unknown(
            "stale/process-unreadable",
            format!(
                "{} of your processes do not allow inspection, so whether they use this tree \
                 cannot be told ({}). {}",
                seen.unreadable_processes.len(),
                activity::name_processes(&seen.unreadable_processes),
                activity::uninspectable_advice(scan)
            ),
        ));
    }
    if seen.foreign_owned > 0 {
        let sample: Vec<String> = seen
            .foreign_sample
            .iter()
            .map(|(path, owner)| format!("{path} ({owner})"))
            .collect();
        reasons.push(Reason::skip(
            "stale/foreign-owned",
            format!(
                "{} entries are owned by another account: {}",
                seen.foreign_owned,
                sample.join(", ")
            ),
        ));
    }
    if seen.unreadable > 0 {
        reasons.push(Reason::unknown(
            "stale/unreadable",
            format!(
                "{} entries could not be looked at: {}",
                seen.unreadable,
                seen.unreadable_sample.join(", ")
            ),
        ));
    }
    if let Some(b) = activity::age_blocker(seen, idle, now) {
        reasons.push(Reason {
            code: b.code,
            message: b.message,
            cannot_tell: b.cannot_tell,
        });
    }
}

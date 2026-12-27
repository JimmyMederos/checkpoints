//! The stale reclaim's own steps (docs/HAZARDS.md, "Agent-box reclaim"):
//! quarantine, hold, purge, and the way back (`--move-back`).
//!
//! Nobody watches one, so on Windows it asks more than a named reclaim, and
//! moves nothing on an answer that is not certain: the tree's age by the
//! volume's change journal again right before the move, and once more after it
//! for everything below the top folder (whose change time the move itself
//! changes); every program that uses the tree, not only those that would stop
//! a delete; and no named data stream, which no plan was read for.

use super::super::Blocker;
use super::*;

impl Run<'_> {
    /// The last look before the intent is written, with the tree in its place
    /// (Windows; elsewhere nothing). A program may have begun to use it while
    /// it was saved, and what a stale run judged may be minutes old.
    pub(super) fn ready_to_move(&self, tree: &Path) -> Result<(), CheckpointError> {
        let blocker = tree_checks::still_free(tree)
            .or_else(|| self.stale.as_ref().and_then(|_| no_wait_left()))
            .or_else(|| self.still_idle(tree, false));
        match blocker {
            None => Ok(()),
            Some(blocker) => {
                Err(blocker.refuse("The tree was left in place and nothing was deleted"))
            }
        }
    }

    /// What a stale run judged by, asked again: how long the tree was idle.
    /// `moved`: it is in the trash, and its top folder is not asked.
    #[cfg(windows)]
    fn still_idle(&self, tree: &Path, moved: bool) -> Option<Blocker> {
        use crate::activity::{self, windows::Part};
        let stale = self.stale.as_ref()?;
        let part = if moved {
            Part::BelowTheTop
        } else {
            Part::Whole
        };
        let seen = activity::windows::observe(self.registry, tree, part);
        if let Some(first) = seen.unreadable_sample.first() {
            return Some(Blocker::cannot_tell(
                "ws/cannot-tell",
                format!(
                    "{} entries could not be asked when they changed: {first}",
                    seen.unreadable
                ),
            ));
        }
        let now = std::time::SystemTime::now();
        let blocker = activity::age_blocker(&seen, stale.idle, now)?;
        Some(if blocker.cannot_tell {
            Blocker::cannot_tell("ws/cannot-tell", blocker.message)
        } else {
            let why = format!("it is not idle any more: {}", blocker.message);
            Blocker::verdict("ws/stale-changed", why)
        })
    }

    #[cfg(not(windows))]
    fn still_idle(&self, _tree: &Path, _moved: bool) -> Option<Blocker> {
        None
    }

    /// Windows: what to run when a stale operation stopped before its delete.
    /// An ordinary `ws reclaim` does not go on with one.
    pub(super) fn stale_retry(&self) -> Option<String> {
        if !cfg!(windows) {
            return None;
        }
        let info = self.current().reclaim;
        let stale = self.stale.is_some() || info.as_ref().is_some_and(|i| i.due_at.is_some());
        (stale && info.is_none_or(|info| !info.delete_started)).then(|| {
            format!(
                "{} goes on with it (every check repeated), and {} returns the tree",
                advice::sweep_command(&self.store),
                advice::move_back_command(&self.store, advice::selector(&self.record))
            )
        })
    }

    /// The record could not be put back to ready: what to run.
    pub(super) fn not_reset(&self) -> String {
        format!(
            "; its record could not be reset. {}",
            self.stale_retry().unwrap_or_else(|| {
                "Retry ws reclaim with --yes and the original absolute --store".to_string()
            })
        )
    }

    /// The command that gives up on the tree in `trash` and puts it back,
    /// between backticks.
    pub(super) fn way_back(&self, trash: &str) -> String {
        if self.stale_retry().is_some() {
            return advice::move_back_command(&self.store, advice::selector(&self.record));
        }
        advice::code(&advice::move_back(trash, &self.record.path))
    }

    /// Windows: something is in the way of the purge that may be gone by
    /// itself (a virus scanner, a look that got no answer). The record stays
    /// `purging`, which the next stale run purges again with every check.
    pub(super) fn purge_later(&self, blocker: &Blocker) -> CheckpointError {
        blocker.refuse(
            "It stays in the trash area, whole, and the next stale reclaim looks at it again",
        )
    }

    /// Steps 2-4 of a stale reclaim, with the tree just moved into the trash
    /// area: prove it against the rescue, look for anything still using it
    /// (moving it back if something is), free its ignored output, and record
    /// it quarantined until `due_at`.
    pub(super) fn quarantine(
        mut self,
        trash: Trash,
        recorded_tip: String,
    ) -> Result<ReclaimReport, CheckpointError> {
        let stale = self.stale.clone().unwrap_or(StaleOptions {
            grace: std::time::Duration::from_secs(24 * 60 * 60),
            sudo_scan: false,
            released_only: false,
            idle: std::time::Duration::from_secs(24 * 60 * 60),
        });
        pause_point("ws-reclaim:moved-before-second-look");
        self.recheck_history(&trash)?;
        let settled = self.settle(&trash, false, &recorded_tip)?;
        if settled.tip != recorded_tip {
            // Written to between the rescue and the move: that is activity.
            // The delta rescue keeps what was written; the tree goes back.
            return Err(self.undo_rename_as(
                &trash,
                "the tree changed while it was being moved into quarantine (the change is saved \
                 on the rescue head)",
                "ws/stale-changed",
            ));
        }
        // A custom rule may match an output directory created after the
        // initial plan. Only the final walk decides what could be removed.
        if self.clean_only && settled.known.has_ignored_roots() {
            return Err(self.undo_rename_as(
                &trash,
                "excluded output appeared while the tree was moving into quarantine",
                "ws/stale-changed",
            ));
        }
        // Step 3: look again, now that no new process can open the tree by
        // its old path. (Its change time is not looked at: the move itself
        // changed it.)
        if let Some(b) = crate::activity::stale_blocker(&trash.path, stale.sudo_scan) {
            return Err(b.attach(self.undo_rename_as(&trash, &b.why, b.code)));
        }
        // An earlier run may have begun to free the ignored output, which is a
        // change to the tree; what it proved before that still holds.
        let freeing_began = || {
            self.current().reclaim.is_some_and(|info| {
                info.freeing_started || info.streams.is_some_and(|streams| streams.deleting)
            })
        };
        if cfg!(windows) && !freeing_began() {
            if let Some(b) = self.still_idle(&trash.path, true) {
                return Err(self.undo_rename_as(&trash, &b.message, b.code));
            }
        }
        // Windows: what a delete would refuse or stop at, and any named data
        // stream.
        self.look_before_delete(&trash, false, &settled.known)?;
        self.streams_deleting()?;
        crash_point("ws-reclaim:quarantine-freeing-nothing-freed");
        // Step 4: free only what the policy designates disposable.
        self.freeing_begins()?;
        let tree = trash.take_tree()?;
        let mut freed = Removed::default();
        let freeing = remove_known_gated(
            &tree,
            &settled.known.ignored_only(),
            &mut |n| {
                if n == 1 {
                    crash_point("ws-reclaim:quarantine-mid-free");
                }
            },
            &mut || Ok(()),
            &mut freed,
        );
        drop(tree);
        if let Err(err) = freeing {
            self.streams_deleted(freed.with_streams);
            return Err(self.hold(&format!(
                "freeing its ignored output stopped ({}); the rest of the tree is untouched",
                err.message
            )));
        }
        crash_point("ws-reclaim:quarantine-freed-record-unwritten");
        let tip = settled.tip;
        let quarantined_totals = manifest_totals(&self.store, &tip);
        let now = now_iso();
        let (record, ()) = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                match r.reclaim.as_mut() {
                    Some(info)
                        if info.op == self.op
                            && r.state == STATE_RECLAIMING
                            && info.phase == PHASE_INTENT =>
                    {
                        info.phase = PHASE_QUARANTINED.to_string();
                        info.record_rescue_tip(&tip, true, quarantined_totals);
                        info.bytes_freed = Some(freed.bytes);
                        // What the purge deletes is added to it at the end.
                        if let Some(streams) = info.streams.as_mut() {
                            streams.end(Some(freed.with_streams));
                        }
                        r.state = STATE_QUARANTINED.to_string();
                        r.session = None;
                        r.last_seen_at = now.clone();
                        Ok(())
                    }
                    _ => Err(refusal(
                        "ws/busy",
                        "the reclaim record changed under this run",
                        JsonObject::new(),
                    )),
                }
            })?;
        Ok(ReclaimReport {
            rescue_head: self.head.clone(),
            rescue_checkpoint: Some(tip),
            bytes_freed: freed.bytes,
            record,
            already_reclaimed: false,
            resumed: false,
            wrote_checkpoint: self.wrote_checkpoint,
            delta_rescues: self.delta_rescues,
            objects_verified: self.objects_verified,
            bytes_verified: self.bytes_verified,
        })
    }

    /// Something stops a purge before its delete. A change, or a history that
    /// refuses, holds the tree in quarantine, where `--move-back` returns it.
    /// So does a check that could not be completed, but on Windows, where that
    /// may be over by itself: there the next stale run makes it again.
    pub(super) fn stop_purge(&self, why: &str, code: &'static str) -> CheckpointError {
        let blocker = Blocker::from_code(code, why);
        if cfg!(windows) && blocker.cannot_tell {
            return self.purge_later(&blocker);
        }
        self.hold(why)
    }

    /// Keep the tree where it is in the trash area and mark the workspace
    /// held: nothing deletes it, `--move-back` returns it. The record may be
    /// waited for when nothing else may any more.
    pub(super) fn hold(&self, why: &str) -> CheckpointError {
        wait_limit::with_reserve(|| self.hold_now(why))
    }

    fn hold_now(&self, why: &str) -> CheckpointError {
        let op = self.op.clone();
        let note = why.to_string();
        let written = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                let holdable = r.state == STATE_RECLAIMING || r.state == STATE_QUARANTINED;
                if let Some(info) = r
                    .reclaim
                    .as_mut()
                    .filter(|i| i.op == op && holdable && !i.delete_started)
                {
                    info.phase = PHASE_HELD.to_string();
                    info.add_note(&note);
                    r.state = STATE_HELD.to_string();
                }
                Ok(())
            });
        let trash = self
            .current()
            .reclaim
            .as_ref()
            .map_or(String::new(), |i| i.trash_path.clone());
        refusal(
            "ws/stale-held",
            format!(
                "{why}. {} is held at {trash}: nothing will delete it; {} returns it{}",
                self.record.name,
                advice::move_back_command(&self.store, advice::selector(&self.record)),
                if written.is_ok() {
                    ""
                } else {
                    " (its record could not be updated)"
                }
            ),
            JsonObject::from([(
                "workspace_id",
                JsonValue::from(self.record.workspace_id.as_str()),
            )]),
        )
    }
}

/// Windows: this command has waited for other programs as long as it may. A
/// stale run moves a tree back by itself when something uses it, and a delete
/// that meets a program waits for it; neither is begun without the time for it.
pub fn no_wait_left() -> Option<Blocker> {
    wait_limit::next_wait().is_zero().then(|| {
        Blocker::cannot_tell(
            "ws/cannot-tell",
            "this command has already waited as long as it may for programs that do not let go \
             of other workspaces, so it begins no move or delete that could have to wait; run it \
             again for this one",
        )
    })
}

/// Run a stale reclaim: quarantine a fresh candidate, or finish the
/// quarantine of one a crashed run began. Never deletes project data.
pub fn quarantine(
    registry: &Registry,
    ident: &StoreIdentity,
    plan: Plan,
    stale: &StaleOptions,
) -> Result<ReclaimReport, CheckpointError> {
    start(registry, ident, plan, stale, false)
}

/// Start a new quarantine without any permission to free ignored output.
pub fn quarantine_clean(
    registry: &Registry,
    ident: &StoreIdentity,
    plan: Plan,
    stale: &StaleOptions,
) -> Result<ReclaimReport, CheckpointError> {
    if !matches!(&plan, Plan::Fresh(p) if !p.resumed_in_place && p.status.as_ref().is_some_and(|s| s.classification.ignored_roots.is_empty()))
    {
        return Err(refusal(
            "ws/stale-changed",
            "expected a fresh worktree with no excluded output",
            JsonObject::new(),
        ));
    }
    start(registry, ident, plan, stale, true)
}

fn start(
    registry: &Registry,
    ident: &StoreIdentity,
    plan: Plan,
    stale: &StaleOptions,
    clean_only: bool,
) -> Result<ReclaimReport, CheckpointError> {
    match plan {
        Plan::Fresh(plan) => {
            if let Some(blocker) = plan.blockers.first() {
                return Err(refusal(
                    blocker.code,
                    blocker.message.clone(),
                    JsonObject::new(),
                ));
            }
            if let Some(blocker) = undisclosed_streams(registry.store(), &plan) {
                return Err(blocker.refuse("Nothing was changed"));
            }
            registry.gate(&[&plan.record.workspace_id])?;
            let mut run = Run::new(registry, ident, &plan.record, &plan.op);
            run.stale = Some(stale.clone());
            run.clean_only = clean_only;
            run.fresh(&plan)
        }
        Plan::Resume(resume)
            if resume
                .record
                .reclaim
                .as_ref()
                .is_some_and(|i| i.due_at.is_some() && i.phase == PHASE_INTENT) =>
        {
            registry.gate(&[&resume.record.workspace_id])?;
            let op = resume
                .record
                .reclaim
                .as_ref()
                .map(|i| i.op.clone())
                .unwrap_or_default();
            let mut run = Run::new(registry, ident, &resume.record, &op);
            run.stale = Some(stale.clone());
            run.resume(&resume)
        }
        _ => Err(refusal(
            "ws/not-ready",
            "only a ready workspace, or one whose quarantine was interrupted, can be quarantined",
            JsonObject::new(),
        )),
    }
}

/// Windows: a stale reclaim takes no tree with named data streams. No checkpoint
/// holds them, and nobody reads the plan that would tell of them before they go.
pub fn undisclosed_streams(store: &Path, plan: &ReclaimPlan) -> Option<Blocker> {
    let found = plan.named_streams.as_ref()?.sentence()?;
    let look = advice::named_command(store, advice::selector(&plan.record), "--dry-run");
    Some(Blocker::verdict(
        "ws/named-streams",
        format!(
            "{found}. A stale reclaim deletes no such tree, because nobody would be told first: \
             look at them, copy what you need, and take the workspace by its name ({look}, \
             then --yes)"
        ),
    ))
}

/// Finish a purge whose delete had begun, for a stale run. As [`execute`] of
/// the plan, but nobody reads what it says, so a named data stream that
/// appeared since is never taken as told (Windows).
pub fn finish_purge(
    registry: &Registry,
    ident: &StoreIdentity,
    plan: Plan,
) -> Result<ReclaimReport, CheckpointError> {
    let Plan::Resume(plan) = plan else {
        return execute(registry, ident, plan);
    };
    registry.gate(&[&plan.record.workspace_id])?;
    let op = plan.record.reclaim.as_ref().map(|i| i.op.clone());
    let mut run = Run::new(registry, ident, &plan.record, &op.unwrap_or_default());
    run.unattended = true;
    run.resume(&plan)
}

/// Steps 5-6 of a stale reclaim, for a quarantined workspace whose
/// `due_at` has passed: look for activity again, compare every remaining
/// file's CONTENT with the rescue, and delete only a tree that matches
/// exactly. Something using it, a difference, or a tree that cannot be shown
/// to be the one quarantined holds it (`ws/stale-held`); a look that cannot
/// be completed leaves it quarantined (`ws/cannot-tell`).
pub fn purge(
    registry: &Registry,
    ident: &StoreIdentity,
    record: Record,
    stale: &StaleOptions,
) -> Result<ReclaimReport, CheckpointError> {
    let crashed_purge =
        record.state == STATE_RECLAIMING && record.reclaim.as_ref().is_some_and(purge_not_begun);
    if record.state != STATE_QUARANTINED && !crashed_purge {
        return Err(refusal(
            "ws/not-quarantined",
            format!("{} is {}, not quarantined", record.name, record.state),
            JsonObject::new(),
        ));
    }
    let Some(info) = record.reclaim.clone() else {
        return Err(refusal(
            "ws/reclaim-record-damaged",
            format!(
                "{} is quarantined but its record names no operation",
                record.name
            ),
            JsonObject::new(),
        ));
    };
    registry.gate(&[&record.workspace_id])?;
    let due = info
        .due_at
        .as_deref()
        .and_then(checkpoint_format::parse_iso_ms_utc);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    match due {
        Some(due) if due <= now_ms => {}
        _ => return Err(quarantine_pending(registry.store(), &record)),
    }
    let mut run = Run::new(registry, ident, &record, &info.op);
    run.stale = Some(stale.clone());
    // No trash area: what was in it is at its path again, after a `--move-back`
    // that stopped before its record, or is gone. `--move-back` finds out.
    let Some(trash) = run.reopen_trash(&record, &info)? else {
        return Err(run.hold(&format!(
            "its quarantined tree is not at {}",
            info.trash_path
        )));
    };
    let in_trash = match trash.root.open_child_root(&trash.op) {
        Ok(dir) => dir,
        Err(err) => {
            return Err(run.hold(&format!(
                "its quarantined tree at {} could not be opened ({})",
                trash.path.display(),
                err.message
            )))
        }
    };
    if info.dir_identity.as_deref() != Some(identity_text(in_trash.identity()).as_str()) {
        return Err(run.hold(&format!(
            "{} is not the directory that was quarantined (its identity changed)",
            trash.path.display()
        )));
    }
    run.identity = Some(in_trash.identity());
    super::super::refuse_restore_in(registry, &trash.path, |b| {
        refusal(
            b.code,
            format!("{} It stays quarantined.", b.message),
            JsonObject::new(),
        )
    })?;
    if let Some(b) = crate::activity::stale_blocker(&trash.path, stale.sudo_scan) {
        if b.passing {
            return Err(b.attach(refusal(
                b.code,
                format!("{}; it stays quarantined", b.why),
                JsonObject::new(),
            )));
        }
        return Err(b.attach(run.hold(&b.why)));
    }
    let tip = info.rescue_checkpoint.clone().unwrap_or_default();
    let policy = run.trash_policy(&trash.path, None)?;
    run.policy = Some(policy.clone());
    let check = check_tree(&run.store, &trash.path, &run.head, run.identity, &policy)?;
    match &check.saved {
        Saved::Saved { checkpoint, .. } if *checkpoint == tip => {}
        Saved::CannotTell { reason } => {
            return Err(refusal(
                "ws/cannot-tell",
                format!("its quarantined tree could not be compared with its rescue ({reason}); it stays quarantined"),
                JsonObject::new(),
            ));
        }
        Saved::Unsaved(unsaved) => {
            return Err(run.hold(&format!(
                "it no longer matches its rescue ({} added, {} changed, {} removed: {})",
                unsaved.added,
                unsaved.modified,
                unsaved.removed,
                unsaved
                    .sample
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        other => {
            return Err(run.hold(&format!(
                "its rescue head no longer holds the quarantined checkpoint ({other:?})"
            )));
        }
    }
    // Matches: from here on it is an ordinary reclaim finishing in the trash
    // (history re-checked, proven, stamped, last look, delete). A change in
    // the instant since the comparison is the accepted H108 window.
    let now = now_iso();
    let (updated, ()) = registry.update("ws-reclaim", &record.workspace_id, |r| {
        registry.refuse_unless_ours(r)?;
        match r.reclaim.as_mut() {
            Some(i)
                if i.op == info.op
                    && (r.state == STATE_QUARANTINED
                        || (r.state == STATE_RECLAIMING && purge_not_begun(i))) =>
            {
                i.phase = PHASE_PURGING.to_string();
                r.state = STATE_RECLAIMING.to_string();
                r.last_seen_at = now.clone();
                Ok(())
            }
            _ => Err(refusal(
                "ws/busy",
                "the record changed while the purge was checking it",
                JsonObject::new(),
            )),
        }
    })?;
    run.record = updated;
    run.purging = true;
    let mut report = run.in_trash(trash, in_trash, PHASE_PURGING, tip)?;
    report.resumed = true;
    Ok(report)
}

/// A stale purge that stopped before its delete began: `purging`, or the
/// `deleting` an older binary recorded before its last look, with
/// `delete_started` still false. It is purged again with every check, or
/// moved back; never finished as an ordinary reclaim (H116).
pub fn purge_not_begun(info: &ReclaimInfo) -> bool {
    info.due_at.is_some()
        && !info.delete_started
        && (info.phase == PHASE_PURGING || info.phase == PHASE_DELETING)
}

/// What [`move_back`] did.
#[derive(Debug, Clone)]
pub struct MovedBack {
    pub record: Record,
    /// What the user must know besides (Windows).
    pub note: Option<String>,
}

/// Windows: why the tree in the trash cannot go back to its path right now.
fn cannot_go_back(trash: &Trash, record: &Record) -> Option<CheckpointError> {
    if !cfg!(windows) {
        return None;
    }
    let why = match trash.parent.metadata(&trash.name) {
        Ok(None) => return None,
        Ok(Some(_)) => "there is something at that path now; move it away first".to_string(),
        Err(err) => format!("that path could not be looked at: {}", err.message),
    };
    Some(refusal(
        "ws/move-back-failed",
        format!(
            "could not move {} back to {}: {why}. Nothing was changed",
            trash.path.display(),
            record.path
        ),
        JsonObject::new(),
    ))
}

/// `Ok` when the tree that `record` was quarantined with is at its path. A
/// folder's number is given again to another folder once it is free, so the
/// number alone does not tell: the path must be the recorded one, with no link
/// on the way or at its end, and the folder there must hold the workspace's
/// marker. Nor may a restore into it be unfinished.
fn back_at_its_path(
    registry: &Registry,
    record: &Record,
    info: &ReclaimInfo,
) -> Result<(), CheckpointError> {
    let path = Path::new(&record.path);
    let refuse = |why: String| {
        refusal(
            "ws/move-back-failed",
            format!(
                "{} is not in the trash area, and {why}. Nothing was changed",
                record.name
            ),
            JsonObject::new(),
        )
    };
    let unread = |err: CheckpointError| {
        refuse(format!(
            "its tree could not be found at {} ({})",
            record.path, err.message
        ))
    };
    let resolved = canonical_tree(path).map_err(unread)?;
    if !checkpoint_fs::ntfs::same_path(&resolved, path) {
        return Err(refuse(format!(
            "{} leads to {}, which is not the tree that was quarantined",
            record.path,
            resolved.display()
        )));
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Err(refuse(format!("{} has no parent", record.path)));
    };
    let here = PlatformRootedDir::open(parent)
        .and_then(|parent| parent.open_child_root(name))
        .map_err(unread)?;
    if info.dir_identity.as_deref() != Some(identity_text(here.identity()).as_str())
        || !marker_agrees(&here, record)
    {
        return Err(refuse(format!(
            "{} is not the tree that was quarantined",
            record.path
        )));
    }
    super::super::refuse_restore_in(registry, path, |b| {
        refusal(b.code, b.message, JsonObject::new())
    })
}

/// Return a quarantined or held tree to its own path, as a ready workspace.
/// Its ignored output, freed when it was quarantined, does not come back.
pub fn move_back(registry: &Registry, record: Record) -> Result<MovedBack, CheckpointError> {
    registry.gate(&[&record.workspace_id])?;
    let interrupted = record.state == STATE_RECLAIMING
        && record
            .reclaim
            .as_ref()
            .is_some_and(|i| i.due_at.is_some() && (i.phase == PHASE_INTENT || purge_not_begun(i)));
    if record.state != STATE_QUARANTINED && record.state != STATE_HELD && !interrupted {
        return Err(refusal(
            "ws/not-quarantined",
            format!(
                "{} is {}: only a quarantined or held workspace can be moved back",
                record.name, record.state
            ),
            JsonObject::new(),
        ));
    }
    let Some(info) = record.reclaim.clone() else {
        return Err(refusal(
            "ws/reclaim-record-damaged",
            format!("{} names no reclaim operation", record.name),
            JsonObject::new(),
        ));
    };
    // The identity is only used to save; moving back saves nothing.
    let ident = StoreIdentity {
        project_id: String::new(),
        root_id: String::new(),
    };
    let run = Run::new(registry, &ident, &record, &info.op);
    let trash = match run.reopen_trash(&record, &info)? {
        Some(trash) if trash.root.metadata(&trash.op)?.is_some() => Some(trash),
        _ => None,
    };
    if let Some(trash) = trash {
        let in_trash = trash.root.open_child_root(&trash.op)?;
        if info.dir_identity.as_deref() != Some(identity_text(in_trash.identity()).as_str()) {
            return Err(refusal(
                "ws/trash-mismatch",
                format!(
                    "{} is not the directory that was quarantined; it was not moved",
                    trash.path.display()
                ),
                JsonObject::new(),
            ));
        }
        super::super::refuse_restore_in(registry, &trash.path, |b| {
            refusal(b.code, b.message, JsonObject::new())
        })?;
        // Nothing of ckpt's is open in the tree while Windows moves it.
        drop(in_trash);
        if let Some(refused) = cannot_go_back(&trash, &record) {
            return Err(refused);
        }
        pause_point("ws-reclaim:move-back-before-rename");
        tree_checks::rename(&trash.parent, &trash.rel(), &trash.name).map_err(|err| {
            match tree_checks::who_stopped_the_rename(&trash.path) {
                Some(blocker) => {
                    blocker.refuse("The tree stays in the trash area, whole; nothing was changed")
                }
                None => refusal(
                    "ws/move-back-failed",
                    format!(
                        "could not move {} back to {}: {} (is something at that path now?)",
                        trash.path.display(),
                        record.path,
                        err.message
                    ),
                    JsonObject::new(),
                ),
            }
        })?;
        crash_point("ws-reclaim:moved-back-record-unwritten");
    } else {
        // A stale reclaim interrupted before its move, or a `--move-back` that
        // stopped after it: nothing is left to do but the record.
        back_at_its_path(registry, &record, &info)?;
    }
    called_back(registry, &record, &info)
}

/// The record of a tree that is at its path again: ready, and its Git
/// registration unlocked.
///
/// The record may wait when nothing else may any more; the lock may not use
/// that time up, so it is first removed without it (a program on Windows may
/// have the lock's file open and never answer). Not the other way round: a run
/// killed between the two would leave a ready workspace that Git calls locked.
pub(super) fn called_back(
    registry: &Registry,
    record: &Record,
    info: &ReclaimInfo,
) -> Result<MovedBack, CheckpointError> {
    let unlock = || {
        let cleanup = info.vcs_cleanup.as_ref();
        cleanup.is_some_and(|cleanup| {
            super::super::cleanup::quarantine_unlock(cleanup, &record.workspace_id, &info.op)
        })
    };
    let had_time = !wait_limit::next_wait().is_zero();
    let mut left = unlock();
    wait_limit::with_reserve(|| {
        let record = called_back_record(registry, record, info)?;
        if left && !had_time {
            left = unlock();
        }
        let note = info.vcs_cleanup.as_ref().filter(|_| left);
        Ok(MovedBack {
            record,
            note: note.and_then(lock_left),
        })
    })
}

fn called_back_record(
    registry: &Registry,
    record: &Record,
    info: &ReclaimInfo,
) -> Result<Record, CheckpointError> {
    let now = now_iso();
    let (record, ()) = registry.update("ws-reclaim", &record.workspace_id, |r| {
        let ours = |i: &ReclaimInfo| i.op == info.op && !i.delete_started;
        if r.reclaim.as_ref().is_some_and(ours) {
            r.state = STATE_READY.to_string();
            r.reclaim = None;
            // Taken back: no longer released, or a later run would take it
            // again as soon as it is idle.
            r.released_at = None;
            r.last_seen_at = now.clone();
        }
        Ok(())
    })?;
    Ok(record)
}

/// Windows: the lock of the quarantine could not be removed, because a program
/// has it open. Git refuses to remove or prune the worktree while it is there.
fn lock_left(cleanup: &VcsCleanup) -> Option<String> {
    let admin = Path::new(&cleanup.admin_dir);
    if !cfg!(windows) {
        return None;
    }
    let dotgit = Path::new(&cleanup.gitdir_expect);
    let tree = dotgit.parent().unwrap_or(dotgit).to_string_lossy();
    Some(format!(
        "its Git worktree is still locked: {} could not be removed, most likely because a \
         program has it open. `git -C {} worktree unlock .` unlocks it",
        admin.join("locked").display(),
        advice::quoted(&tree)
    ))
}

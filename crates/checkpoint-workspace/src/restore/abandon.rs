//! Letting go of a restore: what a run that failed does by itself, and what
//! `ws restore --abandon` does with one that was stopped.

use super::*;
use crate::register::engine::keep_public_mark;
use crate::register::evidence::may_have_been_public;

/// The history state a restore of `record` came from, and goes back to when
/// it is let go of: `recycled` when the rescue it restores is the one a
/// recycle recorded (its `reclaim.op` is the recycle's), else `reclaimed`.
pub(crate) fn history_state(record: &Record) -> &'static str {
    match (&record.recycle, &record.reclaim) {
        (Some(recycle), Some(info))
            if (recycle.phase == crate::registry::RECYCLE_DONE
                || recycle.phase == crate::registry::RECYCLE_ABANDONED)
                && recycle.op == info.op =>
        {
            crate::registry::STATE_RECYCLED
        }
        _ => STATE_RECLAIMED,
    }
}

/// A kept container that may hold a tree that was public keeps that history in
/// itself before the phase that said so is overwritten (finding 3). One that
/// cannot be given the mark, because it is not ckpt's any more or may not be
/// written in, is no longer named by the record: no later run takes it for a
/// container to remove. `target`: where the operation's tree went. A container
/// of an attempt that went somewhere else never held it, and is left alone.
pub(super) fn mark_public(staging: &mut Vec<String>, target: &str) -> Result<(), CheckpointError> {
    let mut marked = Vec::new();
    for path in staging.drain(..) {
        let keep = !attach::is_for(&path, target)
            || match keep_public_mark(Path::new(&path)) {
                Err(err) if cfg!(unix) && ["EACCES", "EPERM"].contains(&err.code) => false,
                answer => answer?,
            };
        if keep {
            marked.push(path);
        }
    }
    *staging = marked;
    Ok(())
}

/// Put a `restoring` record back to `reclaimed` (only while it is still the
/// operation `op`, when one is named) with its rescue stamped again FIRST:
/// a crash between the two leaves a `restoring` record with a stamped
/// rescue, which ages like any rescue and which the next run handles, never
/// a reclaimed one whose rescue silently stopped ageing (review F10). The
/// record as it is then; `None`: there is none any more.
pub(super) fn let_go(
    registry: &Registry,
    id: &str,
    op: Option<&str>,
    note: &str,
) -> Result<Option<Record>, CheckpointError> {
    let now = || let_go_now(registry, id, op, note);
    with_reserve(|| registry.with_store_lock("ws-restore", now))
}

fn let_go_now(
    registry: &Registry,
    id: &str,
    op: Option<&str>,
    note: &str,
) -> Result<Option<Record>, CheckpointError> {
    let mut records = registry.list()?.records.into_iter();
    let Some(mut record) = records.find(|r| r.workspace_id == id) else {
        return Ok(None);
    };
    if record.state != STATE_RESTORING
        || op.is_some_and(|op| record.restore.as_ref().is_none_or(|r| r.op != op))
    {
        return Ok(Some(record));
    }
    registry.settle_owner(&mut record)?;
    if let Some(head) = &record.rescue_head {
        let publisher = Publisher::open(registry.store())?;
        let heads = HeadStore::new(&publisher);
        if heads.exists(head)? {
            heads.stamp_workspace_rescue(head, id)?;
        }
    }
    if let Some(info) = record.restore.as_mut() {
        if may_have_been_public(&info.phase, false) {
            mark_public(&mut info.staging, &info.target)?;
        }
        info.phase = RESTORE_ABANDONED.to_string();
        for list in [&mut info.staging, &mut info.staging_left] {
            list.retain(|p| !crate::staging::gone(Path::new(p)));
        }
        info.note = Some(note.to_string());
    }
    record.state = history_state(&record).to_string();
    record.last_seen_at = now_iso();
    registry.write_locked(&record)?;
    Ok(Some(record))
}

/// What [`abandon`] did, and what it left.
#[derive(Debug, Clone)]
pub struct Abandoned {
    pub record: Record,
    /// What was finished, kept and left, in words.
    pub notes: Vec<String>,
    /// Containers that are ckpt's alone, for the owner to remove.
    pub leftovers: Vec<String>,
    /// Containers, or what took their place, that can be the owner's: where,
    /// and why no command removes them.
    pub kept: Vec<(String, String)>,
}

impl Abandoned {
    /// The `ws restore --abandon --json` document (schema 1).
    ///
    /// ```text
    /// { "schema": 1, "action": "abandoned",
    ///   "workspace": { <the record without marker_nonce> },
    ///   "notes": [..], "kept": ["<path>"..], "leftovers": ["<path>"..] }
    /// ```
    pub fn to_json(&self) -> JsonValue {
        let why = self.kept.iter().map(|(_, why)| why.clone());
        let notes: Vec<String> = self.notes.iter().cloned().chain(why).collect();
        let kept: Vec<String> = self.kept.iter().map(|(path, _)| path.clone()).collect();
        JsonValue::Object(JsonObject::from([
            ("schema", JsonValue::Int(RESTORE_SCHEMA)),
            ("action", JsonValue::from("abandoned")),
            ("workspace", JsonValue::Object(public_record(&self.record))),
            ("notes", strings(&notes)),
            ("kept", strings(&kept)),
            ("leftovers", strings(&self.leftovers)),
        ]))
    }
}

/// `ckpt ws restore <ws> --abandon`: let go of a restore that stopped and
/// will not be finished, or of a `restoring` record that lost its operation
/// (an older ckpt rewrote it). Deletes nothing: the record goes back to
/// `reclaimed` and its rescue is stamped again (retention ages it from now);
/// staging an attempt left is named for the owner to remove. Refused while
/// the tree an earlier run placed stands at the target: that restore is
/// finished with `--yes` instead. The caller holds the restore lock.
pub fn abandon(registry: &Registry, record: &Record) -> Result<Abandoned, CheckpointError> {
    if let Some((code, why)) = advice::elsewhere_only(registry.store(), record) {
        return Err(fail(code, why, record));
    }
    if record.state != STATE_RESTORING {
        return Err(fail(
            "ws/not-restoring",
            format!(
                "{} is {}, not being restored; there is nothing to abandon",
                record.name, record.state
            ),
            record,
        ));
    }
    registry.gate(&[&record.workspace_id])?;
    let mut notes = Vec::new();
    let (mut leftovers, mut kept) = (Vec::new(), Vec::new());
    if let Some(op) = record.restore.as_ref().filter(|op| op.in_progress()) {
        attach::check_staging_paths(record, op)?;
        let placed = match is_placed(Path::new(&op.target), &record.workspace_id, op) {
            // It can be let go of all the same: nothing at the target is
            // touched (with a registration, `abandon_attached` says it).
            Err(err) if cfg!(not(windows)) => {
                if op.register.is_none() {
                    notes.push(attach::unread_target(&err));
                }
                false
            }
            answer => answer?,
        };
        if op.register.is_none() && placed {
            return Err(fail(
                "ws/restore-placed",
                format!(
                    "the restored tree of {} already stands at {}; finish the restore with {} \
                     instead",
                    record.name,
                    op.target,
                    advice::restore_command(registry.store(), record, &["--yes"])
                ),
                record,
            ));
        }
        // Before a lock is released or a tree moved: what cannot be written
        // stops the command while everything is as it was.
        let once_public = may_have_been_public(&op.phase, false);
        if once_public {
            mark_public(&mut op.staging.clone(), &op.target)?;
        }
        if op.register.is_some() {
            // A registration this restore was publishing: the state table
            // (design section 4, R3.1), never deleting a tree that may have
            // been public.
            notes = attach::abandon_attached(registry.store(), record, op)?;
        }
        for path in op.staging.iter().chain(&op.staging_left) {
            let this_one = op.staging.contains(path) && attach::is_for(path, &op.target);
            match look(Path::new(path), once_public && this_one) {
                Left::Gone => {}
                Left::Kept(why) => kept.push((path.clone(), why)),
                Left::Removable => leftovers.push(path.clone()),
            }
        }
    }
    let said = ["abandoned with `ws restore --abandon`".to_string()]
        .into_iter()
        .chain(notes.iter().cloned())
        .chain(kept.iter().map(|(_, why)| why.clone()));
    let note = said.collect::<Vec<_>>().join("; ");
    let record = let_go(registry, &record.workspace_id, None, &note)?.ok_or_else(|| {
        fail(
            "ws/no-such-workspace",
            format!("{} is no longer registered", record.name),
            record,
        )
    })?;
    Ok(Abandoned {
        record,
        notes,
        leftovers,
        kept,
    })
}

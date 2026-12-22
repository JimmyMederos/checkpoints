use checkpoint_format::error::refusal;
use checkpoint_format::{js_truthy, CheckpointError, JsonObject, JsonValue};
use checkpoint_history::{head_storage, name_is_current, StoreReader};

use crate::journal::CommandJournal;
use crate::lock::with_history_lock;
use crate::publish::Publisher;
use crate::record::flatten;

use super::mutation::{
    append_command, crash_point, head_state, heads_store, lock_notice_rows, VerbClock,
};

/// What [`delete_head`] hands back.
#[derive(Debug, Clone)]
pub struct DeleteReceipt {
    /// The deleted head object as it stood (the force-rm read-back).
    pub deleted: JsonObject,
    /// Bytes reachable only from the deleted head, or null when the collector
    /// walk cannot establish a complete answer.
    pub freed_bytes_after_retention: JsonValue,
    pub safety_net: &'static str,
    pub notices: Vec<JsonObject>,
}

/// `deleteHead`. Guards run IN ORDER before any removal:
/// `head/delete-current`, `head/delete-promoted`, `head/delete-last` —
/// unless `force`. Then a plain removal, the seam, and the journal entry
/// whose INVERSE snapshot recreates the head on undo.
pub fn delete_head<F: VerbClock>(
    publisher: &Publisher,
    now: F,
    name: &str,
    force: bool,
) -> Result<DeleteReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    with_history_lock(&root, publisher.rooted(), "delete-head", |lock| {
        let heads = heads_store(publisher, now.clone());
        let reader = StoreReader::from_authority(&root, publisher.rooted())?;
        let heads_r = &reader.heads;

        // The read comes FIRST: an absent name propagates head/missing
        // before any guard speaks.
        let head_value = heads_r.read(name).map_err(flatten)?;
        let head = head_value.as_object().cloned().ok_or_else(|| {
            refusal(
                "head/bad-shape",
                "a head file must be a JSON object",
                JsonObject::new(),
            )
        })?;
        let current = reader.heads.current().map_err(flatten)?;
        let all = heads_r.list().map_err(flatten)?;

        // MUTANT ANALOG: head-delete-guards-off — order is pinned.
        if name_is_current(&JsonValue::from(name), &current) && !force {
            let current_value = match &current {
                checkpoint_history::CurrentHead::Name(value) => value.clone(),
                checkpoint_history::CurrentHead::Absent
                | checkpoint_history::CurrentHead::NoName => JsonValue::Null,
            };
            return Err(refusal(
                "head/delete-current",
                format!("{name} is the head you are on; load another head first (or pass force)"),
                JsonObject::from([("name", JsonValue::from(name)), ("current", current_value)]),
            ));
        }
        // Truthy, as GC and reachability read it: a legacy `promoted: 1` is
        // a pinned root too (#76).
        let promoted = head.get("promoted").is_some_and(js_truthy);
        if promoted && !force {
            return Err(refusal(
                "head/delete-promoted",
                format!("{name} is promoted (a pinned GC root); pass force to delete it anyway"),
                JsonObject::from([("name", JsonValue::from(name))]),
            ));
        }
        if all.len() == 1 && !force {
            return Err(refusal(
                "head/delete-last",
                format!(
                    "{name} is the only head; deleting it would leave the store with no named line"
                ),
                JsonObject::from([("name", JsonValue::from(name))]),
            ));
        }

        let freed = head_storage(&reader)
            .map_err(flatten)?
            .into_iter()
            .find(|cost| cost.name == name)
            .and_then(|cost| cost.exclusive_bytes)
            .map(|bytes| JsonValue::Int(bytes as i64))
            .unwrap_or(JsonValue::Null);

        let journal = CommandJournal::for_history(publisher, lock, now.clone())?;
        let before = head_state(heads_r, &[name])?;
        let deleted = heads.delete(name)?;

        crash_point("delete:head-removed-journal-unwritten");

        let damage = append_command(
            &journal,
            "delete",
            format!("delete of head \"{name}\""),
            before,
            head_state(heads_r, &[name])?,
        )?;

        let mut notices = lock_notice_rows(lock);
        notices.extend(damage);
        Ok(DeleteReceipt {
            deleted,
            freed_bytes_after_retention: freed,
            safety_net: "the checkpoints this head reached remain on disk and reachable by id \
                         until retention collects them",
            notices,
        })
    })
}

// ---------------------------------------------------------------------------
// overwrite_head
// ---------------------------------------------------------------------------

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::lock::with_lock;
use crate::publish::Publisher;
use crate::record::flatten;

use super::mutation::{
    append_command, crash_point, head_state, heads_reader, heads_store, journal, lock_notice_rows,
    VerbClock,
};

/// What [`delete_head`] hands back.
#[derive(Debug, Clone)]
pub struct DeleteReceipt {
    /// The deleted head object as it stood (the force-rm read-back).
    pub deleted: JsonObject,
    /// Reachability-lane scope (see module doc divergence note): always
    /// [`JsonValue::Null`] until the collector lands.
    pub freed_bytes_after_retention: JsonValue,
    pub safety_net: &'static str,
    pub notices: Vec<JsonObject>,
}

/// `deleteHead` (:317–346). Guards run IN ORDER before any removal:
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
    with_lock(&root, "delete-head", |lock| {
        let heads = heads_store(publisher, now.clone());
        let heads_r = heads_reader(publisher);

        // The read comes FIRST: an absent name propagates head/missing
        // before any guard speaks (store.mjs:319).
        let head_value = heads_r.read(name).map_err(flatten)?;
        let head = head_value.as_object().cloned().ok_or_else(|| {
            refusal(
                "head/bad-shape",
                "a head file must be a JSON object",
                JsonObject::new(),
            )
        })?;
        let current = heads.current()?;
        let all = heads_r.list().map_err(flatten)?;

        // MUTANT ANALOG: head-delete-guards-off — order is pinned.
        if Some(name) == current.as_deref() && !force {
            return Err(refusal(
                "head/delete-current",
                format!("{name} is the head you are on; load another head first (or pass force)"),
                JsonObject::from([
                    ("name", JsonValue::from(name)),
                    (
                        "current",
                        current
                            .as_deref()
                            .map(JsonValue::from)
                            .unwrap_or(JsonValue::Null),
                    ),
                ]),
            ));
        }
        let promoted = matches!(head.get("promoted"), Some(&JsonValue::Bool(true)));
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
                JsonObject::new(),
            ));
        }

        let before = head_state(&heads_r, &heads, &[name])?;
        let deleted = heads.delete(name)?;

        crash_point("delete:head-removed-journal-unwritten");

        append_command(
            &journal(&root, now.clone()),
            "delete",
            format!("delete of head \"{name}\""),
            before,
            head_state(&heads_r, &heads, &[name])?,
        )?;

        Ok(DeleteReceipt {
            deleted,
            freed_bytes_after_retention: JsonValue::Null,
            safety_net: "the checkpoints this head reached remain on disk and reachable by id \
                         until retention collects them",
            notices: lock_notice_rows(lock),
        })
    })
}

// ---------------------------------------------------------------------------
// overwrite_head
// ---------------------------------------------------------------------------

//! Record and head-list answer composition.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;
use checkpoint_history::error::Error;
use checkpoint_history::records::EntryState;
use checkpoint_history::store::StoreReader;
use checkpoint_history::{
    name_is_current, reachable_objects, CurrentHead, ReachableSet, Root, RootKind, WalkOutcome,
    WalkStores,
};

use super::semantics::{field, truthy};

/// Every record id, read; a torn record's refusal IS its row (`{id, error}`).
pub fn ids_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let mut rows = Vec::new();
    for id in store.records.list_ids()? {
        let row = match store.records.read(&RecordId::new(id.as_str())?) {
            Ok(record) => JsonValue::Object(record.value().clone()),
            Err(err) => {
                let mut info = JsonObject::from([
                    ("code", JsonValue::from(err.code_string())),
                    ("message", JsonValue::from(err.to_string())),
                ]);
                if let Error::Checkpoint(checkpoint) = &err {
                    info.set("detail", JsonValue::Object(checkpoint.detail.clone()));
                }
                JsonValue::Object(JsonObject::from([
                    ("id", JsonValue::from(id.as_str())),
                    ("error", JsonValue::Object(info)),
                ]))
            }
        };
        rows.push(row);
    }
    Ok(JsonValue::Array(rows))
}

/// `heads.current()` as the wire sees it: the name value, or `null` for an
/// absent file. A nameless file (JS `undefined`, key omitted downstream)
/// never occurs in the corpus; it is an internal error here rather than a
/// guessed answer.
fn current_json(store: &StoreReader) -> Result<JsonValue, Error> {
    match store.heads.current()? {
        CurrentHead::Absent => Ok(JsonValue::Null),
        CurrentHead::Name(value) => Ok(value),
        CurrentHead::NoName => Err(checkpoint_history::error::refusal(
            "cli/current-head-nameless",
            "current-head.json parsed but carried no name (JS undefined; the corpus never produces it)",
            JsonObject::new(),
        )),
    }
}

// ---- heads -------------------------------------------------------------------

/// `store.mjs:listHeads` over `headStorage` — one reachability walk per head,
/// the SAME walk the collector uses. An incomplete walk totals nothing.
pub fn list_heads_answer(store: &StoreReader, against: &str) -> Result<JsonValue, Error> {
    let heads = store.heads.list()?;
    let current = store.heads.current()?;
    let baseline = heads
        .iter()
        .find(|head| field(head, "name").and_then(JsonValue::as_str) == Some(against))
        .cloned();

    let walk_stores = WalkStores {
        records: &store.records,
        heads: &store.heads,
        journal: &store.journal,
        blobs: &store.blobs,
        registry: &store.registry,
        records_dir: store.paths.records_dir.clone(),
    };

    // One walk per head, in list order.
    let mut walks: Vec<WalkOutcome<ReachableSet>> = Vec::new();
    for head in &heads {
        let name = field(head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let checkpoint_id = field(head, "checkpoint_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        walks.push(reachable_objects(
            &walk_stores,
            &[Root {
                kind: RootKind::Head,
                name: name.to_string(),
                checkpoint_id: checkpoint_id.to_string(),
            }],
        )?);
    }

    let object_keys = |set: &ReachableSet| -> Vec<String> {
        set.objects
            .iter()
            .map(|object| format!("{}:{}", object.kind.as_str(), object.id))
            .collect()
    };

    let mut rows = Vec::new();
    for (index, head) in heads.iter().enumerate() {
        let name = field(head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let checkpoint_id = field(head, "checkpoint_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let (retained_bytes, exclusive_bytes, checkpoints) = match &walks[index] {
            WalkOutcome::CannotTell { .. } => (JsonValue::Null, JsonValue::Null, JsonValue::Null),
            WalkOutcome::Complete(mine) => {
                let mine_keys = object_keys(mine);
                let retained: u64 = mine.objects.iter().map(|object| object.bytes).sum();
                let mut exclusive: u64 = 0;
                for (key_at, object) in mine.objects.iter().enumerate() {
                    let shared = heads.iter().enumerate().any(|(other_at, _)| {
                        other_at != index
                            && match &walks[other_at] {
                                WalkOutcome::Complete(other) => {
                                    object_keys(other).contains(&mine_keys[key_at])
                                }
                                WalkOutcome::CannotTell { .. } => false,
                            }
                    });
                    if !shared {
                        exclusive += object.bytes;
                    }
                }
                (
                    JsonValue::Int(retained as i64),
                    JsonValue::Int(exclusive as i64),
                    JsonValue::Int(mine.records),
                )
            }
        };
        let tip = store
            .records
            .read_if_present(&RecordId::new(checkpoint_id.to_string())?)?;
        let (short_serial, ts) = match tip.state {
            EntryState::Present => {
                let record = tip.record.as_ref().expect("present entry");
                (
                    record
                        .value()
                        .get("short_serial")
                        .cloned()
                        .unwrap_or(JsonValue::Null),
                    record.value().get("ts").cloned().unwrap_or(JsonValue::Null),
                )
            }
            EntryState::Pruned => (JsonValue::Null, JsonValue::Null),
        };
        let divergence = match &baseline {
            Some(base) if field(base, "name").and_then(JsonValue::as_str) != Some(name) => {
                let base_id = field(base, "checkpoint_id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                store.divergence(checkpoint_id, base_id, None)?.to_json()
            }
            _ => JsonValue::Null,
        };
        rows.push(JsonValue::Object(JsonObject::from([
            ("retained_bytes", retained_bytes),
            ("exclusive_bytes", exclusive_bytes),
            ("checkpoints", checkpoints),
            ("name", JsonValue::from(name)),
            (
                "current",
                JsonValue::Bool(name_is_current(&JsonValue::from(name), &current)),
            ),
            (
                "promoted",
                JsonValue::Bool(field(head, "promoted").is_some_and(truthy)),
            ),
            (
                "forked_from",
                field(head, "forked_from")
                    .cloned()
                    .unwrap_or(JsonValue::Null),
            ),
            ("checkpoint_id", JsonValue::from(checkpoint_id)),
            ("short_serial", short_serial),
            ("tip_state", JsonValue::from(tip.state.as_str())),
            ("ts", ts),
            ("divergence", divergence),
        ])));
    }

    Ok(JsonValue::Object(JsonObject::from([
        ("heads", JsonValue::Array(rows)),
        ("current", current_json(store)?),
        ("against", JsonValue::from(against)),
    ])))
}

//! Record and head-list answer composition.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;
use checkpoint_history::error::Error;
use checkpoint_history::store::StoreReader;
use checkpoint_history::{head_storage, name_is_current, CurrentHead};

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
/// absent file. A nameless file (ECMAScript `undefined`, key omitted downstream)
/// never occurs in the corpus; it is an internal error here rather than a
/// guessed answer.
fn current_json(store: &StoreReader) -> Result<JsonValue, Error> {
    match store.heads.current()? {
        CurrentHead::Absent => Ok(JsonValue::Null),
        CurrentHead::Name(value) => Ok(value),
        CurrentHead::NoName => Err(checkpoint_history::error::refusal(
            "cli/current-head-nameless",
            "current-head.json is readable but names no head",
            JsonObject::new(),
        )),
    }
}

// ---- heads -------------------------------------------------------------------

/// The heads listing over per-head storage — one reachability walk per head,
/// the SAME walk the collector uses. An incomplete walk totals nothing.
pub fn list_heads_answer(store: &StoreReader, against: &str) -> Result<JsonValue, Error> {
    let heads = store.heads.list()?;
    let current = store.heads.current()?;
    let baseline = heads
        .iter()
        .find(|head| field(head, "name").and_then(JsonValue::as_str) == Some(against))
        .cloned();

    let storage = head_storage(store)?;

    let mut rows = Vec::new();
    for (index, head) in heads.iter().enumerate() {
        let name = field(head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let checkpoint_id = field(head, "checkpoint_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let cost = &storage[index];
        let optional_int = |value: Option<u64>| {
            value
                .map(|value| JsonValue::Int(value as i64))
                .unwrap_or(JsonValue::Null)
        };
        let retained_bytes = optional_int(cost.retained_bytes);
        let exclusive_bytes = optional_int(cost.exclusive_bytes);
        let checkpoints = cost
            .checkpoints
            .map(JsonValue::Int)
            .unwrap_or(JsonValue::Null);
        // A damaged tip is a row that says so: it must not hide the others.
        let tip = match store
            .records
            .read_if_present(&RecordId::new(checkpoint_id.to_string())?)
        {
            Err(error) if error.is_damaged_record() => None,
            read => Some(read?),
        };
        let tip_state = tip.as_ref().map_or("damaged", |tip| tip.state.as_str());
        let (short_serial, ts) = match tip.and_then(|tip| tip.record) {
            Some(record) => (
                record
                    .value()
                    .get("short_serial")
                    .cloned()
                    .unwrap_or(JsonValue::Null),
                record.value().get("ts").cloned().unwrap_or(JsonValue::Null),
            ),
            None => (JsonValue::Null, JsonValue::Null),
        };
        let divergence = match &baseline {
            Some(base) if field(base, "name").and_then(JsonValue::as_str) != Some(name) => {
                let base_id = field(base, "checkpoint_id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                match store.divergence(checkpoint_id, base_id, None) {
                    Err(error) if error.is_damaged_record() => JsonValue::Null,
                    counted => counted?.to_json(),
                }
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
            ("tip_state", JsonValue::from(tip_state)),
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

//! Record, head, journal, and graph answers.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;
use checkpoint_history::error::Error;
use checkpoint_history::records::EntryState;
use checkpoint_history::store::StoreReader;
use checkpoint_history::{
    classify_journal_entry, name_is_current, offered_seqs, reachable_objects, CurrentHead,
    JournalRow, ReachableSet, Root, RootKind, WalkOutcome, WalkStores, DEFAULT_GRAPH_BUDGET_BYTES,
};

use super::semantics::{field, truthy};

pub(super) fn records_answer(store: &StoreReader) -> Result<JsonValue, Error> {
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

/// `heads.current()` as the generator sees it: the name value, or `null` for
/// an absent file. A nameless file (JS `undefined`, key omitted downstream)
/// never occurs in the corpus; it is an internal error here rather than a
/// guessed answer.
pub(super) fn current_json(store: &StoreReader) -> Result<JsonValue, Error> {
    match store.heads.current()? {
        CurrentHead::Absent => Ok(JsonValue::Null),
        CurrentHead::Name(value) => Ok(value),
        CurrentHead::NoName => Err(checkpoint_history::error::refusal(
            "conformance/current-head-nameless",
            "current-head.json parsed but carried no name (JS undefined; the corpus never produces it)",
            JsonObject::new(),
        )),
    }
}

/// `answers.heads`: `{list, current}`.
pub(super) fn heads_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    Ok(JsonValue::Object(JsonObject::from([
        ("list", JsonValue::Array(store.heads.list()?)),
        ("current", current_json(store)?),
    ])))
}

/// `store.mjs:headStorage` — one reachability walk per head, the SAME walk
/// the collector uses. An incomplete walk totals nothing.
pub(super) fn list_heads_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let heads = store.heads.list()?;
    let current = store.heads.current()?;
    let against = "main";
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

// ---- log / journal / graph ---------------------------------------------------

/// `answers.log` / `log_all` / `log_experiment`: `store.log(reference, {all,
/// now})` — the reference and flags the generator used per key.
pub(super) fn log_answer(
    store: &StoreReader,
    reference: Option<&str>,
    all: bool,
    now: f64,
) -> Result<JsonValue, Error> {
    store.log(reference, None, all, now)
}

/// `answers.journal_history` / `journal_history_all`:
/// `store.journal.history({all, now})`.
pub(super) fn journal_history_answer(
    store: &StoreReader,
    all: bool,
    now: f64,
) -> Result<JsonValue, Error> {
    let history = store.journal.history(None, all, now)?;
    Ok(JsonValue::Object(JsonObject::from([
        ("entries", JsonValue::Array(history.entries)),
        ("window", history.window.to_json()),
    ])))
}

/// `answers.journal_horizon`: `offeredSeqs` (a Set, serialized sorted) plus
/// every entry classified by `classifyJournalEntry` against the pinned clock.
pub(super) fn journal_horizon_answer(store: &StoreReader, now: f64) -> Result<JsonValue, Error> {
    let offered = offered_seqs(&store.journal)?;
    let mut entries = Vec::new();
    for entry in store.journal.entries()? {
        let row = JournalRow::of(&entry);
        let class = classify_journal_entry(Some(&entry), now, None, &offered)?;
        let mut rendered = JsonObject::new();
        if let Some(seq) = row.seq() {
            rendered.set("seq", seq.clone());
        }
        if let Some(ts) = row.ts() {
            rendered.set("ts", ts.clone());
        }
        if let Some(kind) = row.kind_raw() {
            rendered.set("kind", kind.clone());
        }
        rendered.set("class", JsonValue::from(class.as_str()));
        entries.push(JsonValue::Object(rendered));
    }
    let mut offered_sorted: Vec<i64> = offered.into_iter().collect();
    offered_sorted.sort();
    Ok(JsonValue::Object(JsonObject::from([
        (
            "offered_seqs",
            JsonValue::Array(offered_sorted.into_iter().map(JsonValue::Int).collect()),
        ),
        ("entries", JsonValue::Array(entries)),
    ])))
}

/// `answers.graph`: `store.graph({now})` at the pinned defaults (full
/// detail, 64 KiB budget).
pub(super) fn graph_answer(store: &StoreReader, now: f64) -> Result<JsonValue, Error> {
    store.graph(now, "full", DEFAULT_GRAPH_BUDGET_BYTES)
}

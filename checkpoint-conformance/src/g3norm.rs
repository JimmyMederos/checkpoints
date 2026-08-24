//! G3-CONF shared law: plan schema, normalized receipts, final observation,
//! reachability proof (rust-campaign/G3-CONF-SPEC.md).
//!
//! This module is the single definition of what a Gate 3 evidence run
//! compares. The node driver (`gen/drive-engine.mjs`) implements the SAME
//! projection by hand; any change here is a spec change and lands in both
//! files in one commit.
//!
//! Laws pinned here:
//! - ONLY volatile keys (`ts`, `created_at`, `updated_at` — all derived from
//!   the injected clock) are stripped, recursively, BEFORE comparison.
//!   Everything else in a head object or journal row is AUTHORITATIVE
//!   mutable metadata — `previous_checkpoint_id`, `last_move_reason`,
//!   `summary`, `inverse`, `forward`, undo/redo receipts — and MUST compare
//!   (exit-review correction P1: the first normalizer projected hand-picked
//!   fields and could hide divergence inside omitted ones);
//! - head lists sort by name (CL-9); refusal codes compare verbatim;
//! - record ids compare byte-for-byte (canonical identity bytes are already
//!   proven equal by the writer conformance rows; ids derive from pinned
//!   inputs only);
//! - after ANY sequence, every record REACHABLE from any head tip or any
//!   journal snapshot target — the full parent chain, not just the roots —
//!   must exist AND read back intact (exit-review correction P1: tips-only
//!   checking let a deleted ancestor pass).

#![forbid(unsafe_code)]

use std::path::Path;

use checkpoint_format::{JsonObject, JsonValue, RecordId};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::journal::JournalReader;
use checkpoint_history::records::{EntryState, RecordStoreReader};

/// Keys ruled volatile for evidence comparison. Every value under these is
/// a function of the pinned clock, never of engine behavior.
pub const VOLATILE_KEYS: &[&str] = &["ts", "created_at", "updated_at"];

/// Deep volatile-strip: returns `value` with every occurrence of a
/// [`VOLATILE_KEYS`] key removed at ANY depth (objects and arrays). The node
/// driver implements the identical function inline; the two are changed in
/// one commit or not at all.
pub fn strip_volatile(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::Array(items) => JsonValue::Array(items.iter().map(strip_volatile).collect()),
        JsonValue::Object(object) => {
            let mut out = JsonObject::new();
            for (key, item) in object.iter() {
                if VOLATILE_KEYS.contains(&key) {
                    continue;
                }
                out.set(key.to_string(), strip_volatile(item));
            }
            JsonValue::Object(out)
        }
        other => other.clone(),
    }
}

/// One plan operation (SPEC §Plan schema).
#[derive(Debug, Clone)]
pub enum G3Op {
    /// Save on `head` (None = current/default), optionally promoting.
    Checkpoint {
        head: Option<String>,
        promote: bool,
    },
    /// Fork a new head at a target ref (`head:<name>` or `id:<recordid>`).
    Fork {
        target: String,
        name: Option<String>,
    },
    DeleteHead {
        name: String,
    },
    /// Overwrite a head with another line's tip (confirm: true).
    Overwrite {
        name: String,
        target: String,
    },
    Undo,
    Redo,
}

/// A parsed plan: everything a driver needs besides the store root.
#[derive(Debug, Clone)]
pub struct G3Plan {
    pub now_epoch_ms: u64,
    pub ops: Vec<G3Op>,
    /// Optional start barrier (contention rounds): a file path the driver
    /// spins on until it EXISTS, then proceeds. Lets the harness hold all
    /// racers at the line and release them against one witnessed pre-state.
    pub barrier: Option<String>,
    /// Optional readiness acknowledgement: the driver creates this file as
    /// soon as it is live and about to wait at the barrier, so the harness
    /// can prove every racer was AT THE LINE before release — without it,
    /// late-starting racers can execute serially and a same-name-fork round
    /// still passes with exactly one winner (exit-review P1 correction).
    pub ready: Option<String>,
}

fn as_u64(value: &JsonValue, field: &str) -> Result<u64, String> {
    value
        .as_int()
        .filter(|n| *n >= 0)
        .map(|n| n as u64)
        .ok_or_else(|| format!("plan.{field} must be a non-negative integer"))
}

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|o| o.get(key))
}

fn opt_string(value: &JsonValue) -> Option<String> {
    value.as_str().map(str::to_string)
}

impl G3Plan {
    /// Parse a plan from raw JSON bytes. Unknown op shapes refuse loudly —
    /// a typo'd plan must never silently execute nothing.
    pub fn parse(text: &str) -> Result<G3Plan, String> {
        let root = checkpoint_format::parse_json(text).map_err(|e| e.to_string())?;
        let obj = root
            .as_object()
            .ok_or_else(|| "plan must be a JSON object".to_string())?;
        let now_epoch_ms = as_u64(
            obj.get("now_epoch_ms")
                .ok_or_else(|| "plan.now_epoch_ms missing".to_string())?,
            "now_epoch_ms",
        )?;
        let ops_value = obj
            .get("ops")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| "plan.ops must be an array".to_string())?;
        let mut ops = Vec::with_capacity(ops_value.len());
        for (i, op_value) in ops_value.iter().enumerate() {
            let op_obj = op_value
                .as_object()
                .ok_or_else(|| format!("plan.ops[{i}] must be an object"))?;
            let kind = op_obj
                .get("op")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| format!("plan.ops[{i}].op must be a string"))?;
            let op = match kind {
                "checkpoint" => G3Op::Checkpoint {
                    head: op_obj.get("head").and_then(opt_string),
                    promote: matches!(op_obj.get("promote"), Some(&JsonValue::Bool(true))),
                },
                "fork" => G3Op::Fork {
                    target: op_obj
                        .get("target")
                        .and_then(opt_string)
                        .ok_or_else(|| format!("plan.ops[{i}].target missing"))?,
                    name: op_obj.get("name").and_then(opt_string),
                },
                "delete_head" => G3Op::DeleteHead {
                    name: op_obj
                        .get("name")
                        .and_then(opt_string)
                        .ok_or_else(|| format!("plan.ops[{i}].name missing"))?,
                },
                "overwrite" => G3Op::Overwrite {
                    name: op_obj
                        .get("name")
                        .and_then(opt_string)
                        .ok_or_else(|| format!("plan.ops[{i}].name missing"))?,
                    target: op_obj
                        .get("target")
                        .and_then(opt_string)
                        .ok_or_else(|| format!("plan.ops[{i}].target missing"))?,
                },
                "undo" => G3Op::Undo,
                "redo" => G3Op::Redo,
                other => return Err(format!("plan.ops[{i}].op unknown: {other}")),
            };
            ops.push(op);
        }
        Ok(G3Plan {
            now_epoch_ms,
            ops,
            barrier: obj.get("barrier").and_then(opt_string),
            ready: obj.get("ready").and_then(opt_string),
        })
    }

    /// The per-op lane payload — byte-identical on both engines (the node
    /// driver spells the same shape inline). Shape satisfies the files
    /// codec's encode law (§2a law 1: the capture-time ignore set rides).
    pub fn lane_payload(op_index: usize) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            (
                "entries",
                JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(format!("g3conf-op-{op_index}.txt"))),
                    ("kind", JsonValue::from("file")),
                    ("size", JsonValue::Int(8)),
                    ("hash", JsonValue::from("0".repeat(64))),
                    ("mode", JsonValue::Int(0o644)),
                ]))]),
            ),
            (
                "ignore",
                JsonValue::Object(JsonObject::from([
                    ("source", JsonValue::Null),
                    ("patterns", JsonValue::Array(vec![])),
                ])),
            ),
            ("skipped", JsonValue::Array(vec![])),
        ]))
    }

    /// The record `ts` for executed op `index`: base + index*1000 ms, ISO
    /// rendered by the caller (both engines derive it from the SAME tick).
    pub fn tick_ms(&self, op_index: usize) -> u64 {
        self.now_epoch_ms + (op_index as u64) * 1000
    }
}

/// Build a success op line: `{type:"op", i, ok:true, ...fields}`.
pub fn op_ok(i: usize, fields: JsonObject) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.set("type", JsonValue::from("op"));
    obj.set("i", JsonValue::Int(i as i64));
    obj.set("ok", JsonValue::Bool(true));
    for (key, value) in fields.iter() {
        obj.set(key.to_string(), value.clone());
    }
    JsonValue::Object(obj)
}

/// Build a refused op line: `{type:"op", i, ok:false, code}`.
pub fn op_refused(i: usize, code: &str) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.set("type", JsonValue::from("op"));
    obj.set("i", JsonValue::Int(i as i64));
    obj.set("ok", JsonValue::Bool(false));
    obj.set("code", JsonValue::from(code));
    JsonValue::Object(obj)
}

/// THE FINAL OBSERVATION (read-side only, no lock): heads sorted by name,
/// current, journal rows with `ts` stripped, records as ids+parents.
pub fn final_observation(store_root: &Path) -> Result<JsonValue, String> {
    let heads_reader = HeadStoreReader::new(
        store_root.join("heads"),
        store_root.join("current-head.json"),
    );
    let mut heads = heads_reader
        .list()
        .map_err(|e| format!("heads list: {e}"))?;
    heads.sort_by(|a, b| {
        fn name_of(v: &JsonValue) -> &str {
            field(v, "name").and_then(JsonValue::as_str).unwrap_or("")
        }
        name_of(a).cmp(name_of(b))
    });
    // COMPLETE head objects minus volatile keys — `previous_checkpoint_id`
    // and `last_move_reason` are AUTHORITATIVE and compare (exit-review P1:
    // a hand-picked projection is how divergence hides in omitted fields).
    let heads: Vec<JsonValue> = heads.iter().map(strip_volatile).collect();

    let current = match heads_reader
        .current()
        .map_err(|e| format!("current: {e}"))?
    {
        checkpoint_history::heads::CurrentHead::Name(value) => value,
        _ => JsonValue::Null,
    };

    let journal_rows = JournalReader::new(store_root)
        .entries()
        .map_err(|e| format!("journal entries: {e}"))?;
    // COMPLETE rows minus volatile keys: `summary`, the inverse/forward
    // snapshots, undo/redo receipts, target_seq all compare (exit-review P1).
    let journal: Vec<JsonValue> = journal_rows.iter().map(strip_volatile).collect();

    let records_reader = RecordStoreReader::new(store_root.join("records"));
    let mut ids = records_reader.list_ids().map_err(|e| e.to_string())?;
    ids.sort();
    let mut records = Vec::with_capacity(ids.len());
    for id in ids {
        let parents = match RecordId::new(id.clone()) {
            Ok(rid) => match records_reader.read(&rid) {
                Ok(record) => record
                    .parents()
                    .map(|ps| JsonValue::Array(ps.to_vec()))
                    .unwrap_or(JsonValue::Array(vec![])),
                Err(_) => JsonValue::from("unreadable"),
            },
            Err(_) => JsonValue::from("unreadable"),
        };
        let mut row = JsonObject::new();
        row.set("id", JsonValue::from(id.as_str()));
        row.set("parents", parents);
        records.push(JsonValue::Object(row));
    }

    let mut out = JsonObject::new();
    out.set("type", JsonValue::from("final"));
    out.set("heads", JsonValue::Array(heads));
    out.set("current", current);
    out.set("journal", JsonValue::Array(journal));
    out.set("records", JsonValue::Array(records));
    Ok(JsonValue::Object(out))
}

/// NO REACHABLE CHECKPOINT LOST (G3-CONF item 5): every record REACHABLE
/// from any head tip or any journal snapshot target — the FULL parent chain,
/// not just the roots — must exist, read back intact, and be present (never
/// pruned). An incomplete walk is a failure for this lane, never a pass
/// (exit-review P1: tips-only checking let a deleted ancestor through).
///
/// This is the same question the JS engine's `reachable()` asks of a store,
/// asked here from the evidence side.
pub fn reachability_proof(store_root: &Path) -> Result<(), String> {
    use std::collections::{BTreeSet, VecDeque};

    let heads_reader = HeadStoreReader::new(
        store_root.join("heads"),
        store_root.join("current-head.json"),
    );
    let records = RecordStoreReader::new(store_root.join("records"));

    // A root id enters the walk queue; the walk reads each record and
    // follows EVERY parent. Any unreadable/absent/pruned node fails the
    // proof naming how it was reached.
    let mut roots: Vec<(String, String)> = Vec::new(); // (reached-from label, id)
    for head in heads_reader
        .list()
        .map_err(|e| format!("heads list: {e}"))?
    {
        let name = field(&head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or("?")
            .to_string();
        if let Some(tip) = field(&head, "checkpoint_id").and_then(JsonValue::as_str) {
            roots.push((format!("head \"{name}\""), tip.to_string()));
        }
    }
    for row in JournalReader::new(store_root)
        .entries()
        .map_err(|e| format!("journal entries: {e}"))?
    {
        let seq = field(&row, "seq").and_then(JsonValue::as_int).unwrap_or(-1);
        for half in ["inverse", "forward"] {
            let Some(snapshot) = field(&row, half) else {
                continue;
            };
            let Some(heads_map) = field(snapshot, "heads").and_then(JsonValue::as_object) else {
                continue;
            };
            for (head_name, wanted) in heads_map.iter() {
                if let Some(at) = field(wanted, "checkpoint_id").and_then(JsonValue::as_str) {
                    roots.push((
                        format!("journal seq {seq} {half} head \"{head_name}\""),
                        at.to_string(),
                    ));
                }
            }
        }
    }

    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<(String, String)> = roots.into_iter().collect();
    while let Some((via, id)) = queue.pop_front() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let Ok(rid) = RecordId::new(id.clone()) else {
            return Err(format!("{via} reaches malformed id {id}"));
        };
        let entry = match records.read_if_present(&rid) {
            Ok(entry) => entry,
            Err(err) => {
                return Err(format!(
                    "{via} reaches {id} which does not read back: {}",
                    err.code_string()
                ))
            }
        };
        let Some(record) = entry.record.as_ref() else {
            return Err(format!("{via} reaches absent record {id}"));
        };
        if entry.state != EntryState::Present {
            return Err(format!(
                "{via} reaches record {id} in state {:?} — reachable but retired",
                entry.state
            ));
        }
        for parent in record.parents().unwrap_or(&[]) {
            let Some(pid) = parent.as_str().map(str::to_string) else {
                continue;
            };
            queue.push_back((format!("{via} via {id}"), pid));
        }
    }
    Ok(())
}

/// Structural equality of two driver output streams (object key order
/// ignored), via the corpus comparator. Returns the first mismatch path.
pub fn first_mismatch(expected: &JsonValue, actual: &JsonValue) -> Option<String> {
    crate::compare::first_mismatch(expected, actual, "$")
}

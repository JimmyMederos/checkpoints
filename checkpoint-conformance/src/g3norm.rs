//! The reachability proof used after an injected crash: no checkpoint that a
//! head or a journal snapshot names, or any ancestor of one, may be lost.

#![forbid(unsafe_code)]

use std::path::Path;

use checkpoint_format::{JsonValue, RecordId};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::journal::JournalReader;
use checkpoint_history::records::{EntryState, RecordStoreReader};

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|o| o.get(key))
}

/// NO REACHABLE CHECKPOINT LOST: every record REACHABLE
/// from any head tip or any journal snapshot target — the FULL parent chain,
/// not just the roots — must exist, read back intact, and be present (never
/// pruned). An incomplete walk is a failure for this lane, never a pass
/// (tips-only checking would let a deleted ancestor through).
///
/// This is the same question the original engine's `reachable()` asks of a store,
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

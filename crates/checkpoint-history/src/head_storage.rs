//! Per-head retained and exclusive object cost, owned beside reachability.

use checkpoint_format::js::js_field;
use checkpoint_format::JsonValue;

use crate::error::Error;
use crate::reachability::walk::{walk, SharedReads};
use crate::reachability::{Root, RootKind, WalkOutcome};
use crate::store::StoreReader;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadStorage {
    pub name: String,
    pub retained_bytes: Option<u64>,
    pub exclusive_bytes: Option<u64>,
    pub checkpoints: Option<i64>,
}

/// Per-head storage: the collector's walk from each head, over ONE shared
/// read of every record, manifest and object size, so a head costs next to
/// nothing when its history is already read for another. Any incomplete walk
/// yields unknown totals for that head and unknown exclusive cost for all heads.
pub fn head_storage(store: &StoreReader) -> Result<Vec<HeadStorage>, Error> {
    let stores = store.walk_stores();
    let mut reads = SharedReads::default();
    // For each object read, how many heads reach it and the last that did.
    let mut reached: Vec<(usize, usize)> = Vec::new();
    let mut all_complete = true;
    let mut rows = Vec::new();
    for (index, head) in store.heads.list()?.iter().enumerate() {
        let field = |key| {
            js_field(head, key)
                .and_then(JsonValue::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let mut row = HeadStorage {
            name: field("name"),
            retained_bytes: None,
            exclusive_bytes: None,
            checkpoints: None,
        };
        let root = Root {
            kind: RootKind::Head,
            name: row.name.clone(),
            checkpoint_id: field("checkpoint_id"),
        };
        match walk(&stores, &[root], None, &mut reads)? {
            WalkOutcome::CannotTell { .. } => all_complete = false,
            WalkOutcome::Complete(marked) => {
                reached.resize(reads.objects.len(), (0, 0));
                let mut bytes = 0;
                let mut checkpoints = 0;
                for marks in marked.labels.values() {
                    checkpoints += marks.records.len() as i64;
                    for &at in &marks.objects {
                        bytes += reads.objects[at].bytes;
                        reached[at] = (reached[at].0 + 1, index);
                        // The labels are the collector's; here they would
                        // only add up, one per head and object.
                        reads.objects[at].roots.clear();
                    }
                }
                row.retained_bytes = Some(bytes);
                row.checkpoints = Some(checkpoints);
            }
        }
        rows.push(row);
    }
    if all_complete {
        for row in &mut rows {
            row.exclusive_bytes = Some(0);
        }
        for (object, (heads, last)) in reads.objects.iter().zip(reached) {
            if heads == 1 {
                *rows[last].exclusive_bytes.get_or_insert(0) += object.bytes;
            }
        }
    }
    Ok(rows)
}

#[cfg(test)]
#[path = "head_storage/tests.rs"]
mod tests;

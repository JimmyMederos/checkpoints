//! Per-head retained and exclusive object cost, owned beside reachability.

use std::collections::HashMap;

use checkpoint_format::js::js_field;
use checkpoint_format::JsonValue;

use crate::error::Error;
use crate::reachability::{reachable_objects, Root, RootKind, WalkOutcome, WalkStores};
use crate::store::StoreReader;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadStorage {
    pub name: String,
    pub retained_bytes: Option<u64>,
    pub exclusive_bytes: Option<u64>,
    pub checkpoints: Option<i64>,
}

/// Per-head storage: one collector walk per head; any incomplete walk
/// yields unknown totals for that head and unknown exclusive cost for all heads.
pub fn head_storage(store: &StoreReader) -> Result<Vec<HeadStorage>, Error> {
    let heads = store.heads.list()?;
    let stores = WalkStores {
        records: &store.records,
        heads: &store.heads,
        journal: &store.journal,
        blobs: &store.blobs,
        registry: &store.registry,
        records_dir: store.paths.records_dir.clone(),
    };
    let mut walks = Vec::with_capacity(heads.len());
    for head in &heads {
        let name = js_field(head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let checkpoint_id = js_field(head, "checkpoint_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        walks.push(reachable_objects(
            &stores,
            &[Root {
                kind: RootKind::Head,
                name: name.to_string(),
                checkpoint_id: checkpoint_id.to_string(),
            }],
        )?);
    }
    let all_complete = walks.iter().all(WalkOutcome::is_complete);
    let mut head_counts = HashMap::new();
    if all_complete {
        for walk in &walks {
            if let WalkOutcome::Complete(set) = walk {
                for object in &set.objects {
                    *head_counts
                        .entry((object.kind, object.id.as_str()))
                        .or_insert(0_usize) += 1;
                }
            }
        }
    }
    Ok(heads
        .iter()
        .enumerate()
        .map(|(index, head)| {
            let name = js_field(head, "name")
                .and_then(JsonValue::as_str)
                .unwrap_or_default()
                .to_string();
            match &walks[index] {
                WalkOutcome::CannotTell { .. } => HeadStorage {
                    name,
                    retained_bytes: None,
                    exclusive_bytes: None,
                    checkpoints: None,
                },
                WalkOutcome::Complete(mine) => {
                    let exclusive_bytes = all_complete.then(|| {
                        mine.objects
                            .iter()
                            .filter(|object| head_counts[&(object.kind, object.id.as_str())] == 1)
                            .map(|object| object.bytes)
                            .sum()
                    });
                    HeadStorage {
                        name,
                        retained_bytes: Some(mine.objects.iter().map(|object| object.bytes).sum()),
                        exclusive_bytes,
                        checkpoints: Some(mine.records),
                    }
                }
            }
        })
        .collect())
}

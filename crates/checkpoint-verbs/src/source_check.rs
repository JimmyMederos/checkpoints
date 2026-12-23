//! Checks on the source of a restore that has to be answered before it starts.

use std::collections::BTreeSet;

use checkpoint_cas::BlobReader;
use checkpoint_format::{error, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_reconcile::announce::ManifestEntry;

use crate::plan::PlannedRestore;

/// Every file the plan will WRITE has its bytes in the store, at the size the
/// manifest says. A restore that finds a blob missing in the middle of its
/// write pass has already deleted what it was going to delete; this finds it
/// first, before rescue or any change. `--continue` and `--abort` run it before
/// consent too (a source that the store has since lost is exactly the case they
/// exist to meet). Every restore runs it once it holds the guard: a `gc --yes`
/// can have collected the source between the plan and that. So the packs are
/// listed anew. Content is still verified against its hash as it is written.
pub fn preflight_blobs(
    blobs: &BlobReader,
    planned: &PlannedRestore,
) -> Result<(), CheckpointError> {
    blobs.refresh_pack_set()?;
    let names = |key: &str| -> BTreeSet<String> {
        planned
            .wire
            .get(key)
            .and_then(JsonValue::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(JsonValue::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut writes = names("create");
    writes.extend(names("update"));
    for entry in &planned.plan.entries {
        let ManifestEntry::File {
            path, digest, size, ..
        } = entry
        else {
            continue;
        };
        if !writes.contains(path) {
            continue;
        }
        let problem = match ContentHash::new(digest.clone()) {
            Err(_) => Some("its recorded hash is malformed".to_string()),
            Ok(hash) => match blobs.has(&hash) {
                Ok(true) => match blobs.size(&hash) {
                    Ok(found) if found == *size => None,
                    Ok(found) => Some(format!(
                        "the store holds {found} bytes for it, the checkpoint says {size}"
                    )),
                    Err(e) => Some(format!("it cannot be read ({}: {})", e.code, e.message)),
                },
                Ok(false) => Some("the store no longer holds its content".to_string()),
                Err(e) => Some(format!("it cannot be read ({}: {})", e.code, e.message)),
            },
        };
        if let Some(problem) = problem {
            return Err(error::refusal(
                "restore/source-unreadable",
                format!(
                    "the restore would write {path}, and {problem}; nothing was changed. A \
                     restore that cannot read all of its source is not started, because it \
                     would stop part way"
                ),
                JsonObject::from([("path", JsonValue::from(path.as_str()))]),
            ));
        }
    }
    Ok(())
}

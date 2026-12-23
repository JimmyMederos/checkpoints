//! The check on the source of a restore that has to be answered before it starts.

use checkpoint_cas::BlobReader;
use checkpoint_format::{
    error, CheckpointError, ContentHash, JsonObject, JsonValue, RecordId, StorePaths,
};
use checkpoint_history::lanes::{
    read_manifest_if_present, LaneRegistryReader, FILES_LANE, STATE_LANE,
};
use checkpoint_history::RecordStoreReader;
use checkpoint_reconcile::announce::ManifestEntry;

use crate::history_error::flatten;
use crate::plan::PlannedRestore;

/// What a restore of the checkpoint `id`, and a `--continue` or `--abort` of it, can
/// read is in the store NOW: its record, its file list, and the content of every file
/// that is not left alone, at the size the list says. A restore that finds something
/// missing in the middle has already deleted what it was going to delete.
///
/// Every restore asks this once it holds the guard, whatever it knew before: a `gc
/// --yes` can have collected the source since. And not only of the files that the plan
/// would change: which those are is measured again after this, and a file can have been
/// edited since, or all be written anew (H132). `--continue` and `--abort` ask it
/// before consent too. Content is still verified against its hash as it is written.
pub(crate) fn source_is_whole(
    store: &StorePaths,
    id: &RecordId,
    blobs: &BlobReader,
    planned: &PlannedRestore,
) -> Result<(), CheckpointError> {
    let refuse = |what: String, detail: JsonObject| {
        let why = "nothing was changed. A restore that cannot read all of its source is not \
                   started, because it would stop part way";
        error::refusal(
            "restore/source-unreadable",
            format!("{what}; {why}"),
            detail,
        )
    };
    let read_again = || {
        blobs.refresh_pack_set()?;
        let records = RecordStoreReader::new(&store.records_dir);
        let record = records.read(id).map_err(flatten)?;
        let lanes = LaneRegistryReader::engine_lanes();
        for lane in [FILES_LANE, STATE_LANE] {
            read_manifest_if_present(blobs, &lanes, &record, lane).map_err(flatten)?;
        }
        Ok(())
    };
    read_again().map_err(|e: CheckpointError| {
        let what = format!("the checkpoint cannot be read ({}: {})", e.code, e.message);
        let id = JsonValue::from(id.as_str());
        refuse(what, JsonObject::from([("checkpoint", id)]))
    })?;
    let left_alone = planned.plan.skipped_writes();
    for entry in &planned.plan.entries {
        let ManifestEntry::File {
            path, digest, size, ..
        } = entry
        else {
            continue;
        };
        if left_alone.contains(path.as_str()) {
            continue;
        }
        let problem = match ContentHash::new(digest.clone()).map(|hash| blobs.size(&hash)) {
            Ok(Ok(found)) if found == *size => continue,
            Ok(Ok(found)) => {
                format!("the store holds {found} bytes for it, the checkpoint says {size}")
            }
            Ok(Err(e)) if e.code == "cas/missing-object" => {
                "the store no longer holds its content".to_string()
            }
            Ok(Err(e)) => format!("it cannot be read ({}: {})", e.code, e.message),
            Err(_) => "its recorded hash is malformed".to_string(),
        };
        let what = format!("the restore can have to write {path}, and {problem}");
        let path = JsonValue::from(path.as_str());
        return Err(refuse(what, JsonObject::from([("path", path)])));
    }
    Ok(())
}

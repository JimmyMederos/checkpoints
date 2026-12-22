//! Every path that some checkpoint ever held: what tells a restore whether a
//! file it would delete can be had back.

use std::collections::BTreeSet;

use checkpoint_cas::BlobReader;
use checkpoint_format::files_list::KnownParts;
use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::lanes::{open_lane, LaneRegistryReader, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_history::Error as HistoryError;
use checkpoint_reconcile::announce::CapturedPaths;
use checkpoint_store::Publisher;

/// Every path any checkpoint ever held in the named lane
/// A record without the lane
/// simply held nothing and is skipped; ANY other error means the answer is
/// incomplete, and an incomplete answer to this question is not an answer —
/// [`CapturedPaths::CannotTell`], never a confident empty set.
///
/// A records directory that does not EXIST is neither: the history reader
/// calls that "an empty store", and an empty enumerated set would make every
/// planned delete read as "in no checkpoint" when the truth is that the
/// evidence is gone. It REFUSES (`restore/captured-paths-absent`).
/// (A restore already holds a tip record, so reaching this means the store
/// changed underneath it or is damaged.)
pub fn captured_paths(publisher: &Publisher) -> Result<CapturedPaths, CheckpointError> {
    captured_store_paths(publisher.paths())
}

pub(crate) fn captured_store_paths(
    paths: &checkpoint_format::layout::StorePaths,
) -> Result<CapturedPaths, CheckpointError> {
    if let Err(e) = std::fs::metadata(&paths.records_dir) {
        if e.kind() == std::io::ErrorKind::NotFound {
            return Err(error::refusal(
                "restore/captured-paths-absent",
                "the store's records directory is missing, so whether any path was ever captured cannot be established; refusing rather than treating every delete as never-captured",
                JsonObject::from([(
                    "records_dir",
                    JsonValue::from(paths.records_dir.display().to_string()),
                )]),
            ));
        }
    }
    let blobs = BlobReader::new(paths);
    let registry = LaneRegistryReader::engine_lanes();
    let records = RecordStoreReader::new(&paths.records_dir);
    let mut paths = BTreeSet::new();
    let mut note = |row: JsonValue| {
        let path = row.into_object().and_then(|mut row| row.remove("path"));
        if let Some(JsonValue::Str(path)) = path {
            paths.insert(path);
        }
    };
    // What the checkpoints share of their lists is read once.
    let mut parts = KnownParts::default();

    let mut run = || -> Result<(), HistoryError> {
        for id in records.list_ids()? {
            let record_id = RecordId::new(id)?;
            let record = records.read(&record_id)?;
            let read = open_lane(&blobs, &registry, &record, FILES_LANE)
                .and_then(|open| open.each_row(&blobs, &mut parts, &mut note));
            match read {
                Ok(()) => {}
                Err(err) => {
                    // HANDLER: a lane genuinely absent from a record is not a
                    // failure — it held nothing. Every other error propagates
                    // to the cannot-tell handler below rather than shrinking
                    // the enumerated path set silently.
                    if err.code_string() == "lane/absent" {
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        Ok(())
    };

    Ok(match run() {
        Ok(()) => CapturedPaths::Enumerated(paths),
        Err(err) => CapturedPaths::CannotTell {
            reason: history_reason(&err),
        },
    })
}

/// `${error?.code ?? "error"}: ${error?.message ?? String(error)}` — the
/// cannot-tell reason spelling, over the read-side error type.
fn history_reason(err: &HistoryError) -> String {
    match err {
        HistoryError::Checkpoint(e) => format!("{}: {}", e.code, e.message),
        HistoryError::Io(e) => format!("{}: {e}", checkpoint_history::os_code(e)),
    }
}

#[cfg(test)]
mod tests;

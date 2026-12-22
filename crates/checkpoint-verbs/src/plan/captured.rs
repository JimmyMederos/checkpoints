//! Every path that some checkpoint ever held: what tells a restore whether a
//! file it would delete can be had back.

use std::collections::BTreeSet;

use checkpoint_cas::BlobReader;
use checkpoint_format::files_list::{Covers, KnownParts, ListVisit, PartRef};
use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::files_lane::list_walk;
use checkpoint_history::lanes::{open_lane, LaneRegistryReader, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_history::Error as HistoryError;
use checkpoint_reconcile::announce::CapturedPaths;
use checkpoint_store::Publisher;

#[derive(Default)]
struct Paths(BTreeSet<String>);

impl Paths {
    fn add(&mut self, rows: &[JsonValue]) {
        for row in rows {
            let path = row.as_object().and_then(|row| row.get("path"));
            if let Some(path) = path.and_then(JsonValue::as_str) {
                if !self.0.contains(path) {
                    self.0.insert(path.to_string());
                }
            }
        }
    }
}

impl ListVisit<CheckpointError> for Paths {
    fn files(&mut self, rows: Vec<JsonValue>) -> Result<(), CheckpointError> {
        self.add(&rows);
        Ok(())
    }
    fn broken(
        &mut self,
        part: &PartRef,
        covers: &Covers,
        error: CheckpointError,
    ) -> Result<(), CheckpointError> {
        Err(covers.name(part, error))
    }
}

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
    let mut paths = Paths::default();
    // What the checkpoints share of their lists is read once.
    let mut parts = KnownParts::default();

    let mut run = || -> Result<(), HistoryError> {
        for id in records.list_ids()? {
            let record_id = RecordId::new(id)?;
            let record = records.read(&record_id)?;
            let read = open_lane(&blobs, &registry, &record, FILES_LANE).and_then(|open| {
                let rows = open
                    .payload
                    .as_object()
                    .and_then(|o| o.get("entries"))
                    .and_then(JsonValue::as_array);
                paths.add(rows.unwrap_or_default());
                match open.list {
                    Some(list) => list_walk(&blobs, &mut parts)
                        .walk(list, &mut paths)
                        .map_err(HistoryError::from),
                    None => Ok(()),
                }
            });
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
        Ok(()) => CapturedPaths::Enumerated(paths.0),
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

//! Content loading and hunk expansion for diff rows.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::{ContentHash, RecordId};
use checkpoint_history::error::{refusal, Error};
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::store::{Resolution, StoreReader};
use checkpoint_integrity::receipts::StoreFs;
use checkpoint_integrity::receipts::{explain_missing_object, why_it_is_gone};

use crate::config::{DiffOptions, HUNKS_CONTENT_GONE, HUNKS_UNREADABLE, STATUS_MODE_ONLY};
use crate::model::{Envelope, Row, RowBody, SideEntry};
use crate::text_diff::{diff_file_content, DEFAULT_CONTEXT_LINES};

fn short_ref(resolved: &Resolution, label: &str) -> String {
    format!(
        "{label} ({})",
        resolved.id.get(..8).unwrap_or(resolved.id.as_str())
    )
}

// ---------------------------------------------------------------------------
// Per-row hunk filling
// ---------------------------------------------------------------------------

pub(crate) fn fill_row_hunks(
    store: &StoreReader,
    row: &mut Row,
    options: &DiffOptions,
) -> Result<(), Error> {
    let path = row.path.clone();
    match &mut row.body {
        RowBody::TwoWay {
            status,
            from,
            holder,
        } => {
            if status == STATUS_MODE_ONLY {
                holder.set_mode_only();
                return Ok(());
            }
            let env = hunks_for(store, from, &holder.to, &path, options)?;
            holder.assign_envelope(env);
            Ok(())
        }
        RowBody::Fork {
            identical_change,
            base,
            a,
            b,
            ..
        } => {
            // THE FORK FORM DIFFS EACH SIDE AGAINST THE BASE
            // (diff-verb.mjs:268-293). BOTH SIDES OF AN IDENTICAL CHANGE ARE
            // THE SAME DIFF, PROVABLY — copied instead of recomputed
            // (diff-verb.mjs:281-292).
            let mut first: Option<Envelope> = None;
            for holder in a.iter_mut().chain(b.iter_mut()) {
                if holder.status_kind() == Some(STATUS_MODE_ONLY) {
                    holder.set_mode_only();
                    continue;
                }
                if *identical_change == Some(true) {
                    match first.as_ref() {
                        Some(first_env) => holder.assign_cloned(first_env),
                        None => unreachable!("an identical change has a first side"),
                    }
                    continue;
                }
                let env = hunks_for(store, base, &holder.to, &path, options)?;
                first = Some(env.clone());
                holder.assign_envelope(env);
            }
            Ok(())
        }
    }
}
/// The hunks for one row, reading each side's bytes from its manifest hash
/// (`hunksFor`). Link sides diff as target text + "\n"; every failure names
/// itself in the state rather than rendering as an absence.
fn hunks_for(
    store: &StoreReader,
    from: &SideEntry,
    to: &SideEntry,
    path: &str,
    options: &DiffOptions,
) -> Result<Envelope, Error> {
    let _ = path; // kept in the signature to mirror hunksFor({row,...})'s shape
    let mut from_bytes: Option<Vec<u8>> = None;
    if !matches!(from, SideEntry::Absent) {
        if let Some(bytes) = from.link_bytes() {
            from_bytes = Some(bytes);
        } else {
            match blob_bytes(store, from.hash_str())? {
                Ok(bytes) => from_bytes = Some(bytes),
                Err((state, detail)) => {
                    return Ok(Envelope {
                        hunks: Vec::new(),
                        state,
                        more_changes: None,
                        detail: Some(detail),
                        content: None,
                        final_newline: None,
                    })
                }
            }
        }
    }
    // (The tree-source and unreadable arms of the JS belong to the tree form,
    // which lives in `tree.rs` and reuses `blob_bytes` for its manifest side.)
    let mut to_bytes: Option<Vec<u8>> = None;
    if !matches!(to, SideEntry::Absent) {
        if let Some(bytes) = to.link_bytes() {
            to_bytes = Some(bytes);
        } else {
            match blob_bytes(store, to.hash_str())? {
                Ok(bytes) => to_bytes = Some(bytes),
                Err((state, detail)) => {
                    return Ok(Envelope {
                        hunks: Vec::new(),
                        state,
                        more_changes: None,
                        detail: Some(detail),
                        content: None,
                        final_newline: None,
                    })
                }
            }
        }
    }
    let diff = diff_file_content(
        from_bytes.as_deref().unwrap_or_default(),
        to_bytes.as_deref().unwrap_or_default(),
        usize::try_from(options.context.max(0)).unwrap_or(DEFAULT_CONTEXT_LINES.max(0) as usize),
        options.max_rows,
    );
    Ok(Envelope {
        hunks: diff.hunks,
        state: diff.state,
        more_changes: diff.more_changes.map(|value| value as i64),
        detail: diff.detail,
        content: diff.content,
        final_newline: diff.final_newline,
    })
}

/// A blob, or the reason its bytes are not here — never an empty buffer
/// (`blobBytes`, diff-verb.mjs:794-810). Outer `Err` propagates; inner
/// `Err(state, detail)` becomes the row's hunk verdict. Shared with the tree
/// form's manifest-side reads.
pub(crate) fn blob_bytes(
    store: &StoreReader,
    hash: Option<&str>,
) -> Result<Result<Vec<u8>, (&'static str, String)>, Error> {
    let Some(hash) = hash.filter(|h| !h.is_empty()) else {
        return Ok(Err((
            HUNKS_UNREADABLE,
            "this manifest entry carries no content hash, so there is nothing to read".to_string(),
        )));
    };
    let address = ContentHash::new(hash.to_string())?;
    match store.blobs.read_bytes(&address) {
        Ok(bytes) => Ok(Ok(bytes)),
        // HANDLER: rethrows — only a MISSING object is answered here, and it
        // is answered with the sweep's own explanation (diff-verb.mjs:800-808).
        Err(error) if error.code == "cas/missing-object" => {
            let fs = StoreFs::open(&store.paths.root);
            let gone = explain_missing_object(&fs, &store.paths.root, "blob", hash);
            Ok(Err((
                HUNKS_CONTENT_GONE,
                format!(
                    "the content for this side is no longer in this store. {}",
                    why_it_is_gone(&gone)
                ),
            )))
        }
        Err(error) => Err(error.into()),
    }
}

// ---------------------------------------------------------------------------
// Lane reads
// ---------------------------------------------------------------------------

/// The files lane of one side, with the two failures told apart
/// (`readFilesLane`, diff-verb.mjs:354-368): "this checkpoint has no files
/// lane" is translated; every other read failure propagates with its own code
/// rather than being flattened into a friendlier and less true one. Shared
/// with the tree form.
pub(crate) fn read_files_lane(
    store: &StoreReader,
    resolved: &Resolution,
    label: &str,
) -> Result<JsonValue, Error> {
    let record_id = RecordId::new(resolved.id.clone())?;
    let record = store.records.read(&record_id)?;
    match read_manifest(&store.blobs, &store.registry, &record, FILES_LANE) {
        Ok(payload) => Ok(payload),
        Err(error) => {
            if is_checkpoint_code(&error, "lane/absent") {
                return Err(refusal(
                    "diff/no-files-lane",
                    format!(
                        "{} carries no files lane, so there are no files in it to compare",
                        short_ref(resolved, label)
                    ),
                    JsonObject::from([
                        ("ref", JsonValue::from(label)),
                        ("checkpoint", JsonValue::from(resolved.id.as_str())),
                        (
                            "recover",
                            JsonValue::from(
                                "`checkpoint show <ref>` lists the lanes a checkpoint holds",
                            ),
                        ),
                    ]),
                ));
            }
            Err(error)
        }
    }
}

pub(crate) fn is_checkpoint_code(error: &Error, code: &str) -> bool {
    matches!(error, Error::Checkpoint(checkpoint) if checkpoint.code == code)
}

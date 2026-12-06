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
use crate::text_diff::{
    diff_file_content, too_large_diff, FileDiff, DEFAULT_CONTEXT_LINES, MAX_DIFF_FILE_BYTES,
};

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
            // BOTH SIDES OF AN IDENTICAL CHANGE ARE
            // THE SAME DIFF, PROVABLY — copied instead of recomputed
            let mut first: Option<Envelope> = None;
            for holder in a.iter_mut().chain(b.iter_mut()) {
                if holder.status_kind() == Some(STATUS_MODE_ONLY) {
                    holder.set_mode_only();
                    continue;
                }
                if let Some(first_env) = first.as_ref() {
                    holder.assign_cloned(first_env);
                    continue;
                }
                let env = hunks_for(store, base, &holder.to, &path, options)?;
                if *identical_change == Some(true) {
                    first = Some(env.clone());
                }
                holder.assign_envelope(env);
            }
            Ok(())
        }
    }
}
/// The hunks for one row, reading each side's bytes from its manifest hash
/// Link sides diff as target text + "\n"; every failure names
/// itself in the state rather than rendering as an absence.
fn hunks_for(
    store: &StoreReader,
    from: &SideEntry,
    to: &SideEntry,
    path: &str,
    options: &DiffOptions,
) -> Result<Envelope, Error> {
    let _ = path; // kept in the signature to mirror hunksFor({row,...})'s shape

    // Each side in order, as before: a verdict on the first side answers
    // before the second is looked at.
    let from_bytes = match manifest_side_bytes(store, from)? {
        SideBytes::Verdict(state, detail) => return Ok(verdict_envelope(state, detail)),
        side => side,
    };
    // (The tree-source and unreadable arms belong to the tree form,
    // which lives in `tree.rs` and reuses `manifest_side_bytes` for its
    // manifest side.)
    let to_bytes = match manifest_side_bytes(store, to)? {
        SideBytes::Verdict(state, detail) => return Ok(verdict_envelope(state, detail)),
        side => side,
    };
    let (SideBytes::Bytes(from_bytes), SideBytes::Bytes(to_bytes)) = (from_bytes, to_bytes) else {
        return Ok(Envelope::from(too_large_diff()));
    };
    let diff = diff_file_content(
        &from_bytes,
        &to_bytes,
        usize::try_from(options.context.max(0)).unwrap_or(DEFAULT_CONTEXT_LINES.max(0) as usize),
        options.max_rows,
    );
    Ok(Envelope::from(diff))
}

impl From<FileDiff> for Envelope {
    fn from(diff: FileDiff) -> Envelope {
        Envelope {
            hunks: diff.hunks,
            state: diff.state,
            more_changes: diff.more_changes.map(|value| value as i64),
            detail: diff.detail,
            content: diff.content,
            final_newline: diff.final_newline,
        }
    }
}

/// The envelope for a side whose bytes are not here.
pub(crate) fn verdict_envelope(state: &'static str, detail: String) -> Envelope {
    Envelope {
        hunks: Vec::new(),
        state,
        more_changes: None,
        detail: Some(detail),
        content: None,
        final_newline: None,
    }
}

/// One manifest side's bytes for the line diff.
pub(crate) enum SideBytes {
    /// The side's bytes: a link's target text, a blob, or nothing for an
    /// absent side.
    Bytes(Vec<u8>),
    /// A blob over [`MAX_DIFF_FILE_BYTES`], answered `too-large` without
    /// reading it.
    TooLarge,
    /// No bytes, and why: the row's hunk verdict.
    Verdict(&'static str, String),
}

/// One manifest side's bytes, unless the line diff would refuse them as too
/// large anyway: a blob whose manifest size is over the ceiling is not
/// read (two of them could be 512 MiB held only to be refused). Its stored
/// size is asked for instead, so a missing object still answers
/// `content-gone` exactly as the read would, and a manifest size that
/// overstates the object falls back to the read.
pub(crate) fn manifest_side_bytes(
    store: &StoreReader,
    side: &SideEntry,
) -> Result<SideBytes, Error> {
    if matches!(side, SideEntry::Absent) {
        return Ok(SideBytes::Bytes(Vec::new()));
    }
    if let Some(bytes) = side.link_bytes() {
        return Ok(SideBytes::Bytes(bytes));
    }
    let over = |size: u64| usize::try_from(size).map_or(true, |size| size > MAX_DIFF_FILE_BYTES);
    if side
        .size()
        .is_some_and(|size| u64::try_from(size).is_ok_and(over))
    {
        match blob_lookup(store, side.hash_str(), |address| store.blobs.size(address))? {
            Ok(stored) if over(stored) => return Ok(SideBytes::TooLarge),
            Ok(_) => {}
            Err((state, detail)) => return Ok(SideBytes::Verdict(state, detail)),
        }
    }
    Ok(match blob_bytes(store, side.hash_str())? {
        Ok(bytes) => SideBytes::Bytes(bytes),
        Err((state, detail)) => SideBytes::Verdict(state, detail),
    })
}

/// A blob, or the reason its bytes are not here — never an empty buffer
/// Outer `Err` propagates; inner
/// `Err(state, detail)` becomes the row's hunk verdict. Read through
/// [`manifest_side_bytes`] by both forms.
fn blob_bytes(
    store: &StoreReader,
    hash: Option<&str>,
) -> Result<Result<Vec<u8>, (&'static str, String)>, Error> {
    blob_lookup(store, hash, |address| store.blobs.read_bytes(address))
}

/// One question about a side's stored object (its bytes, its size), with
/// the answers [`blob_bytes`] gives when there is no hash or no object.
fn blob_lookup<T>(
    store: &StoreReader,
    hash: Option<&str>,
    ask: impl FnOnce(&ContentHash) -> Result<T, checkpoint_format::CheckpointError>,
) -> Result<Result<T, (&'static str, String)>, Error> {
    let Some(hash) = hash.filter(|h| !h.is_empty()) else {
        return Ok(Err((
            HUNKS_UNREADABLE,
            "this manifest entry carries no content hash, so there is nothing to read".to_string(),
        )));
    };
    let address = ContentHash::new(hash.to_string())?;
    match ask(&address) {
        Ok(answer) => Ok(Ok(answer)),
        // HANDLER: rethrows — only a MISSING object is answered here, and it
        // is answered with the sweep's own explanation.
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
/// "this checkpoint has no files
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
                            JsonValue::from("`ckpt show <ref>` lists the lanes a checkpoint holds"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Holder, SideSource};

    #[test]
    fn identical_fork_change_reuses_the_first_hunks() {
        let link = |target: &str| SideEntry::Present {
            kind: "link".to_string(),
            size: None,
            hash: None,
            mode: None,
            target: Some(target.to_string()),
            source: SideSource::Manifest,
            unreadable: None,
        };
        let mut row = Row {
            path: "link".to_string(),
            body: RowBody::Fork {
                diverged: false,
                changed_on: vec!["a", "b"],
                identical_change: Some(true),
                base: link("old-target"),
                a: Some(Holder::new_fork_side("changed", link("new-target"))),
                b: Some(Holder::new_fork_side("changed", link("new-target"))),
            },
        };

        let store = StoreReader::new(std::path::PathBuf::new());
        fill_row_hunks(&store, &mut row, &DiffOptions::default()).unwrap();
        let value = row.to_json();
        let row = value.as_object().unwrap();
        let a = row.get("a").unwrap().as_object().unwrap();
        let b = row.get("b").unwrap().as_object().unwrap();
        let expected = checkpoint_format::parse_json(
            r#"[{"old_start":1,"old_lines":1,"new_start":1,"new_lines":1,
                 "header":"@@ -1,1 +1,1 @@","lines":[{"t":"del","old":1,"text":"old-target"},
                                         {"t":"add","new":1,"text":"new-target"}]}]"#,
        )
        .unwrap();
        for side in [a, b] {
            assert_eq!(side.get("hunks"), Some(&expected));
            assert_eq!(side.get("hunks_state"), Some(&JsonValue::from("complete")));
        }
        assert!(a.get("final_newline").is_some());
        assert!(b.get("final_newline").is_none());
    }
}

//! Keep the exact save transition until its journal row is durable.

use checkpoint_format::error::refusal;
use checkpoint_format::heads::head_filename;
use checkpoint_format::{
    canonical_bytes, parse_json_bytes, sha256_hex, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{rooted::AppendParentSync, ByteBudget, PlatformRootedDir, PublishOptions};
use checkpoint_history::heads::HeadStoreReader;

use crate::heads::HeadStore;
use crate::journal::CommandJournal;
use crate::verbs::head_state;
use crate::Publisher;

pub(super) fn path(name: &str) -> Result<String, CheckpointError> {
    Ok(format!("journal-pending/{}", head_filename(name)?))
}

pub(super) fn stage(
    root: &PlatformRootedDir,
    rel: &str,
    journal: &CommandJournal,
    entry: &JsonObject,
) -> Result<(), CheckpointError> {
    let receipt = JsonObject::from([
        ("entry", JsonValue::Object(entry.clone())),
        ("journal_tail", tail_digest(journal.last()?.as_ref())?),
    ]);
    root.durable_write(
        rel,
        &canonical_bytes(&JsonValue::Object(receipt))?,
        PublishOptions::DURABLE,
    )?;
    Ok(())
}

pub(super) fn finish(
    root: &PlatformRootedDir,
    rel: &str,
    journal: &CommandJournal,
    entry: &JsonObject,
    name: &str,
    tip: &str,
) -> Result<(), CheckpointError> {
    journal.append_synced(entry).map_err(|mut error| {
        let op = error.detail.get("op").and_then(JsonValue::as_str);
        let why = if error.detail.get("path").and_then(JsonValue::as_str) == Some(crate::JOURNAL_FILE)
            && matches!(op, Some("sync dir" | "sync append-file parent"))
        {
            "the complete journal row is visible, but its directory sync failed"
        } else {
            "the journal write failed"
        };
        error.message = format!("The head moved to {tip} on {name:?} and {why}. {}. Retry the same save to check its journal", error.message);
        error
    })?;
    // A surviving intent is harmless. A retry recognizes the completed row.
    let _ = root.remove_entry(rel);
    Ok(())
}

pub(super) fn recover(
    publisher: &Publisher,
    rel: &str,
    journal: &CommandJournal,
    heads: &HeadStore<'_>,
    name: &str,
    live: &JsonObject,
    skip_unchanged: bool,
) -> Result<Option<Vec<JsonObject>>, CheckpointError> {
    let root = publisher.rooted();
    let uncertain = || {
        skip_unchanged.then(|| vec![notice(
        "save/journal-repair-uncertain",
        format!("could not establish a missing journal entry for head {name:?}. History was left alone."),
    )])
    };
    let Some(bytes) = root.read_file_bounded(rel, ByteBudget::JOURNAL_LINE)? else {
        if !skip_unchanged {
            return Ok(None);
        }
        if !journal
            .entries()?
            .iter()
            .any(|row| records_tip(row, name, live))
        {
            return Ok(uncertain());
        }
        return Ok(Some(Vec::new()));
    };
    let parsed = parse_json_bytes(&bytes)?;
    let malformed = || {
        refusal(
            "save/bad-journal-intent",
            "cannot read the pending save's journal intent",
            JsonObject::from([("path", JsonValue::from(rel))]),
        )
    };
    let receipt = parsed.as_object().ok_or_else(malformed)?;
    let entry = object(receipt, "entry").ok_or_else(malformed)?;
    let before = object(entry, "inverse").ok_or_else(malformed)?;
    let forward = object(entry, "forward").ok_or_else(malformed)?;
    let named = object(forward, "heads").ok_or_else(malformed)?;
    let anchor = receipt.get("journal_tail").ok_or_else(malformed)?;
    if entry.get("command").and_then(JsonValue::as_str) != Some("checkpoint")
        || named.get(name).and_then(JsonValue::as_object).is_none()
    {
        return Err(malformed());
    }

    let names: Vec<_> = named.keys().collect();
    let paths = publisher.paths();
    let reader = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    let observed = head_state(&reader, &names)?;
    let current_matches = observed.get("current") == forward.get("current");
    let needs_current = observed.get("current").is_some_and(JsonValue::is_null)
        && observed.get("current") == before.get("current")
        && forward.get("current").and_then(JsonValue::as_str) == Some(name);
    if !same_value(observed.get("heads"), forward.get("heads"))?
        || same_value(
            object(before, "heads").and_then(|heads| heads.get(name)),
            named.get(name),
        )?
        || (!current_matches && !needs_current)
    {
        return Ok(uncertain());
    }

    let rows = journal.entries()?;
    if tail_digest(rows.last())? != *anchor {
        // A completed row can coexist with its intent after a failed parent
        // sync or a crash before cleanup. Require it to follow the anchor
        // so an older, identical command cannot hide a missing new move.
        let mut present = false;
        let mut anchored = anchor.is_null();
        for row in rows.iter().rev() {
            if tail_digest(Some(row))? == *anchor {
                anchored = true;
                break;
            }
            if let Some(row) = row.as_object() {
                present |= matches_entry(row, entry)?;
            }
        }
        if anchored && present && current_matches {
            // A killed writer may have written the entire row without syncing
            // it. Re-establish both barriers without appending another row.
            root.append_regular_file_with_parent_sync(
                crate::JOURNAL_FILE,
                b"",
                true,
                AppendParentSync::AfterWrite,
            )?;
            let _ = root.remove_entry(rel);
            return Ok(Some(Vec::new()));
        }
        return Ok(uncertain());
    }
    let tip = live
        .get("checkpoint_id")
        .and_then(JsonValue::as_str)
        .ok_or_else(malformed)?;
    if needs_current {
        heads.set_current(name)?;
    }
    finish(root, rel, journal, entry, name, tip)?;
    Ok(Some(vec![notice(
        "save/journal-repaired",
        format!("repaired the save journal for head {name:?} at {tip}."),
    )]))
}

fn matches_entry(row: &JsonObject, entry: &JsonObject) -> Result<bool, CheckpointError> {
    for (key, value) in entry.iter() {
        if !same_value(row.get(key), Some(value))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn records_tip(row: &JsonValue, name: &str, live: &JsonObject) -> bool {
    row.as_object()
        .and_then(|row| object(row, "forward"))
        .and_then(|forward| object(forward, "heads"))
        .and_then(|heads| object(heads, name))
        .is_some_and(|head| {
            head.get("checkpoint_id") == live.get("checkpoint_id")
                && head.get("previous_checkpoint_id") == live.get("previous_checkpoint_id")
        })
}

fn object<'a>(value: &'a JsonObject, field: &str) -> Option<&'a JsonObject> {
    value.get(field).and_then(JsonValue::as_object)
}

fn same_value(a: Option<&JsonValue>, b: Option<&JsonValue>) -> Result<bool, CheckpointError> {
    match (a, b) {
        (Some(a), Some(b)) => Ok(a == b || canonical_bytes(a)? == canonical_bytes(b)?),
        _ => Ok(a.is_none() && b.is_none()),
    }
}

fn tail_digest(row: Option<&JsonValue>) -> Result<JsonValue, CheckpointError> {
    row.map(|row| canonical_bytes(row).map(|bytes| JsonValue::from(sha256_hex(&bytes))))
        .transpose()
        .map(|value| value.unwrap_or(JsonValue::Null))
}

fn notice(code: &str, message: String) -> JsonObject {
    JsonObject::from([
        ("level", JsonValue::from("loud")),
        ("code", JsonValue::from(code)),
        ("message", JsonValue::from(message)),
    ])
}

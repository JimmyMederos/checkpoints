use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::records::{EntryState, RecordStoreReader};
use checkpoint_history::{capture_provenance, StoreReader};

use crate::heads::HeadStore;
use crate::journal::{assert_reversible, describe_entry, CommandJournal};
use crate::lock::with_lock;
use crate::publish::Publisher;
use crate::record::flatten;
use crate::verbs::{head_state, lock_notice_rows, VerbClock};

use super::apply::{apply_head_state, resurrection_tips, ApplyReceipt};
use super::plan::js_truthy;

/// Frozen `#resurrectionNotices`: display-only head read, then the single
/// history-owned provenance policy. Every returned notice is annotated with
/// the revived head name. This runs after snapshot application and before the
/// rewind journal row is appended.
fn resurrection_notices(
    root: &std::path::Path,
    receipt: &ApplyReceipt,
) -> Result<Vec<JsonObject>, CheckpointError> {
    let reader = StoreReader::new(root);
    let mut notices = Vec::new();
    for step in &receipt.applied {
        if !matches!(step.action, "created" | "moved") {
            continue;
        }
        let Some(head) = reader.heads.read(&step.head).ok() else {
            continue;
        };
        let Some(id) = head
            .as_object()
            .and_then(|head| head.get("checkpoint_id"))
            .and_then(JsonValue::as_str)
        else {
            continue;
        };
        let entry = reader
            .records
            .read_if_present(&checkpoint_format::RecordId::new(id.to_string())?)
            .map_err(flatten)?;
        if entry.state != EntryState::Present {
            continue;
        }
        let provenance = capture_provenance(
            &reader,
            entry.record.as_ref().expect("present entry has record"),
        )
        .map_err(flatten)?;
        for notice in provenance
            .as_object()
            .and_then(|value| value.get("notices"))
            .and_then(JsonValue::as_array)
            .unwrap_or(&[])
        {
            let Some(mut notice) = notice.as_object().cloned() else {
                continue;
            };
            notice.set("head", JsonValue::from(step.head.as_str()));
            notices.push(notice);
        }
    }
    Ok(notices)
}

/// What [`undo`] hands back — the JS return shape `{reversed, target_seq,
/// command, receipt, notices}` plus the conductor-ruled
/// `resurrection_tips` slot (provenance wiring pending; module doc).
#[derive(Debug, Clone)]
pub struct UndoReceipt {
    /// `describeEntry(target)` rendering — `<summary> (<age>) ago`.
    pub reversed: String,
    pub target_seq: i64,
    pub command: String,
    pub receipt: ApplyReceipt,
    pub resurrection_tips: Vec<String>,
    pub notices: Vec<JsonObject>,
}

/// `undo({escalate})` (:758–792): reverse the LAST STORE COMMAND only —
/// "catching a dropped glass, never time travel". Under the real store lock
/// (`command: "undo"`):
///
/// 1. ANTI-CRUTCH: the previous entry already being an undo refuses
///    `undo/escalate-to-journal` with the picker unless escalated;
/// 2. no reversible target → `undo/nothing-to-undo`;
/// 3. a target without an inverse → `undo/irreversible{seq, command}`;
/// 4. apply the inverse snapshot (DECIDE→CHECK→WRITE);
/// 5. journal the undo row (`target_seq`, `summary: "undo: <summary>"`);
/// 6. return the describeEntry rendering + the application receipt.
pub fn undo<F: VerbClock>(
    publisher: &Publisher,
    now: F,
    escalate: bool,
) -> Result<UndoReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    with_lock(&root, "undo", |lock| {
        let paths = publisher.paths();
        let heads = HeadStore::new(publisher).with_now_epoch_ms(now.clone());
        let heads_reader = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
        let records = RecordStoreReader::new(&paths.records_dir);
        let journal = CommandJournal::new(&root).with_now_epoch_ms(now.clone());

        // ANTI-CRUTCH LAW (:762–770): depth 1 is instant; a CONSECUTIVE undo
        // does not silently step further back — it hands over the journal so
        // twitch reversal becomes deliberate navigation on the heavy surface.
        if journal.is_consecutive_undo()? && !escalate {
            let picker = journal.picker(None)?;
            return Err(refusal(
                "undo/escalate-to-journal",
                "you are reversing multiple acts — here is the history, choose deliberately",
                JsonObject::from([
                    ("picker", JsonValue::Array(picker)),
                    (
                        "why",
                        JsonValue::from(
                            "undo is a safety net, not a history-navigation mechanism; the heavy \
                             surface (load / fork / overwrite) is the real one",
                        ),
                    ),
                ]),
            ));
        }

        let target = journal.undo_target()?;
        let target = match target {
            Some(target) => target,
            None => {
                return Err(refusal(
                    "undo/nothing-to-undo",
                    "there is nothing to undo in this store",
                    JsonObject::new(),
                ));
            }
        };
        let target = assert_reversible(Some(&target)).map_err(flatten)?;
        let target = target
            .as_object()
            .ok_or_else(|| {
                refusal(
                    "journal/bad-row",
                    "a journal row must be a JSON object",
                    JsonObject::new(),
                )
            })?
            .clone();

        // The inverse snapshot IS the instruction (assertReversible checked
        // its presence); a non-object inverse is not producible by any verb.
        let inverse = target
            .get("inverse")
            .and_then(JsonValue::as_object)
            .cloned();
        let inverse = inverse.ok_or_else(|| {
            refusal(
                "journal/bad-row",
                "an undo target's inverse must be a head-state object",
                JsonObject::new(),
            )
        })?;

        let receipt = apply_head_state(&heads, &heads_reader, &records, &root, &inverse)?;
        let tips = resurrection_tips(&receipt.applied);
        let mut notices = resurrection_notices(&root, &receipt)?;

        let seq = target.get("seq").and_then(JsonValue::as_int).unwrap_or(0);
        let command = target
            .get("command")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();
        let summary = target
            .get("summary")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();

        // {kind:"undo", target_seq, command, summary:`undo: ${…}`, receipt}.
        let mut entry = JsonObject::new();
        entry.set("kind", JsonValue::from("undo"));
        entry.set("target_seq", JsonValue::Int(seq));
        entry.set("command", JsonValue::from(command.as_str()));
        entry.set(
            "summary",
            JsonValue::from(format!("undo: {summary}").as_str()),
        );
        entry.set("receipt", JsonValue::Object(receipt.to_json()));
        journal.append(&entry)?;

        Ok(UndoReceipt {
            reversed: describe_entry(Some(&JsonValue::Object(target)), now() as f64),
            target_seq: seq,
            command,
            receipt,
            resurrection_tips: tips,
            notices: {
                notices.extend(lock_notice_rows(lock));
                notices
            },
        })
    })
}

/// What [`redo`] hands back — the JS return shape `{reapplied, target_seq,
/// receipt, notices}` plus the `resurrection_tips` slot (module doc).
#[derive(Debug, Clone)]
pub struct RedoReceipt {
    pub reapplied: String,
    pub target_seq: i64,
    pub receipt: ApplyReceipt,
    pub resurrection_tips: Vec<String>,
    pub notices: Vec<JsonObject>,
}

/// `redo()` (:793–824): re-apply the most recently undone command. Under the
/// real store lock (`command: "redo"`): nothing undone →
/// `redo/nothing-to-redo`; a forward-less target → `redo/not-replayable`;
/// any real command since the rewind → `redo/stale` carrying {picker,
/// would_reapply, would_discard, intervening, why} — once a command has run
/// there is nothing legitimate left to re-apply. Otherwise apply the forward
/// snapshot and journal the redo row.
pub fn redo<F: VerbClock>(publisher: &Publisher, now: F) -> Result<RedoReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    with_lock(&root, "redo", |lock| {
        let paths = publisher.paths();
        let heads = HeadStore::new(publisher).with_now_epoch_ms(now.clone());
        let heads_reader = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
        let records = RecordStoreReader::new(&paths.records_dir);
        let journal = CommandJournal::new(&root).with_now_epoch_ms(now.clone());

        let target = journal.redo_target()?;
        let target = match target {
            Some(target) => target,
            None => {
                return Err(refusal(
                    "redo/nothing-to-redo",
                    "there is nothing to redo in this store",
                    JsonObject::new(),
                ));
            }
        };

        let seq = target
            .as_object()
            .and_then(|row| row.get("seq"))
            .and_then(JsonValue::as_int)
            .unwrap_or(0);
        let command = target
            .as_object()
            .and_then(|row| row.get("command"))
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();
        let summary = target
            .as_object()
            .and_then(|row| row.get("summary"))
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();

        let forward = target
            .as_object()
            .and_then(|row| row.get("forward"))
            .cloned();
        if !js_truthy(forward.as_ref()) {
            return Err(refusal(
                "redo/not-replayable",
                format!("{summary} cannot be re-applied automatically; do it deliberately on the heavy surface"),
                JsonObject::from([
                    ("seq", JsonValue::Int(seq)),
                    ("command", JsonValue::from(command.as_str())),
                ]),
            ));
        }

        // ANTI-CRUTCH, THE REDO HALF (:209–235 of journal.mjs): a redo is
        // only the reverse of the LAST act; once a real command has run,
        // redoing would move the head off what that command just made and
        // leave it with no name. Refuse, say what would have been discarded,
        // hand over the history.
        let intervening = journal.intervening_commands()?;
        if !intervening.is_empty() {
            let newest = intervening.last().expect("non-empty above");
            let newest_summary = newest
                .as_object()
                .and_then(|row| row.get("summary"))
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            let picker = journal.picker(None)?;
            let rows: Vec<JsonValue> = intervening
                .iter()
                .filter_map(|entry| {
                    let row = entry.as_object()?;
                    let mut detail = JsonObject::new();
                    if let Some(seq) = row.get("seq") {
                        detail.set("seq", seq.clone());
                    }
                    if let Some(command) = row.get("command") {
                        detail.set("command", command.clone());
                    }
                    if let Some(summary) = row.get("summary") {
                        detail.set("summary", summary.clone());
                    }
                    Some(JsonValue::Object(detail))
                })
                .collect();
            return Err(refusal(
                "redo/stale",
                format!(
                    "{} command(s) have run since that undo — redoing \"{}\" would move off {} \
                     and leave it with no head; here is the history, choose deliberately",
                    intervening.len(),
                    summary,
                    newest_summary
                ),
                JsonObject::from([
                    ("picker", JsonValue::Array(picker)),
                    ("would_reapply", JsonValue::from(summary.as_str())),
                    ("would_discard", JsonValue::from(newest_summary)),
                    ("intervening", JsonValue::Array(rows)),
                    (
                        "why",
                        JsonValue::from(
                            "redo is a safety net, not history navigation; the heavy surface \
                             (load / fork / overwrite) is the real one",
                        ),
                    ),
                ]),
            ));
        }

        let forward = forward
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| {
                refusal(
                    "journal/bad-row",
                    "a redo target's forward must be a head-state object",
                    JsonObject::new(),
                )
            })?;

        let receipt = apply_head_state(&heads, &heads_reader, &records, &root, &forward)?;
        let tips = resurrection_tips(&receipt.applied);
        let mut notices = resurrection_notices(&root, &receipt)?;

        let mut entry = JsonObject::new();
        entry.set("kind", JsonValue::from("redo"));
        entry.set("target_seq", JsonValue::Int(seq));
        entry.set("command", JsonValue::from(command.as_str()));
        entry.set(
            "summary",
            JsonValue::from(format!("redo: {summary}").as_str()),
        );
        entry.set("receipt", JsonValue::Object(receipt.to_json()));
        journal.append(&entry)?;

        Ok(RedoReceipt {
            reapplied: describe_entry(Some(&target), now() as f64),
            target_seq: seq,
            receipt,
            resurrection_tips: tips,
            notices: {
                notices.extend(lock_notice_rows(lock));
                notices
            },
        })
    })
}

// ---------------------------------------------------------------------------
// Shared helpers used by tests/conformance lanes
// ---------------------------------------------------------------------------

/// The `#headState(names)` snapshot shape (`store.mjs:843–849`):
/// `{heads: {name: full-head-json | null}, current}` — deduplicated via
/// first-seen order (the JS `Set`), absent names snapshotting null.
/// Delegates to the shared G3-OPS helper (ONE implementation).
pub fn head_state_snapshot(
    reader: &HeadStoreReader,
    _heads: &HeadStore<'_>,
    names: &[&str],
) -> Result<JsonObject, CheckpointError> {
    head_state(reader, names)
}

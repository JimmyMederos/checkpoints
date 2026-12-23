use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::StoreReader;

use crate::heads::HeadStore;
use crate::journal::{assert_reversible, describe_entry, CommandJournal};
use crate::lock::with_history_lock;
use crate::publish::Publisher;
use crate::record::flatten;
use crate::verbs::{head_state, VerbClock};

use super::apply::{apply_head_state, ApplyReceipt};
use super::plan::js_truthy;

/// What [`undo`] hands back.
#[derive(Debug, Clone)]
pub struct UndoReceipt {
    /// `describeEntry(target)` rendering — `<summary> (<age>) ago`.
    pub reversed: String,
    pub target_seq: i64,
    pub command: String,
    pub receipt: ApplyReceipt,
    pub notices: Vec<JsonObject>,
}

/// `undo({escalate})`: reverse the LAST STORE COMMAND only —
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
    with_history_lock(&root, publisher.rooted(), "undo", |lock| {
        let heads = HeadStore::new(publisher).with_now_epoch_ms(now.clone());
        let reader = StoreReader::from_authority(&root, publisher.rooted())?;
        let journal = CommandJournal::for_history(publisher, lock, now.clone())?;

        // ANTI-CRUTCH LAW: depth 1 is instant; a CONSECUTIVE undo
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

        // Without it nothing says where the entry left a head.
        let forward = target.get("forward").and_then(JsonValue::as_object);
        let left = forward.cloned().unwrap_or_default();
        let receipt = travel(&heads, &reader, &inverse, &left)?;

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
        let notices = Vec::from_iter(journal.append_noting_damage(&entry)?.1);

        Ok(UndoReceipt {
            reversed: describe_entry(Some(&JsonValue::Object(target)), now() as f64),
            target_seq: seq,
            command,
            receipt,
            notices,
        })
    })
}

fn travel(
    heads: &HeadStore<'_>,
    reader: &StoreReader,
    to: &JsonObject,
    left: &JsonObject,
) -> Result<ApplyReceipt, CheckpointError> {
    let root = &reader.paths.root;
    apply_head_state(heads, &reader.heads, &reader.records, root, to, Some(left))
}

/// The heads that the last undo of the entry `seq` deleted.
fn deleted_by_undo(rows: &[JsonValue], seq: i64) -> Vec<String> {
    let text = |row: &JsonObject, key| row.get(key).and_then(JsonValue::as_str).map(str::to_owned);
    let mut undos = rows.iter().rev().filter_map(JsonValue::as_object);
    let undo = undos.find(|row| {
        text(row, "kind").as_deref() == Some("undo")
            && row.get("target_seq").and_then(JsonValue::as_int) == Some(seq)
    });
    let steps = undo.and_then(|row| row.get("receipt")?.as_object()?.get("applied")?.as_array());
    let steps = steps.into_iter().flatten().filter_map(JsonValue::as_object);
    let deleted = steps.filter(|step| text(step, "action").as_deref() == Some("deleted"));
    deleted.filter_map(|step| text(step, "head")).collect()
}

/// What [`redo`] hands back.
#[derive(Debug, Clone)]
pub struct RedoReceipt {
    pub reapplied: String,
    pub target_seq: i64,
    pub receipt: ApplyReceipt,
    pub notices: Vec<JsonObject>,
}

/// `redo()`: re-apply the most recently undone command. Under the
/// real store lock (`command: "redo"`): nothing undone →
/// `redo/nothing-to-redo`; a forward-less target → `redo/not-replayable`;
/// any real command since the rewind → `redo/stale` carrying {picker,
/// would_reapply, would_discard, intervening, why} — once a command has run
/// there is nothing legitimate left to re-apply. Otherwise apply the forward
/// snapshot and journal the redo row.
pub fn redo<F: VerbClock>(publisher: &Publisher, now: F) -> Result<RedoReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    with_history_lock(&root, publisher.rooted(), "redo", |lock| {
        let heads = HeadStore::new(publisher).with_now_epoch_ms(now.clone());
        let reader = StoreReader::from_authority(&root, publisher.rooted())?;
        let journal = CommandJournal::for_history(publisher, lock, now.clone())?;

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

        // ANTI-CRUTCH, THE REDO HALF: a redo is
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

        let inverse = target.as_object().and_then(|row| row.get("inverse"));
        let mut left = inverse
            .and_then(JsonValue::as_object)
            .cloned()
            .unwrap_or_default();
        // Redo makes a workspace's head again only if the undo deleted it. One that is
        // gone, but not by that, was left as the entry had it. One that is there is
        // held against what the undo left of it.
        let of = |state: &JsonObject| state.get("heads")?.as_object().cloned();
        let mut heads_left = of(&left).unwrap_or_default();
        let deleted = deleted_by_undo(&journal.scan_past_damage()?.rows, seq);
        for (name, was) in of(&forward).unwrap_or_default().iter() {
            if heads_left.get(name).is_none_or(JsonValue::is_null)
                && !deleted.iter().any(|head| head == name)
                && !heads.exists(name)?
            {
                heads_left.set(name, was.clone());
            }
        }
        left.set("heads", JsonValue::Object(heads_left));
        let receipt = travel(&heads, &reader, &forward, &left)?;

        let mut entry = JsonObject::new();
        entry.set("kind", JsonValue::from("redo"));
        entry.set("target_seq", JsonValue::Int(seq));
        entry.set("command", JsonValue::from(command.as_str()));
        entry.set(
            "summary",
            JsonValue::from(format!("redo: {summary}").as_str()),
        );
        entry.set("receipt", JsonValue::Object(receipt.to_json()));
        let notices = Vec::from_iter(journal.append_noting_damage(&entry)?.1);

        Ok(RedoReceipt {
            reapplied: describe_entry(Some(&target), now() as f64),
            target_seq: seq,
            receipt,
            notices,
        })
    })
}

// ---------------------------------------------------------------------------
// Shared helpers used by tests/conformance lanes
// ---------------------------------------------------------------------------

/// The `#headState(names)` snapshot shape:
/// `{heads: {name: full-head-json | null}, current}` — deduplicated via
/// first-seen order (the ECMAScript `Set`), absent names snapshotting null.
/// Delegates to the shared G3-OPS helper (ONE implementation).
pub fn head_state_snapshot(
    reader: &HeadStoreReader,
    _heads: &HeadStore<'_>,
    names: &[&str],
) -> Result<JsonObject, CheckpointError> {
    head_state(reader, names)
}

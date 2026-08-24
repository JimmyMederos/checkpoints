//! Travel — `undo`/`redo` and the inverse-snapshot machinery (G3-TRAVEL
//! lane, GATE3-INTERFACES.md §Gate 3 scope). Port of
//! `packages/checkpoint-engine/src/store.mjs`: [`undo`] (:758–792),
//! [`redo`] (:793–824), [`apply_head_state`] (#applyHeadState :854–884),
//! [`plan_head_state`] (:898–915), [`assert_targets_survive`]
//! (:917–985), and the snapshot shape (`#headState` :843–849, reused from
//! the shared G3-OPS helper [`crate::verbs::head_state`] — one
//! implementation, never two).
//!
//! # Snapshots over operations (store.mjs:826–842, BINDING rationale)
//!
//! Every journal entry carries `{heads: {name: full-head-json | null},
//! current}` inverse/forward rows and undo/redo apply STATE, never
//! hand-written ops. Three separate JS review rounds each found exactly one
//! forgotten effect in an operation vocabulary; recording state removes the
//! class of bug because nobody enumerates effects — only which head names a
//! command touched.
//!
//! # DECIDE → CHECK → WRITE (:854–884)
//!
//! [`apply_head_state`] reduces the whole snapshot to intended writes first
//! ([`plan_head_state`]), checks every target BEFORE any write
//! ([`assert_targets_survive`]), and only then writes. A guard inside the
//! write loop could refuse head two after head one was written — half a
//! reversal, no journal entry describing it. "Nothing was changed." is a
//! sentence the refusal can only say truthfully if it is structurally true.
//!
//! The plan decides from CURRENT on-disk state vs the snapshot:
//! existed-before-and-missing-now → recreate; missing-before-and-present-now
//! → delete; pointing-elsewhere → move (`reason: "undo"`); promotion flips
//! restored. The current pointer is restored only when it differs AND the
//! named head exists.
//!
//! # Crash seams: NONE INSIDE THE APPLICATION WINDOW (JS parity)
//!
//! The frozen engine has NO pause/crash points between the first and last
//! write of `#applyHeadState`. This port replicates that absence and adds
//! none either. That means undo/redo carry a KNOWN, UN-NAMED multi-write
//! window: a crash mid-application can leave some heads restored and others
//! not, with no journal entry (it appends last). The JS accepted this
//! because every step is idempotent-from-snapshot — re-running undo after
//! such a crash replays the same steps to the same fixed point. No seam was
//! invented here; if the conductor ever wants one, it is a ruling, not a
//! lane decision.
//!
//! # Conductor rulings pinned here
//!
//! - **Snapshot volatile metadata**: planning acts ONLY on
//!   `checkpoint_id`/`promoted`; a recreated head gets FRESH
//!   `created_at`/`updated_at` from the injected clock (JS parity —
//!   `create` stamps both fresh). The stored json's old timestamps are NOT
//!   resurrected. Pinned in tests/travel.rs
//!   (`fresh_timestamps_on_recreate`).
//! - **Resurrection notices are a DEPENDENCY GAP** (the OPS lane's D3
//!   shape): JS `#resurrectionNotices` runs `captureProvenance` over every
//!   revived tip (created/moved) and returns ENV-replay warnings in the
//!   receipt. Provenance capture is unwired in this rebuild, so the
//!   receipts carry the structured slot
//!   [`UndoReceipt::resurrection_tips`] / [`RedoReceipt::resurrection_tips`]
//!   — the names whose tips came back — and a later integration lane wires
//!   the provenance notices onto them.
//! - **Sweep receipts for `whyItIsGone`**:
//!   [`assert_targets_survive`] reads the answer off the collector's own
//!   receipts through checkpoint-integrity's exported
//!   `explain_missing_object`/`why_it_is_gone` (the DIFF lane's precedent).
//!   Bytes missing with NO receipt behind them are reported unexplained,
//!   never as retention doing its job — the refusal must not lie.
//!
//! # Scope notes
//!
//! - `load`'s `inverse: null` irreversibility is moot until Gate 4's load
//!   verb exists; `load` is deliberately NOT implemented here. The
//!   irreversible-entry path (`undo/irreversible`) is still reachable via
//!   any journal row without an `inverse`, and tested that way.
//! - Deliberately NOT guarded by [`assert_targets_survive`]: the
//!   snapshot's `current` pointer (:943–948) — making a head current cannot
//!   CREATE a dangle, and refusing would make an ordinary undo of a load
//!   impossible. Corrupt-but-present records are also out of scope
//!   (:953–960): the guard asks EXISTENCE (`records.has`, which rethrows an
//!   unreadable record rather than reporting it absent), never integrity.
//!
//! # Composition with the Gate-3 lock
//!
//! Like every mutating verb, [`undo`] and [`redo`] wrap their WHOLE body in
//! [`crate::lock::with_lock`] under command names `"undo"`/`"redo"`. Reads
//! stay lock-free.

use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::records::RecordStoreReader;
use checkpoint_integrity::receipts::{explain_missing_object, why_it_is_gone, StoreFs};

use crate::heads::{CreateOptions, HeadStore, MoveOptions};
use crate::journal::{assert_reversible, describe_entry, CommandJournal};
use crate::lock::with_lock;
use crate::publish::Publisher;
use crate::record::flatten;
use crate::verbs::{head_state, lock_notice_rows, VerbClock};

/// The `kind` [`explain_missing_object`] matches against for checkpoint
/// records (the JS `OBJECT_RECORD` value).
const RECORD_KIND: &str = "record";

// ---------------------------------------------------------------------------
// Planning (DECIDE): store.mjs:898–915
// ---------------------------------------------------------------------------

/// What one planned write would do (`step.action`). Names are the JS
/// strings — they surface verbatim in refusal details and receipt rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepAction {
    /// Head absent now, present in the snapshot: recreate it.
    Created,
    /// Head live at another tip: re-point it (`reason: "undo"`).
    Moved,
    /// Promotion flag flips on.
    Promoted,
    /// Promotion flag flips off.
    Unpromoted,
    /// Snapshot says null, head exists now: delete the name.
    Deleted,
}

impl StepAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            StepAction::Created => "created",
            StepAction::Moved => "moved",
            StepAction::Promoted => "promoted",
            StepAction::Unpromoted => "unpromoted",
            StepAction::Deleted => "deleted",
        }
    }
}

/// One intended write, decided ONCE so preflight and execution read the same
/// decisions (:898–902). `at` is the checkpoint the write would point at;
/// its PRESENCE is meaningful — a delete and a promotion name no checkpoint,
/// so there is nothing about them retention can have taken away (:911–913).
#[derive(Debug, Clone)]
pub struct Step {
    pub head: String,
    pub action: StepAction,
    pub at: Option<String>,
    /// The wanted head object for created/moved/promoted/unpromoted.
    pub wanted: Option<JsonObject>,
}

/// JS `Boolean(x)`: Null/false/0/"" falsy, everything else truthy
/// (including arrays and objects). Missing keys are `undefined` → false.
fn js_truthy(value: Option<&JsonValue>) -> bool {
    match value {
        None | Some(JsonValue::Null) => false,
        Some(JsonValue::Bool(b)) => *b,
        Some(JsonValue::Int(n)) => *n != 0,
        Some(JsonValue::Str(s)) => !s.is_empty(),
        Some(JsonValue::Array(_) | JsonValue::Object(_)) => true,
    }
}

/// WHAT RESTORING THIS SNAPSHOT WOULD DO, DECIDED ONCE (:898–915). Iterates
/// the snapshot's `heads` map deciding from CURRENT on-disk state:
///
/// - wanted `null` and the name exists now → [`StepAction::Deleted`];
/// - wanted an object and the name is missing → [`StepAction::Created`]
///   carrying the stored `checkpoint_id` as its target;
/// - wanted an object and the name is live: a differing `checkpoint_id`
///   plans a [`StepAction::Moved`]; a flipped promotion plans
///   [`StepAction::Promoted`]/[`StepAction::Unpromoted`] — BOTH checks run,
///   a move and a promotion can coexist for one head.
///
/// Only `checkpoint_id` and `promoted` are acted on; volatile metadata
/// (`created_at`/`updated_at`) never drives a step (conductor ruling).
pub fn plan_head_state(
    heads: &HeadStore<'_>,
    heads_reader: &HeadStoreReader,
    state: &JsonObject,
) -> Result<Vec<Step>, CheckpointError> {
    let mut steps = Vec::new();
    let empty = JsonObject::new();
    let wanted_heads = state
        .get("heads")
        .and_then(JsonValue::as_object)
        .unwrap_or(&empty);
    for (name, wanted) in wanted_heads.iter() {
        let exists = heads.exists(name)?;
        match wanted {
            JsonValue::Null => {
                if exists {
                    steps.push(Step {
                        head: name.to_string(),
                        action: StepAction::Deleted,
                        at: None,
                        wanted: None,
                    });
                }
            }
            wanted_obj @ JsonValue::Object(_) => {
                let wanted = wanted_obj.as_object().expect("matched above");
                if !exists {
                    steps.push(Step {
                        head: name.to_string(),
                        action: StepAction::Created,
                        at: wanted.get("checkpoint_id").and_then(js_string_owned),
                        wanted: Some(wanted.clone()),
                    });
                    continue;
                }
                let live = heads_reader.read(name).map_err(flatten)?;
                let live = live.as_object().ok_or_else(|| {
                    refusal(
                        "head/bad-shape",
                        "a head file must be a JSON object",
                        JsonObject::new(),
                    )
                })?;
                if live.get("checkpoint_id") != wanted.get("checkpoint_id") {
                    steps.push(Step {
                        head: name.to_string(),
                        action: StepAction::Moved,
                        at: wanted.get("checkpoint_id").and_then(js_string_owned),
                        wanted: Some(wanted.clone()),
                    });
                }
                if js_truthy(live.get("promoted")) != js_truthy(wanted.get("promoted")) {
                    steps.push(Step {
                        head: name.to_string(),
                        action: if js_truthy(wanted.get("promoted")) {
                            StepAction::Promoted
                        } else {
                            StepAction::Unpromoted
                        },
                        at: None,
                        wanted: Some(wanted.clone()),
                    });
                }
            }
            // A non-object, non-null wanted value is not producible by any
            // verb's snapshot; skip it exactly like the JS loop would treat
            // it as truthy-but-unusable... it would actually try to read
            // properties off it. Typed refusal instead (ambiguity register
            // posture: refuse rather than hand back garbage).
            _ => {
                return Err(refusal(
                    "head/bad-shape",
                    "a head-state snapshot's entries must be objects or null",
                    JsonObject::from([("head", JsonValue::from(name))]),
                ));
            }
        }
    }
    Ok(steps)
}

fn js_string_owned(value: &JsonValue) -> Option<String> {
    value.as_str().map(str::to_string)
}

// ---------------------------------------------------------------------------
// Preflight (CHECK): store.mjs:917–985
// ---------------------------------------------------------------------------

/// A REWIND NEVER POINTS A NAME AT BYTES THAT ARE GONE (:917–985). Runs
/// BEFORE any write: a step whose `at` checkpoint is absent from the records
/// refuses `rewind/retired-checkpoint`, naming {head, action, checkpoint,
/// retirement} and ending the sentence with "Nothing was changed."
///
/// Deliberately NOT guarded (see module doc §scope notes): `state.current`,
/// and corrupt-but-PRESENT records — the guard asks existence only
/// ([`RecordStoreReader::has`], which rethrows unreadable rather than
/// reporting absent), never integrity.
pub fn assert_targets_survive(
    steps: &[Step],
    records: &RecordStoreReader,
    store_root: &Path,
) -> Result<(), CheckpointError> {
    for step in steps {
        // A delete and a promotion name no checkpoint; nothing about them
        // retention can have taken away (:951).
        let Some(at) = &step.at else {
            continue;
        };
        let id = RecordId::new(at.clone())?;
        if records.has(&id).map_err(flatten)? {
            continue;
        }
        let gone = explain_missing_object(&StoreFs::open(store_root), store_root, RECORD_KIND, at);
        let recreated = step.action == StepAction::Created;
        return Err(refusal(
            "rewind/retired-checkpoint",
            format!(
                "\"{}\" would be {} checkpoint {} and that checkpoint is no longer in this \
                 store, so the reversal would leave \"{}\" pointing at nothing. {} Nothing \
                 was changed.",
                step.head,
                if recreated {
                    "re-created at"
                } else {
                    "moved to"
                },
                at.get(..12).unwrap_or(at),
                step.head,
                why_it_is_gone(&gone),
            ),
            JsonObject::from([
                ("head", JsonValue::from(step.head.as_str())),
                ("action", JsonValue::from(step.action.as_str())),
                ("checkpoint_id", JsonValue::from(at.as_str())),
                ("retirement", gone_value(&gone)),
                (
                    "why",
                    JsonValue::from(
                        "undo and redo restore a snapshot of head names; a name restored onto \
                         collected bytes is a save file that lists, opens at nothing, and roots \
                         the collector from a hole",
                    ),
                ),
                (
                    "recover",
                    JsonValue::from(
                        "the heavy surface is the one that navigates: `checkpoint heads` lists \
                         every save file that still exists and `checkpoint journal --all` shows \
                         the whole history. Retired undo history cannot be re-entered — what a \
                         head still names is kept forever, and that is what is left to choose \
                         from.",
                    ),
                ),
            ]),
        ));
    }
    Ok(())
}

/// The `retirement` detail row: the sweep receipt's own fields (JS passes
/// the explanation object through).
fn gone_value(gone: &checkpoint_integrity::receipts::GoneExplanation) -> JsonValue {
    let mut row = JsonObject::new();
    row.set("state", JsonValue::from(gone.state));
    row.set(
        "run",
        match &gone.run {
            Some(run) => JsonValue::from(run.as_str()),
            None => JsonValue::Null,
        },
    );
    row.set("at", gone.at.clone());
    row.set("reason", gone.reason.clone());
    if let Some(detail) = &gone.detail {
        row.set("detail", JsonValue::from(detail.as_str()));
    }
    JsonValue::Object(row)
}

// ---------------------------------------------------------------------------
// Application (WRITE): store.mjs:854–884
// ---------------------------------------------------------------------------

/// One applied change as journaled/receipted (`{head, action[, at]}`; the
/// current-pointer restore renders as `{head, action: "loaded"}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedStep {
    pub head: String,
    pub action: &'static str,
    pub at: Option<String>,
}

/// The `#applyHeadState` receipt: `{applied, current}` — what the JS stores
/// in the undo/redo journal row's `receipt` field.
#[derive(Debug, Clone)]
pub struct ApplyReceipt {
    pub applied: Vec<AppliedStep>,
    pub current: Option<String>,
}

impl ApplyReceipt {
    pub fn to_json(&self) -> JsonObject {
        let mut applied = Vec::with_capacity(self.applied.len());
        for step in &self.applied {
            let mut row = JsonObject::new();
            row.set("head", JsonValue::from(step.head.as_str()));
            row.set("action", JsonValue::from(step.action));
            if let Some(at) = &step.at {
                row.set("at", JsonValue::from(at.as_str()));
            }
            applied.push(JsonValue::Object(row));
        }
        let mut receipt = JsonObject::new();
        receipt.set("applied", JsonValue::Array(applied));
        receipt.set(
            "current",
            match &self.current {
                Some(current) => JsonValue::from(current.as_str()),
                None => JsonValue::Null,
            },
        );
        receipt
    }
}

/// Restore a head-state snapshot — the ONLY thing undo and redo ever do
/// (:854–884). DECIDE ([`plan_head_state`]) → CHECK
/// ([`assert_targets_survive`], before ANY write) → WRITE: create/move/
/// delete/set_promoted through [`HeadStore`], then set_current iff the
/// snapshot names a current head that exists and differs.
///
/// Recreated heads get FRESH timestamps (conductor ruling); moves ride
/// `reason: "undo"`.
pub fn apply_head_state(
    heads: &HeadStore<'_>,
    heads_reader: &HeadStoreReader,
    records: &RecordStoreReader,
    store_root: &Path,
    state: &JsonObject,
) -> Result<ApplyReceipt, CheckpointError> {
    let steps = plan_head_state(heads, heads_reader, state)?;
    assert_targets_survive(&steps, records, store_root)?;

    let mut applied = Vec::new();
    let empty_wanted = JsonObject::new();
    for step in &steps {
        match step.action {
            StepAction::Deleted => {
                heads.delete(&step.head)?;
            }
            StepAction::Created => {
                let wanted = step.wanted.as_ref().unwrap_or(&empty_wanted);
                let at = step.at.as_deref().unwrap_or_default();
                heads.create(
                    &step.head,
                    at,
                    &CreateOptions {
                        promoted: js_truthy(wanted.get("promoted")),
                        forked_from: wanted.get("forked_from").and_then(JsonValue::as_str),
                    },
                )?;
            }
            StepAction::Moved => {
                heads.move_head(
                    &step.head,
                    step.at.as_deref().unwrap_or_default(),
                    &MoveOptions { reason: "undo" },
                )?;
            }
            StepAction::Promoted | StepAction::Unpromoted => {
                let wanted = step.wanted.as_ref().unwrap_or(&empty_wanted);
                heads.set_promoted(&step.head, js_truthy(wanted.get("promoted")))?;
            }
        }
        applied.push(AppliedStep {
            head: step.head.clone(),
            action: step.action.as_str(),
            at: step.at.clone(),
        });
    }

    // MUTANT:snapshot-drops-current analog: restore the pointer LAST, only
    // when it differs and the target exists (:872–877). Deliberately NOT
    // part of assert_targets_survive (module doc §scope notes).
    let mut current_now = heads.current()?;
    if let Some(current) = state.get("current").and_then(JsonValue::as_str) {
        if !current.is_empty() && heads.exists(current)? && current_now.as_deref() != Some(current)
        {
            heads.set_current(current)?;
            applied.push(AppliedStep {
                head: current.to_string(),
                action: "loaded",
                at: None,
            });
        }
    }
    current_now = heads.current()?;
    Ok(ApplyReceipt {
        applied,
        current: current_now,
    })
}

/// The names whose tips a rewind REVIVED (created/moved rows) — the
/// structured slot the later provenance-integration lane hangs ENV-replay
/// notices on (conductor ruling; see module doc §dependency gap).
fn resurrection_tips(applied: &[AppliedStep]) -> Vec<String> {
    applied
        .iter()
        .filter(|step| matches!(step.action, "created" | "moved"))
        .map(|step| step.head.clone())
        .collect()
}

// ---------------------------------------------------------------------------
// undo / redo: store.mjs:758–824
// ---------------------------------------------------------------------------

/// What [`undo`] hands back — the JS return shape `{reversed, target_seq,
/// command, receipt, notices}` plus the conductor-ruled
/// `resurrection_tips` slot (provenance wiring pending; module doc).
#[derive(Debug, Clone)]
pub struct UndoReceipt {
    /// `describeEntry(target)` rendering — "<summary> (<age>) ago".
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
            notices: lock_notice_rows(lock),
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
            notices: lock_notice_rows(lock),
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
    heads: &HeadStore<'_>,
    names: &[&str],
) -> Result<JsonObject, CheckpointError> {
    head_state(reader, heads, names)
}

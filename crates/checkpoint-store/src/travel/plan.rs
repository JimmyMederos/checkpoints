use std::collections::{HashMap, HashSet};
use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::heads::is_workspace_head;
use checkpoint_format::{js_string_or_undefined, CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::records::RecordStoreReader;
use checkpoint_integrity::receipts::{explain_missing_object, why_it_is_gone, StoreFs};

use crate::heads::HeadStore;
use crate::record::flatten;

/// The `kind` [`explain_missing_object`] matches against for checkpoint
/// records.
const RECORD_KIND: &str = "record";

// ---------------------------------------------------------------------------
// Planning (DECIDE)
// ---------------------------------------------------------------------------

/// What one planned write would do (`step.action`). The names are
/// strings that surface verbatim in refusal details and receipt rows.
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
    /// A workspace's head that has newer saves: nothing is written. `at` is where
    /// it would have gone, and `None` that it would have been deleted.
    Kept,
    /// A workspace's head that the act left and that is gone since: its saves had
    /// their time, or somebody deleted it. It is not made again. `at` as for `Kept`.
    Absent,
}

impl StepAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            StepAction::Created => "created",
            StepAction::Moved => "moved",
            StepAction::Promoted => "promoted",
            StepAction::Unpromoted => "unpromoted",
            StepAction::Deleted => "deleted",
            StepAction::Kept => "kept",
            StepAction::Absent => "absent",
        }
    }
}

/// One intended write, decided ONCE so preflight and execution read the same
/// decisions. `at` is the checkpoint the write would point at;
/// its PRESENCE is meaningful — a delete and a promotion name no checkpoint,
/// so there is nothing about them retention can have taken away.
#[derive(Debug, Clone)]
pub struct Step {
    pub head: String,
    pub action: StepAction,
    pub at: Option<String>,
    /// The wanted head object for created/moved/promoted/unpromoted.
    pub wanted: Option<JsonObject>,
}

/// ECMAScript `Boolean(x)`: Null/false/0/"" falsy, everything else truthy
/// (including arrays and objects). Missing keys are `undefined` → false.
pub(super) fn js_truthy(value: Option<&JsonValue>) -> bool {
    checkpoint_format::js_truthy_or_undefined(value)
}

/// WHAT RESTORING THIS SNAPSHOT WOULD DO, DECIDED ONCE. Iterates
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
/// (`created_at`/`updated_at`) never drives a step.
///
/// `left` is the state that the reversed act left (for undo, the entry's
/// `forward`; for redo, its `inverse`), or `None` to restore `state` whatever is
/// there now. `ckpt protect` saves onto a workspace's head without a journal row,
/// so such a head that is not where the act left it is [`StepAction::Kept`]: moved,
/// it would leave those saves without a name. One that is gone is
/// [`StepAction::Absent`]. The other heads of the snapshot stay
/// too then. They are the rescues that the act made for that head, and what they
/// name has no other.
pub fn plan_head_state(
    heads: &HeadStore<'_>,
    heads_reader: &HeadStoreReader,
    state: &JsonObject,
    left: Option<&JsonObject>,
) -> Result<Vec<Step>, CheckpointError> {
    let mut steps = Vec::new();
    let empty = JsonObject::new();
    let wanted_heads = state
        .get("heads")
        .and_then(JsonValue::as_object)
        .unwrap_or(&empty);
    if heads.folds_head_case() {
        // A lookup cannot detect two aliases if both names are absent. The
        // head schema is ASCII, so compare the spellings that will be live,
        // including the current pointer. A null entry removes that name
        // and cannot collide with a surviving name.
        let mut spellings = HashMap::new();
        let current = snapshot_current(state);
        let live = wanted_heads
            .iter()
            .filter_map(|(name, wanted)| wanted.as_object().map(|_| name));
        for name in live.chain(current) {
            if let Some(other) = spellings.insert(name.to_ascii_lowercase(), name) {
                if other != name {
                    return Err(refusal(
                        "head/name-alias",
                        format!("snapshot head {name:?} aliases {other:?} on this filesystem"),
                        JsonObject::from([
                            ("name", JsonValue::from(name)),
                            ("alias_of", JsonValue::from(other)),
                        ]),
                    ));
                }
            }
        }
    }
    let mut kept = HashSet::new();
    for name in wanted_heads.keys().filter(|_| left.is_some()) {
        let was = left.and_then(|left| left.get("heads")?.as_object()?.get(name)?.as_object());
        let live = match heads.exists(name)? {
            true => Some(heads_reader.read(name).map_err(flatten)?),
            false => None,
        };
        let live = live.as_ref().and_then(JsonValue::as_object);
        if is_workspace_head(name, live.or(was).unwrap_or(&empty))
            && tip_in(left, name) != live.and_then(|live| live.get("checkpoint_id"))
        {
            kept.insert(name);
        }
    }
    for (name, wanted) in wanted_heads.iter() {
        let exists = heads.exists(name)?;
        if kept.contains(name) {
            // An act that moved nothing, such as a promotion, has nothing to say.
            if !exists || wanted.is_null() || tip_in(Some(state), name) != tip_in(left, name) {
                steps.push(Step {
                    head: name.to_string(),
                    action: match exists {
                        true => StepAction::Kept,
                        false => StepAction::Absent,
                    },
                    at: tip_in(Some(state), name).and_then(|id| Some(id.as_str()?.to_owned())),
                    wanted: None,
                });
                continue;
            }
        } else if !kept.is_empty() {
            continue;
        }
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
                    let at = required_checkpoint_id(wanted)?;
                    steps.push(Step {
                        head: name.to_string(),
                        action: StepAction::Created,
                        at: Some(at),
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
                if live.get("checkpoint_id") != wanted.get("checkpoint_id") && kept.is_empty() {
                    let at = required_checkpoint_id(wanted)?;
                    steps.push(Step {
                        head: name.to_string(),
                        action: StepAction::Moved,
                        at: Some(at),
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
            // verb's snapshot. Typed refusal instead: refuse rather than
            // hand back garbage.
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

/// Where head `name` is in the snapshot `state`.
fn tip_in<'a>(state: Option<&'a JsonObject>, name: &str) -> Option<&'a JsonValue> {
    let head = state?.get("heads")?.as_object()?.get(name)?;
    head.as_object()?.get("checkpoint_id")
}

pub(super) fn snapshot_current(state: &JsonObject) -> Option<&str> {
    state
        .get("current")
        .and_then(JsonValue::as_str)
        .filter(|name| !name.is_empty())
}

/// A create/move cannot enter the plan without a canonical record identity.
/// Keeping this in DECIDE makes malformed later entries abort before an
/// earlier valid step can be written.
fn required_checkpoint_id(wanted: &JsonObject) -> Result<String, CheckpointError> {
    let value = wanted.get("checkpoint_id");
    let Some(text) = value.and_then(JsonValue::as_str) else {
        return Err(refusal(
            "record/bad-id",
            format!("not a checkpoint id: {}", js_string_or_undefined(value)),
            JsonObject::from([("id", value.cloned().unwrap_or(JsonValue::Null))]),
        ));
    };
    RecordId::new(text.to_string()).map(RecordId::into_string)
}

// ---------------------------------------------------------------------------
// Preflight (CHECK)
// ---------------------------------------------------------------------------

/// A REWIND NEVER POINTS A NAME AT BYTES THAT ARE GONE. Runs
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
        // retention can have taken away. A head that stays goes nowhere.
        let stays = matches!(step.action, StepAction::Kept | StepAction::Absent);
        let Some(at) = step.at.as_ref().filter(|_| !stays) else {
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
                        "Inspect this store's heads and full journal to choose a checkpoint \
                         that a head still reaches. Retired undo history cannot be recovered \
                         from this store.",
                    ),
                ),
            ]),
        ));
    }
    Ok(())
}

/// The `retirement` detail row: the sweep receipt's own fields (the
/// explanation object passes through).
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

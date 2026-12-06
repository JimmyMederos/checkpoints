use std::path::Path;

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::records::RecordStoreReader;

use crate::heads::{CreateOptions, HeadStore, MoveOptions};

use super::plan::{
    assert_targets_survive, js_truthy, plan_head_state, snapshot_current, StepAction,
};

/// One applied change as journaled/receipted (`{head, action[, at]}`; the
/// current-pointer restore renders as `{head, action: "loaded"}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedStep {
    pub head: String,
    pub action: &'static str,
    pub at: Option<String>,
}

/// The apply-head-state receipt: `{applied, current}` — what is stored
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
/// DECIDE ([`plan_head_state`]) → CHECK
/// ([`assert_targets_survive`], before ANY write) → WRITE: create/move/
/// delete/set_promoted through [`HeadStore`], then set_current iff the
/// snapshot names a current head that exists and differs.
///
/// Recreated heads get FRESH timestamps; moves ride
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
    let mut current_now = heads.current()?;
    let mut set_current = None;
    if let Some(current) = snapshot_current(state) {
        // Ask about the spelling even if no pointer change would be needed.
        // Resolve existence against the plan before applying any of it.
        let exists_after = match steps.iter().find(|step| step.head == current) {
            Some(step) => step.action != StepAction::Deleted,
            None => match heads.exists(current) {
                // After a forced deletion the old current spelling can be
                // dangling. If its only alias is being removed by this
                // replay, it will still be absent when the pointer is set.
                Err(error)
                    if error.code == "head/name-alias"
                        && heads.folds_head_case()
                        && steps.iter().any(|step| {
                            step.action == StepAction::Deleted
                                && step.head.eq_ignore_ascii_case(current)
                        }) =>
                {
                    false
                }
                exists => exists?,
            },
        };
        if exists_after && current_now.as_deref() != Some(current) {
            set_current = Some(current);
        }
    }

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
                        // The snapshot carries the raw head; replay the
                        // rescue stamp so undo/redo cannot launder a rescue
                        // head into an unbounded user head.
                        rescue: wanted.get("rescue") == Some(&JsonValue::Bool(true)),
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

    // MUTANT:snapshot-drops-current analog: apply the planned pointer last.
    if let Some(current) = set_current {
        heads.set_current(current)?;
        current_now = Some(current.to_string());
        applied.push(AppliedStep {
            head: current.to_string(),
            action: "loaded",
            at: None,
        });
    }
    Ok(ApplyReceipt {
        applied,
        current: current_now,
    })
}

/// The names whose tips a rewind REVIVED (created/moved rows) — the
/// structured slot ENV-replay
/// notices hang on (see module doc).
pub(super) fn resurrection_tips(applied: &[AppliedStep]) -> Vec<String> {
    applied
        .iter()
        .filter(|step| matches!(step.action, "created" | "moved"))
        .map(|step| step.head.clone())
        .collect()
}

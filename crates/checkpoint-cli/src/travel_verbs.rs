//! Private CLI adaptation for the light travel verbs.
//!
//! Store travel owns every mutable fact and decision. These modules only open
//! the store, invoke the typed engine, and project its result onto the
//! CLI JSON/text surface.

mod files;
mod redo;
mod undo;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_store::travel::ApplyReceipt;

pub(crate) use redo::cmd_redo;
pub(crate) use undo::cmd_undo;

fn receipt_json(receipt: &ApplyReceipt) -> JsonValue {
    JsonValue::Object(receipt.to_json())
}

/// `done`, or that nothing was, and each workspace's head that stays as it is.
fn headlines(done: &str, act: &str, receipt: &ApplyReceipt) -> Vec<String> {
    let stays: Vec<_> = receipt
        .applied
        .iter()
        .filter(|s| ["kept", "absent"].contains(&s.action))
        .collect();
    let nothing = !stays.is_empty() && stays.len() == receipt.applied.len();
    let not = if nothing { "not " } else { "" };
    let mut lines = vec![format!("{not}{done}: {act}")];
    lines.extend(stays.iter().map(|step| {
        let head = &step.head;
        let instead = step.at.as_ref().map_or("been deleted".to_owned(), |at| {
            let id = at.get(..12).unwrap_or(at);
            format!("gone to checkpoint {id}: `ckpt fork {id} --yes` gives that a head")
        });
        match (step.action, &step.at) {
            ("absent", None) => format!("{head} is gone already"),
            ("absent", _) => {
                format!("{head} is gone, and is not made again. It would have {instead}")
            }
            _ => format!("{head} has newer saves, so it stays. It would have {instead}"),
        }
    }));
    lines
}

fn notices_json(notices: Vec<JsonObject>) -> JsonValue {
    JsonValue::Array(notices.into_iter().map(JsonValue::Object).collect())
}

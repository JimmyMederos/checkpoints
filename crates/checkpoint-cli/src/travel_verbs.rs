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

fn notices_json(notices: Vec<JsonObject>) -> JsonValue {
    JsonValue::Array(notices.into_iter().map(JsonValue::Object).collect())
}

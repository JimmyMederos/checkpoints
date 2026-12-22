//! Private CLI adaptation for the light travel verbs.
//!
//! Store travel owns every mutable fact and decision. These modules only open
//! the store, invoke the typed engine, and project its result onto the
//! CLI JSON/text surface.

mod redo;
mod undo;

use checkpoint_format::JsonValue;
use checkpoint_store::travel::ApplyReceipt;

pub(crate) use redo::cmd_redo;
pub(crate) use undo::cmd_undo;

fn receipt_json(receipt: &ApplyReceipt) -> JsonValue {
    JsonValue::Object(receipt.to_json())
}

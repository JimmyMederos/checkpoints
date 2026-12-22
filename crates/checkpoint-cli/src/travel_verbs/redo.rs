use std::io::Write;

use checkpoint_format::canonical::stringify_json;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_store::{redo, Publisher};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::mutations::now_epoch_ms;
use crate::store::CliError;

use super::{notices_json, receipt_json};

pub(crate) fn cmd_redo(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let opened = crate::store::resolve_store(parsed)?;
    // Held to the end of the command: no restore starts under it.
    let restore_hold = checkpoint_verbs::interrupted::refuse_while_restore_open(
        &opened.root,
        "head/interrupted-restore-present",
    )?;
    let publisher = Publisher::from_authority(&opened.root, restore_hold.store())?;
    let outcome = redo(&publisher, now_epoch_ms)?;
    let receipt = receipt_json(&outcome.receipt);
    let payload = JsonValue::Object(JsonObject::from([
        ("reapplied", JsonValue::from(outcome.reapplied.as_str())),
        ("target_seq", JsonValue::Int(outcome.target_seq)),
        ("receipt", receipt.clone()),
        ("notices", notices_json(outcome.notices)),
        ("files_changed", JsonValue::Bool(false)),
    ]));
    let mut lines = super::headlines("redone", &outcome.reapplied, &outcome.receipt);
    lines.push(format!("receipt: {}", stringify_json(&receipt)?));
    lines.push("files were not changed: redo moves heads only".to_string());
    emit(parsed, &payload, &lines, stdout)?;
    Ok(0)
}

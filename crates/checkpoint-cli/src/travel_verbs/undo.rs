use std::io::Write;

use checkpoint_format::canonical::stringify_json;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_store::{undo, Publisher};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::mutations::now_epoch_ms;
use crate::store::CliError;

use super::{notices_json, receipt_json};

pub(crate) fn cmd_undo(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let opened = crate::store::resolve_store(parsed)?;
    // Held to the end of the command: no restore starts under it.
    let restore_hold = checkpoint_verbs::interrupted::refuse_while_restore_open(
        &opened.root,
        "head/interrupted-restore-present",
    )?;
    let publisher = Publisher::from_authority(&opened.root, restore_hold.store())?;
    let outcome = undo(&publisher, now_epoch_ms, parsed.flag_bool("escalate"))?;
    let receipt = receipt_json(&outcome.receipt);
    let mut payload = JsonObject::from([
        ("reversed", JsonValue::from(outcome.reversed.as_str())),
        ("target_seq", JsonValue::Int(outcome.target_seq)),
        ("command", JsonValue::from(outcome.command.as_str())),
        ("receipt", receipt.clone()),
        ("notices", notices_json(outcome.notices)),
    ]);
    let mut lines = super::headlines("undone", &outcome.reversed, &outcome.receipt);
    lines.push(format!("receipt: {}", stringify_json(&receipt)?));
    super::files::after_undo(
        parsed,
        &opened.store,
        &outcome.command,
        outcome.target_seq,
        &mut payload,
        &mut lines,
    );
    emit(parsed, &JsonValue::Object(payload), &lines, stdout)?;
    Ok(0)
}

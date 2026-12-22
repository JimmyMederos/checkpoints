use std::io::Write;

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_store::{overwrite_head, OverwriteArgs, Publisher};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::mutations::now_epoch_ms;
use crate::store::CliError;

pub(crate) fn cmd_overwrite(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let opened = crate::store::resolve_store(parsed)?;
    // Held to the end of the command: no restore starts under it.
    let restore_hold = checkpoint_verbs::interrupted::refuse_while_restore_open(
        &opened.root,
        "head/interrupted-restore-present",
    )?;
    let target = parsed
        .positional
        .get(1)
        .filter(|target| !target.is_empty())
        .ok_or_else(|| {
            refusal(
                "cli/usage",
                "usage: ckpt overwrite <head> <checkpoint-or-head>",
                JsonObject::new(),
            )
        })?;
    let name = &parsed.positional[0];
    let publisher = Publisher::from_authority(&opened.root, restore_hold.store())?;
    let receipt = overwrite_head(
        &publisher,
        now_epoch_ms,
        &OverwriteArgs::new(name, target, parsed.flag_bool("yes")),
    )?;
    let payload = JsonValue::Object(JsonObject::from([
        ("head", JsonValue::Object(receipt.head.clone())),
        ("from", receipt.from.to_json()),
        (
            "previous_checkpoint_id",
            JsonValue::from(receipt.previous_checkpoint_id.as_str()),
        ),
        (
            "rescue_head",
            JsonValue::Object(receipt.rescue_head.clone()),
        ),
        (
            "notices",
            JsonValue::Array(receipt.notices.into_iter().map(JsonValue::Object).collect()),
        ),
    ]));
    let lines = vec![format!(
        "{name} now points at {} (was {}, still reachable)",
        receipt.from.id.chars().take(8).collect::<String>(),
        receipt
            .previous_checkpoint_id
            .chars()
            .take(8)
            .collect::<String>()
    )];
    emit(parsed, &payload, &lines, stdout)?;
    Ok(0)
}

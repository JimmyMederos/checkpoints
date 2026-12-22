use std::io::Write;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_store::{fork, ForkArgs, Publisher};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::mutations::now_epoch_ms;
use crate::store::CliError;

pub(crate) fn cmd_fork(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let opened = crate::store::resolve_store(parsed)?;
    // Held to the end of the command: no restore starts under it.
    let restore_hold = checkpoint_verbs::interrupted::refuse_while_restore_open(
        &opened.root,
        "head/interrupted-restore-present",
    )?;
    let publisher = Publisher::from_authority(&opened.root, restore_hold.store())?;
    let target = parsed.positional.first().map(String::as_str);
    let new_name = parsed.positional.get(1).map(String::as_str);
    let receipt = fork(
        &publisher,
        now_epoch_ms,
        &ForkArgs {
            at_record: target.unwrap_or(""),
            new_name,
            set_current: parsed.flag_bool("load"),
            confirm: parsed.flag_bool("yes"),
            rescue: false,
        },
    )?;

    let payload = JsonValue::Object(JsonObject::from([
        ("head", JsonValue::Object(receipt.head.clone())),
        ("from", receipt.from.to_json()),
        ("loaded", JsonValue::Bool(receipt.loaded)),
        ("named", JsonValue::from(receipt.named)),
        (
            "notices",
            JsonValue::Array(receipt.notices.into_iter().map(JsonValue::Object).collect()),
        ),
    ]));
    let raw_target = target.unwrap_or("current head");
    let name = receipt
        .head
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let serial = receipt.from.id.chars().take(8).collect::<String>();
    let mut lines = vec![format!(
        "forked {raw_target} -> head {name} at {serial}{}",
        if receipt.loaded {
            " (now the current head)"
        } else {
            ""
        }
    )];
    if receipt.named == "default" {
        lines.push("(name carries its provenance: forked-from serial + date)".to_string());
    }
    emit(parsed, &payload, &lines, stdout)?;
    Ok(0)
}

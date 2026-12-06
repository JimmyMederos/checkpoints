use std::io::Write;

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_reconcile::restore_command::{render, with_recovery_store, Destination};
use checkpoint_store::{delete_head, Publisher};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::mutations::now_epoch_ms;
use crate::store::CliError;

pub(crate) fn cmd_delete(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let (opened, _) = crate::open(parsed)?;
    // Held to the end of the command: no restore starts under it.
    let restore_hold = checkpoint_verbs::interrupted::refuse_while_restore_open(
        &opened.root,
        "head/interrupted-restore-present",
    )?;
    let name = parsed
        .positional
        .first()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            refusal(
                "cli/usage",
                "usage: ckpt delete <head> [--force]",
                JsonObject::new(),
            )
        })?;
    let publisher = Publisher::from_authority(&opened.root, restore_hold.store())?;
    let receipt = delete_head(&publisher, now_epoch_ms, name, parsed.flag_bool("force"))?;
    let payload = JsonValue::Object(JsonObject::from([
        ("deleted", JsonValue::Object(receipt.deleted.clone())),
        (
            "freed_bytes_after_retention",
            receipt.freed_bytes_after_retention.clone(),
        ),
        ("safety_net", JsonValue::from(receipt.safety_net)),
        (
            "notices",
            JsonValue::Array(receipt.notices.into_iter().map(JsonValue::Object).collect()),
        ),
    ]));
    let id = receipt
        .deleted
        .get("checkpoint_id")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let deleted_name = receipt
        .deleted
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let collectible = receipt
        .freed_bytes_after_retention
        .as_int()
        .map(|value| bytes(value as f64))
        .unwrap_or_else(|| "unknown".to_string());
    let retention_gate = "once no other head or recent undo history reaches it";
    let retention = if cfg!(target_os = "macos") {
        format!("{collectible} may become collectible {retention_gate}")
    } else {
        with_recovery_store(&opened.root, || {
            render("gc", None, None, &["--yes"], Destination::default())
                .describe(|code| format!("{collectible} can be freed by {code} {retention_gate}"))
        })
    };
    let lines = vec![
        format!(
            "deleted head {deleted_name} (was at {})",
            &id[..id.len().min(8)]
        ),
        retention,
        receipt.safety_net.to_string(),
    ];
    emit(parsed, &payload, &lines, stdout)?;
    Ok(0)
}

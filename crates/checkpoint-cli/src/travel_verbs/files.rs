//! What `undo` says about the files, which it never touches.

use std::path::PathBuf;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::lanes::{open_lane, FILES_LANE};
use checkpoint_history::store::StoreReader;
use checkpoint_reconcile::restore_command::{render, with_recovery_store, Destination, Root};

use crate::args::ParsedArgs;

/// The copy of the files from before a `load`.
struct Copy {
    checkpoint: String,
    /// The directory it was saved from, when that is a directory this command
    /// knows of.
    root: Option<PathBuf>,
}

/// The copy that the load of the journal row `seq` made, as that row says it
/// (`files_before`), or why there is none. No other row is asked: the one
/// before it can be another load's, that never changed a file, or a save of
/// somebody else's.
fn copy_of(parsed: &ParsedArgs, store: &StoreReader, seq: i64) -> Result<Copy, String> {
    let unknown = |why: &str| {
        format!(
            "{why}. `ckpt heads --all` lists every copy that a load made (`pre-load-*`), and \
             `ckpt log <head>` says when"
        )
    };
    let rows = store.journal.entries().unwrap_or_default();
    let before = rows
        .iter()
        .filter_map(JsonValue::as_object)
        .find(|row| row.get("seq").and_then(JsonValue::as_int) == Some(seq))
        .and_then(|row| row.get("files_before"))
        .and_then(JsonValue::as_object);
    let said = |key: &str| before.and_then(|before| before.get(key)?.as_str());
    let rescue = match (said("state"), said("rescue_ref")) {
        (Some("saved"), Some(rescue)) => rescue,
        (Some("none"), _) => return Err(
            "the directory held no files that ckpt saves when the load began, so the load made \
                 no copy"
                .to_string(),
        ),
        (Some("untouched"), _) => return Err("the load changed no files".to_string()),
        _ => {
            return Err(unknown(
                "the load was made by an older ckpt, which did not record its copy",
            ))
        }
    };
    // `<head>@<serial>`: the head can have moved since, the checkpoint cannot.
    let serial = rescue.rsplit_once('@').map_or(rescue, |(_, serial)| serial);
    let copy = || {
        let id = store.records.resolve(serial).ok()?;
        let record = store.records.read_if_present(&id).ok()?.record?;
        let files = open_lane(&store.blobs, &store.registry, &record, FILES_LANE).ok()?;
        let from = files
            .payload
            .as_object()?
            .get("root_id")?
            .as_str()?
            .to_string();
        let root = [
            crate::store::default_tree_root(parsed).ok(),
            std::env::current_dir().ok(),
            store.paths.root.parent().map(PathBuf::from),
        ]
        .into_iter()
        .flatten()
        .find(|dir| checkpoint_capture::root_identity(dir) == from);
        Some(Copy {
            checkpoint: serial.to_string(),
            root,
        })
    };
    copy().ok_or_else(|| {
        unknown(&format!(
            "the load saved them as {rescue}, which cannot be read from the store any more"
        ))
    })
}

/// Add what `undo` of `command` (the journal row `seq`) did to the files:
/// nothing. After a `load` that is not what a person expects, so it names the
/// command that brings the files back: `restore-files`, which moves no head.
/// (`load` of the copy's head would leave the next saves on that head.)
pub(super) fn after_undo(
    parsed: &ParsedArgs,
    store: &StoreReader,
    command: &str,
    seq: i64,
    payload: &mut JsonObject,
    lines: &mut Vec<String>,
) {
    payload.set("files_changed", JsonValue::Bool(false));
    lines.push("files were not changed: undo moves heads only".to_string());
    if command != "load" {
        return;
    }
    let copy = copy_of(parsed, store, seq);
    let command = copy.as_ref().ok().map(|copy| {
        let root = match &copy.root {
            Some(root) => Root::Explicit(root),
            None => Root::Template("<the directory that was loaded>"),
        };
        let destination = Destination {
            root: Some(root),
            ..Destination::default()
        };
        // No --yes: it shows the plan first, as every such command does.
        with_recovery_store(&store.paths.root, || {
            render(
                "restore-files",
                Some(&copy.checkpoint),
                None,
                &[],
                destination,
            )
        })
    });
    lines.push(match (&command, &copy) {
        (Some(command), _) => command.describe(|code| {
            format!(
                "the directory still holds what the load wrote. To go back to the files from \
                 before it: {code} shows what would change, and with --yes added does it (the \
                 current head stays as it is)"
            )
        }),
        (None, Err(why)) => format!("no copy of the files from before the load is named: {why}"),
        (None, Ok(_)) => unreachable!("a copy has a command"),
    });
    // One that has a blank to fill in is no command to run.
    let exact = command
        .as_ref()
        .filter(|_| copy.as_ref().is_ok_and(|copy| copy.root.is_some()))
        .and_then(|command| command.copyable());
    let reason = match &copy {
        Err(why) => Some(why.as_str()),
        Ok(_) if exact.is_none() => Some("the directory that was loaded is not known"),
        Ok(_) => None,
    };
    let text = |value: Option<&str>| value.map_or(JsonValue::Null, JsonValue::from);
    let checkpoint = copy.as_ref().ok().map(|copy| copy.checkpoint.as_str());
    payload.set(
        "before_load",
        JsonValue::Object(JsonObject::from([
            ("checkpoint", text(checkpoint)),
            ("command", text(exact)),
            ("reason", text(reason)),
        ])),
    );
}

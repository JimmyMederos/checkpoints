//! Private CLI adaptation for the light travel verbs.
//!
//! Store travel owns every mutable fact and decision. These modules only open
//! the store, invoke the typed engine, and project its result onto the
//! CLI JSON/text surface.

mod redo;
mod undo;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::store::StoreReader;
use checkpoint_reconcile::restore_command::{render, with_recovery_store, Destination, Root};
use checkpoint_store::travel::ApplyReceipt;

pub(crate) use redo::cmd_redo;
pub(crate) use undo::cmd_undo;

fn receipt_json(receipt: &ApplyReceipt) -> JsonValue {
    JsonValue::Object(receipt.to_json())
}

fn notices_json(notices: Vec<JsonObject>) -> JsonValue {
    JsonValue::Array(notices.into_iter().map(JsonValue::Object).collect())
}

/// The tree from before a `load`: what its rescue saved.
struct BeforeLoad {
    checkpoint: String,
    /// The directory it was saved from, when that is a directory this command
    /// knows of.
    root: Option<std::path::PathBuf>,
}

/// Find the rescue of the load that the journal row `seq` records. The rescue
/// is journaled first, as a save onto its own `pre-load-*` head; one before an
/// earlier load is that load's.
fn before_load(
    parsed: &crate::args::ParsedArgs,
    store: &StoreReader,
    seq: i64,
) -> Option<BeforeLoad> {
    let rows = store.journal.entries().ok()?;
    let row = |value: &JsonValue, key: &str| value.as_object()?.get(key).cloned();
    let is = |value: &JsonValue, command: &str| {
        row(value, "command").is_some_and(|said| said.as_str() == Some(command))
            && row(value, "kind").is_some_and(|kind| kind.as_str() == Some("command"))
    };
    let load = rows
        .iter()
        .position(|value| row(value, "seq").and_then(|seq| seq.as_int()) == Some(seq))?;
    let checkpoint = rows[..load]
        .iter()
        .rev()
        .take_while(|value| !is(value, "load"))
        .filter(|value| is(value, "checkpoint"))
        .find_map(|value| {
            let heads = row(&row(value, "forward")?, "heads")?;
            let (name, head) = heads.as_object()?.iter().next()?;
            name.starts_with("pre-load-")
                .then(|| Some(row(head, "checkpoint_id")?.as_str()?.to_string()))?
        })?;
    let id = checkpoint_format::RecordId::new(&checkpoint).ok()?;
    let record = store.records.read_if_present(&id).ok()?.record?;
    let files = read_manifest(&store.blobs, &store.registry, &record, FILES_LANE).ok()?;
    let from = row(&files, "root_id")?;
    let root = [
        crate::store::default_tree_root(parsed).ok(),
        std::env::current_dir().ok(),
        store.paths.root.parent().map(std::path::Path::to_path_buf),
    ]
    .into_iter()
    .flatten()
    .find(|dir| Some(checkpoint_capture::root_identity(dir).as_str()) == from.as_str());
    Some(BeforeLoad {
        checkpoint: record
            .short_serial()
            .unwrap_or(checkpoint.as_str())
            .to_string(),
        root,
    })
}

/// What `undo` says about the files, which it never touches. After the undo of
/// a `load` that is not what a person expects, so it names the command that
/// brings the files back: `restore-files`, which moves no head. (`load` of the
/// rescue head would leave the next saves on that head.)
fn files_after_undo(
    parsed: &crate::args::ParsedArgs,
    store: &StoreReader,
    command: &str,
    seq: i64,
    payload: &mut JsonObject,
    lines: &mut Vec<String>,
) {
    payload.set("files_changed", JsonValue::Bool(false));
    if command != "load" {
        lines.push("files were not changed: undo moves heads only".to_string());
        return;
    }
    lines.push(
        "files were not changed: undo moves heads only, and the directory still holds what \
         `load` wrote"
            .to_string(),
    );
    let before = before_load(parsed, store, seq);
    let command = before.as_ref().map(|before| {
        let root = match &before.root {
            Some(root) => Root::Explicit(root),
            None => Root::Template("<the directory that was loaded>"),
        };
        with_recovery_store(&store.paths.root, || {
            render(
                "restore-files",
                Some(&before.checkpoint),
                None,
                &["--yes"],
                Destination {
                    root: Some(root),
                    ..Destination::default()
                },
            )
        })
    });
    lines.push(match &command {
        Some(command) => command.describe(|code| {
            format!(
                "to bring back the files from before the load: {code} (--dry-run in place of \
                 --yes shows what it would do; the current head stays as it is)"
            )
        }),
        None => "no checkpoint of the files from before the load was found; `ckpt heads --all` \
                 lists the safety heads, `pre-load-*` among them"
            .to_string(),
    });
    let text = |value: Option<&str>| value.map_or(JsonValue::Null, JsonValue::from);
    payload.set(
        "before_load",
        JsonValue::Object(JsonObject::from([
            (
                "checkpoint",
                text(before.as_ref().map(|before| before.checkpoint.as_str())),
            ),
            (
                "command",
                text(
                    command
                        .as_ref()
                        .filter(|_| before.as_ref().is_some_and(|before| before.root.is_some()))
                        .and_then(|command| command.copyable()),
                ),
            ),
        ])),
    );
}

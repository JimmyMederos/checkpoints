//! The mutating verbs (the real product ceremony):
//! `init --project <id>`, `save --files --root <dir>`, and the destructive
//! `restore-files` gesture.
//!
//! Composition laws honored here:
//! - restore-files acquires its LiveTreeAuthority FIRST and plans through
//!   the SAME bridge (`checkpoint_verbs::plan`) load uses;
//! - no root is ever invented from cwd: an omitted `--root` refuses typed
//!   BEFORE anything is touched (the `load/no-root` pin, own vocabulary);
//! - measured consequence is computed even when it is merely being refused,
//!   the refusal carries the
//!   already-measured announcement + assessment, never a reduced summary.

use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_store::save::{
    captured_files_lane_with_notices, checkpoint, checkpoint_if_changed, CheckpointArgs,
};
use checkpoint_store::Publisher;

use crate::args::ParsedArgs;
use crate::discover::{Origin, StoreLocation};
use crate::emit::emit;
use crate::store::{
    explicit_store_root, init_hint, locate_store, preflight_key_input, resolve_store, CliError,
    OpenedStore, DEFAULT_STORE_DIR,
};
use checkpoint_format::layout::WORKSPACE_MARKER;

/// The mutation verbs' default head.
const DEFAULT_HEAD: &str = "main";

/// Wall-clock epoch milliseconds (head/config stamps).
pub fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

fn now_iso() -> String {
    checkpoint_store::init::iso_ms_utc(now_epoch_ms() as i64)
}

/// Lexically resolve a caller-named root exactly like the planner and the
/// capture walk do (`path.resolve` semantics, no symlink resolution).
fn lexical_root(raw: &str) -> PathBuf {
    checkpoint_capture::walk::lexical_resolve(Path::new(raw))
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

/// `init`: choose explicit, stored, or cwd-basename project identity;
/// mint fresh CLI stores with `root_id = project_id`; preserve an existing
/// store's stamped root identity byte-for-byte. External key bytes are read
/// before any init effect and derived against the winning stored KDF.
pub fn cmd_init(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    // `init` creates a store where it stands (or where --store says): it
    // never adopts a store found further up.
    let store_root = explicit_store_root(parsed)?;
    let key_input = preflight_key_input(parsed)?;
    let hint = init_hint(&store_root)?;
    let project = parsed
        .flag("project")
        .map(str::to_owned)
        .or(hint.project_id.clone())
        .unwrap_or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|cwd| {
                    cwd.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .unwrap_or_default()
        });
    if project.is_empty() {
        return Err(refusal(
            "store/no-project",
            "a store needs a project name: pass --project <id> (stores are per project)",
            JsonObject::new(),
        )
        .into());
    }
    let stored_root_id = hint
        .config
        .as_ref()
        .filter(|config| config.project_id() == Some(project.as_str()))
        .and_then(|config| config.root_id());
    let root_id = stored_root_id.unwrap_or(project.as_str()).to_owned();

    // Existing stores can derive before repair/mutation. Fresh stores need
    // the KDF salt minted by the initializer, so derivation follows init but
    // never re-reads the external pathname/environment.
    let derived_before_init = hint
        .config
        .as_ref()
        .is_some_and(|config| stored_root_id.is_some() && key_input.can_derive_before_init(config));
    if derived_before_init {
        let config = hint.config.as_ref().expect("checked above");
        let _ = key_input.derive(config)?;
    }
    let outcome = checkpoint_store::init_store(&store_root, &project, &root_id, now_epoch_ms)?;
    if !derived_before_init {
        let _ = key_input.derive(outcome.store.config())?;
    }
    let mut payload = JsonObject::from([
        ("store", JsonValue::from(store_root.display().to_string())),
        (
            "config",
            JsonValue::Object(outcome.store.config().value().clone()),
        ),
    ]);
    let mut lines = vec![
        format!("initialized checkpoint store at {}", store_root.display()),
        format!("project: {project}"),
    ];
    offer_starter_ignore(parsed, &mut payload, &mut lines)?;
    let payload = JsonValue::Object(payload);
    emit(parsed, &payload, &lines, stdout)?;
    Ok(0)
}

/// The project root `init` offers the starter `.ckptignore` at: `--root`,
/// else the working directory (the same directory init already names the
/// project after). Nothing else about init depends on it.
fn init_project_root(parsed: &ParsedArgs) -> Result<PathBuf, CliError> {
    match parsed.flag("root") {
        Some(raw) if !raw.trim().is_empty() => Ok(lexical_root(raw)),
        _ => Ok(lexical_root(&std::env::current_dir()?.to_string_lossy())),
    }
}

/// Write a starter `.ckptignore` when the root has none and a toolchain
/// marker is recognised there; say what was written. Never overwrites, and a
/// failure to write it is reported but does not undo the init that already
/// succeeded.
fn offer_starter_ignore(
    parsed: &ParsedArgs,
    payload: &mut JsonObject,
    lines: &mut Vec<String>,
) -> Result<(), CliError> {
    use checkpoint_workspace::Starter;
    match checkpoint_workspace::write_starter(&init_project_root(parsed)?) {
        Starter::Written {
            path,
            patterns,
            markers,
        } => {
            lines.push(format!(
                "wrote a starter {} ({}): {}",
                path.display(),
                markers.join(", "),
                patterns.join(" ")
            ));
            lines.push("everything else is saved; delete a line to save that content".to_string());
            payload.set(
                "starter_ignore",
                JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(path.display().to_string())),
                    (
                        "markers",
                        JsonValue::Array(markers.into_iter().map(JsonValue::from).collect()),
                    ),
                    (
                        "patterns",
                        JsonValue::Array(patterns.into_iter().map(JsonValue::from).collect()),
                    ),
                ])),
            );
        }
        Starter::Failed { reason } => {
            lines.push(format!("could not write a starter .ckptignore: {reason}"));
            payload.set(
                "starter_ignore",
                JsonValue::Object(JsonObject::from([("error", JsonValue::from(reason))])),
            );
        }
        Starter::Existing | Starter::NothingDetected => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// save
// ---------------------------------------------------------------------------

/// `ckpt save` records the tree as it is onto the current head. While a
/// restore into that tree was interrupted, the tree is half of one checkpoint
/// and half of another, and saving it would put that mixture on the head with
/// no word (PR #3 review, F1, S4). So an interrupted restore, or a restore
/// record that cannot be read, makes `save` refuse with what is half done and
/// the steps to take by hand. Read before anything is captured. (`save`
/// never writes the record or clears it: resolving it is the person's.)
fn refuse_over_interrupted_restore(store_root: &Path) -> Result<(), CliError> {
    let control_dir = store_root.join("restore");
    let existing = checkpoint_reconcile::inspect_intent(&control_dir).map_err(|e| {
        refusal(
            "restore/intent-inspect-failed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    let (advice, mut detail) = match &existing {
        checkpoint_reconcile::RestoreInspection::Incomplete(prior) => (
            checkpoint_reconcile::interrupted_restore_advice(prior, &control_dir),
            JsonObject::from([
                ("root", JsonValue::from(prior.root.as_str())),
                ("phase", JsonValue::from(prior.phase.as_str())),
                ("rescue_ref", JsonValue::from(prior.rescue_ref.as_str())),
                (
                    "rescue_head",
                    prior
                        .rescue_head
                        .as_deref()
                        .map_or(JsonValue::Null, JsonValue::from),
                ),
            ]),
        ),
        checkpoint_reconcile::RestoreInspection::Unreadable { reason } => (
            checkpoint_reconcile::unreadable_intent_advice(reason, &control_dir),
            JsonObject::new(),
        ),
        _ => return Ok(()),
    };
    detail.set("recover", JsonValue::from(advice.recover));
    Err(refusal("save/interrupted-restore-present", advice.what, detail).into())
}

/// `save --files --root <dir>`: capture a files lane THE SAME WAY the
/// journey pipeline captures it, then run it through the FULL production
/// save verb [`checkpoint`]. Everything the
/// old hand-rolled head wiring bypassed now happens INSIDE the verb: parent
/// derivation from the head's tip (the derive-from-head law), displaced-tip
/// rescue on a rewound head, the crash seams, the command journal row, and
/// the current-head fallback. The verb takes its own real store lock — this
/// CLI layer holds NO outer lock, because a nested lock is refused by design.
pub fn cmd_save(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    // `--files` is accepted and means nothing: the files lane is what a save
    // captures. (Scripts written when it was required keep working.)
    let message = save_message(parsed)?;
    let location = locate_store(parsed)?;
    let opened = resolve_store(parsed)?;
    refuse_over_interrupted_restore(&opened.root)?;
    let tree = save_root(parsed, &location, &opened)?;
    let publisher = Publisher::open(&opened.root)?;
    let project_id = opened.config.project_id().unwrap_or("").to_string();
    let root_id = opened.config.root_id().unwrap_or("").to_string();

    // THE CALLER NAMED THE CAPTURE ROOT; nothing is inferred. The lane value
    // comes from the SAME capture implementation the full journey uses
    // (one shared helper in checkpoint-store).
    let request = CaptureRequest {
        store_root: Some(opened.root.clone()),
        ..CaptureRequest::default()
    };
    let (files_payload, file_notices) =
        captured_files_lane_with_notices(&publisher, &tree, &request)?;

    // parent/head/promote: None/None/false — derivation, target selection,
    // and rescue all live inside checkpoint().
    // Like `git commit`, a save that would record exactly the head's tip
    // writes nothing unless asked to (--allow-unchanged).
    let ts = now_iso();
    let save = if parsed.flag_bool("allow-unchanged") {
        checkpoint
    } else {
        checkpoint_if_changed
    };
    let receipt = save(
        &publisher,
        &project_id,
        &root_id,
        now_epoch_ms,
        &CheckpointArgs {
            lanes: vec![("files".to_string(), files_payload)],
            producer_app: "ckpt",
            producer_version: env!("CARGO_PKG_VERSION"),
            ts: &ts,
            parent: None,
            head: None,
            promote: false,
            source_tree: Some(&tree),
            message: message.as_deref(),
        },
    )?;

    let record = receipt.record;
    let record_id = record.id().as_str().to_string();
    let serial = record.short_serial().unwrap_or_default();
    let head_name = receipt
        .head
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or(DEFAULT_HEAD)
        .to_string();

    // One line that names what was saved from where, so a wrong directory is
    // visible at once.
    let mut lines = vec![if receipt.unchanged {
        format!(
            "nothing changed since {serial} on head {head_name}; no checkpoint written (root {})",
            tree.display()
        )
    } else {
        format!(
            "saved {serial} onto head {head_name} (root {})",
            tree.display()
        )
    }];
    if receipt.unchanged && message.is_some() {
        lines.push("the message was not recorded: nothing was saved".to_string());
    }
    if let Some(rescue) = &receipt.rescue_head {
        // A rewound-head overwrite displaced an earlier line; name BOTH the
        // tip that was displaced and the fork that preserves it.
        lines.push(format!(
            "displaced tip {} rescued onto fork \"{}\"",
            receipt.displaced_tip.clone().unwrap_or_default(),
            rescue
        ));
    }

    // Capture notices ride out as their own quiet lines (data → text here,
    // structured in the --json payload) — unchanged rendering.
    let mut notice_rows: Vec<JsonValue> = Vec::new();
    for n in &file_notices {
        if n.code == "files/mount-table-unreadable" {
            // Not a skip: one line saying what could not be detected.
            let why = n.rows.first().map_or("", |(_, kind)| kind.as_str());
            lines.push(format!("!! {}: {why}", n.code));
        } else {
            lines.push(format!(
                "!! {}: skipped {} entr{}",
                n.code,
                n.total_skipped,
                if n.total_skipped == 1 { "y" } else { "ies" }
            ));
        }
        lines.extend(notice_detail_lines(
            &n.code,
            n.total_skipped,
            n.rows.iter().map(|(path, _)| path.as_str()),
        ));
        let mut row = JsonObject::from([
            ("level", JsonValue::from(n.level.as_str())),
            ("code", JsonValue::from(n.code.as_str())),
        ]);
        row.set(
            "rows",
            JsonValue::Array(
                n.rows
                    .iter()
                    .map(|(path, kind)| {
                        JsonValue::Object(JsonObject::from([
                            ("path", JsonValue::from(path.as_str())),
                            ("kind", JsonValue::from(kind.as_str())),
                        ]))
                    })
                    .collect(),
            ),
        );
        notice_rows.push(JsonValue::Object(row));
    }

    let mut payload = JsonObject::from([
        ("record", JsonValue::Object(record.value().clone())),
        ("head", JsonValue::Object(receipt.head.clone())),
        ("checkpoint_id", JsonValue::from(record_id.as_str())),
        ("unchanged", JsonValue::Bool(receipt.unchanged)),
        ("root", JsonValue::from(tree.display().to_string())),
    ]);
    if let Some(rescue) = &receipt.rescue_head {
        payload.set("rescue_head", JsonValue::from(rescue.as_str()));
    }
    if let Some(displaced) = &receipt.displaced_tip {
        payload.set("displaced_tip", JsonValue::from(displaced.as_str()));
    }
    if !notice_rows.is_empty() {
        payload.set("notices", JsonValue::Array(notice_rows));
    }
    emit(parsed, &JsonValue::Object(payload), &lines, stdout)?;
    Ok(0)
}

/// The longest message `save -m` stores, in characters.
const MAX_MESSAGE_CHARS: usize = 1000;

/// `-m <message>`, validated. A message is shown in terminals, so it may not
/// carry control characters other than a newline, and it is kept short.
fn save_message(parsed: &ParsedArgs) -> Result<Option<String>, CliError> {
    let Some(raw) = parsed.flag("message") else {
        return Ok(None);
    };
    let message = raw.trim();
    if message.is_empty() {
        return Err(refusal(
            "cli/usage",
            "-m needs a message that is not blank",
            JsonObject::new(),
        )
        .into());
    }
    if message.chars().count() > MAX_MESSAGE_CHARS {
        return Err(refusal(
            "save/message-too-long",
            format!(
                "the message is {} characters; the limit is {MAX_MESSAGE_CHARS}",
                message.chars().count()
            ),
            JsonObject::new(),
        )
        .into());
    }
    if message.chars().any(crate::render::is_hidden_or_control) {
        return Err(refusal(
            "save/message-control-characters",
            "the message contains control, invisible or direction-changing characters (newlines are fine); remove them",
            JsonObject::new(),
        )
        .into());
    }
    Ok(Some(message.to_string()))
}

/// The directory to save, and proof that it is the right one.
///
/// Saving the wrong directory is the worst thing `save` can do: the next
/// `load` would treat it as the project and delete what is not in it. So:
///
/// * `--root` and `--store` both given: the person stated the pairing, and it
///   is taken as stated (as `save --files --root <dir>` always was);
/// * otherwise the pairing is inferred (the store found by walking up holds
///   the project; or `--root` is checked against the store found), and an
///   inferred pairing must match the root identity the store's current head
///   was captured from, or nothing is saved;
/// * a workspace tree is never saved onto the project's head.
fn save_root(
    parsed: &ParsedArgs,
    location: &StoreLocation,
    opened: &OpenedStore,
) -> Result<PathBuf, CliError> {
    let root_flag = parsed.flag("root").filter(|raw| !raw.trim().is_empty());
    let stated = matches!(location.origin, Origin::Flag) && root_flag.is_some();
    let found = match &location.origin {
        Origin::Found(found) => Some(found),
        _ => None,
    };
    let root = match (root_flag, &location.origin) {
        (Some(raw), _) => lexical_root(raw),
        (None, Origin::Found(found)) => found.holder.clone(),
        (None, _) => match location.path.parent() {
            Some(parent)
                if location.path.file_name().and_then(|n| n.to_str())
                    == Some(DEFAULT_STORE_DIR) =>
            {
                lexical_root(&parent.to_string_lossy())
            }
            _ => {
                return Err(refusal(
                    "save/no-root",
                    format!(
                        "the store {} is not named {DEFAULT_STORE_DIR}, so the directory to save \
                         cannot be worked out from it; pass --root <dir>",
                        location.path.display()
                    ),
                    JsonObject::from([(
                        "store",
                        JsonValue::from(location.path.display().to_string()),
                    )]),
                )
                .into())
            }
        },
    };

    // A workspace tree has its own head and its own registry entry; saving
    // it onto the project's head would record the wrong directory there. The
    // one tree that is allowed to carry the marker is the project directory
    // itself (the store's own parent): saving that onto the project's head
    // is just the project save, and the identity check below applies to it.
    let project_dir = location
        .path
        .parent()
        .filter(|_| location.path.file_name().and_then(|n| n.to_str()) == Some(DEFAULT_STORE_DIR))
        .and_then(|parent| std::fs::canonicalize(parent).ok());
    let same_dir =
        |tree: &Path| project_dir.is_some() && std::fs::canonicalize(tree).ok() == project_dir;
    let marked = found
        .and_then(|found| found.workspace_tree.clone())
        .or_else(|| {
            std::fs::symlink_metadata(root.join(WORKSPACE_MARKER))
                .ok()
                .map(|_| root.clone())
        })
        .or_else(|| registered_workspace(opened, &root, found, project_dir.as_deref()))
        .filter(|tree| !same_dir(tree));
    if let Some(tree) = marked {
        return Err(refusal(
            "save/workspace-tree",
            format!(
                "{} is a workspace tree (registered, or marked with {WORKSPACE_MARKER}). Saving it onto the \
                 project's head would record the wrong directory there. Use `ckpt ws save <name>` \
                 (`ckpt ws list` shows the names): it saves the tree onto the workspace's own head.",
                tree.display()
            ),
            JsonObject::from([("tree", JsonValue::from(tree.display().to_string()))]),
        )
        .into());
    }

    if !stated {
        if let Some(recorded) = recorded_root_id(opened)? {
            let wanted = checkpoint_capture::root_identity(&root);
            if checkpoint_capture::is_legacy_root_identity(&recorded) {
                return Err(refusal(
                    "save/root-unconfirmed",
                    format!(
                        "this store's last save was made by an older version of ckpt, whose \
                         directory identity cannot confirm that {} is the same project. Nothing \
                         was saved. If it is, pass --root <dir> together with --store <dir> to \
                         state the pairing yourself.",
                        root.display()
                    ),
                    JsonObject::from([("root", JsonValue::from(root.display().to_string()))]),
                )
                .into());
            }
            if recorded != wanted {
                return Err(refusal(
                    "save/root-mismatch",
                    format!(
                        "{} is not the directory this store's latest save was captured from \
                         (the store is {}). Nothing was saved. If the project moved, pass \
                         --root <dir> together with --store <dir> to state the pairing yourself.",
                        root.display(),
                        opened.root.display()
                    ),
                    JsonObject::from([
                        ("root", JsonValue::from(root.display().to_string())),
                        ("store", JsonValue::from(opened.root.display().to_string())),
                    ]),
                )
                .into());
            }
        } else if !same_dir(&root) {
            // No head yet, so there is no recorded identity to compare with.
            // The only thing that can still confirm the pairing is where the
            // store sits: its project is the directory it is in. Any other
            // directory would have its identity stamped into this store by
            // the save, so it must be stated with --store.
            return Err(refusal(
                "save/root-unconfirmed",
                format!(
                    "this store has no save yet, so nothing confirms that {} is its project \
                     (the store is {}). Nothing was saved. To save that directory into this \
                     store, pass --root <dir> together with --store <dir>.",
                    root.display(),
                    opened.root.display()
                ),
                JsonObject::from([
                    ("root", JsonValue::from(root.display().to_string())),
                    ("store", JsonValue::from(opened.root.display().to_string())),
                ]),
            )
            .into());
        }
    }
    Ok(root)
}

/// A workspace the registry knows by path, whether or not its marker file is
/// still there (a deleted marker does not make a tree stop being a workspace):
/// the tree being saved, or, when the root was worked out from the working
/// directory, the tree the working directory is inside.
fn registered_workspace(
    opened: &OpenedStore,
    root: &Path,
    found: Option<&crate::discover::Found>,
    project_dir: Option<&Path>,
) -> Option<PathBuf> {
    let listing = checkpoint_workspace::registry::Registry::open(&opened.root)
        .list()
        .ok()?;
    let root = std::fs::canonicalize(root).ok();
    let cwd = found
        .and(std::env::current_dir().ok())
        .and_then(|cwd| std::fs::canonicalize(cwd).ok());
    listing.records.iter().find_map(|record| {
        let tree = std::fs::canonicalize(&record.path).ok()?;
        if Some(tree.as_path()) == project_dir {
            return None;
        }
        let is_root = root.as_deref() == Some(tree.as_path());
        let inside = cwd.as_deref().is_some_and(|cwd| cwd.starts_with(&tree));
        (is_root || inside).then_some(tree)
    })
}

/// The root identity the current head's latest checkpoint was captured
/// from, or `None` when the store has no head yet (nothing to compare with).
/// A head whose checkpoint cannot be read is an error, never "no identity".
fn recorded_root_id(opened: &OpenedStore) -> Result<Option<String>, CliError> {
    let resolved = match opened.store.resolve(None) {
        Ok(resolved) => resolved,
        Err(err) => {
            let err = CliError::from(err);
            if err.checkpoint().map(|c| c.code) == Some("store/empty") {
                return Ok(None);
            }
            return Err(err);
        }
    };
    let record_id = checkpoint_format::RecordId::new(&resolved.id)?;
    let tip = opened
        .store
        .records
        .read_if_present(&record_id)
        .map_err(flatten)?;
    let Some(record) = tip.record else {
        return Err(refusal(
            "record/missing",
            format!(
                "the current head's checkpoint {} is absent, so the directory to save cannot \
                 be confirmed; pass --root <dir> together with --store <dir>",
                resolved.id.chars().take(8).collect::<String>()
            ),
            JsonObject::new(),
        )
        .into());
    };
    let payload = read_manifest(
        &opened.store.blobs,
        &opened.store.registry,
        &record,
        FILES_LANE,
    )
    .map_err(flatten)?;
    Ok(payload
        .as_object()
        .and_then(|object| object.get("root_id"))
        .and_then(JsonValue::as_str)
        .map(str::to_string))
}

// ---------------------------------------------------------------------------
// restore-files — THE DESTRUCTIVE ONE
// ---------------------------------------------------------------------------

use checkpoint_capture::ignore::IgnoreSet;
use checkpoint_cas::BlobReader;
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::lanes::{
    read_manifest, read_manifest_if_present, LaneRegistryReader, FILES_LANE, STATE_LANE,
};
use checkpoint_history::records::{EntryState, RecordStoreReader};
use checkpoint_restore::announce::{
    render_announcement, DeleteThresholds, DEFAULT_DELETE_THRESHOLDS,
};
use checkpoint_restore::consequence_json::{announcement_json, assessment_json};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs};
use checkpoint_restore::LiveTreeAuthority;
use checkpoint_verbs::plan::{build_restore_plan, captured_paths, floors_inside_root};
use checkpoint_verbs::rescue_core::StoreRescue;

const RESTORE_THRESHOLDS: DeleteThresholds = DEFAULT_DELETE_THRESHOLDS;

fn flatten(err: checkpoint_history::error::Error) -> CheckpointError {
    err.into_checkpoint("store read")
}

/// The state-lane floor rows (load.rs's own derivation): rows with a
/// non-empty string `path`, ABSOLUTE-resolved by floors_inside_root below.
fn state_lane_floors(state_payload: &JsonValue) -> Vec<JsonValue> {
    match state_payload {
        JsonValue::Object(obj) => match obj.get("floors") {
            Some(JsonValue::Array(rows)) => rows
                .iter()
                .filter(|row| {
                    matches!(row,
                        JsonValue::Object(o)
                            if matches!(o.get("path"), Some(JsonValue::Str(p)) if !p.is_empty()))
                })
                .cloned()
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Rebuild the typed ignore set from the lane payload's `{source, patterns}`
/// shape (the codec refuses payloads without an ignore set). Same reading
/// load.rs performs for its rescue.
fn payload_ignore_set(payload: &JsonValue) -> Result<IgnoreSet, CheckpointError> {
    let obj = payload.as_object().ok_or_else(|| {
        refusal(
            "restore-files/bad-payload",
            "files lane payload is not an object",
            JsonObject::new(),
        )
    })?;
    let ignore = obj
        .get("ignore")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| {
            refusal(
                "restore-files/no-ignore-set",
                "files lane carries no ignore set",
                JsonObject::new(),
            )
        })?;
    let source = match ignore.get("source") {
        Some(JsonValue::Str(s)) => Some(s.clone()),
        _ => None,
    };
    let patterns = match ignore.get("patterns") {
        Some(JsonValue::Array(rows)) => rows
            .iter()
            .filter_map(|row| match row {
                JsonValue::Str(p) => Some(p.clone()),
                _ => None,
            })
            .collect(),
        _ => {
            return Err(refusal(
                "restore-files/no-ignore-set",
                "ignore set carries no patterns array",
                JsonObject::new(),
            ))
        }
    };
    Ok(IgnoreSet::explicit(source, patterns))
}

/// `restore-files [<ref>] [--root <dir>] [--dry-run] [--yes] [--confirm-unusual]`
///
/// The composition order is the law, shared with load.rs:
///
/// 1. store and key opening precede verb work;
/// 2. root defaults to cwd and the composite ref is resolved head-first;
/// 3. LiveTreeAuthority acquired FIRST over the named root;
/// 4. build_restore_plan through the shared bridge; witnessed source_tip;
/// 5. measured consequence via the SAME dry derivation everywhere — printed
///    by --dry-run unchanged, refused with (`cli/no-confirmation`) when no
///    --yes, executed only behind a consent token whose unusual gate falls
///    out of assess_delete_set.
pub fn cmd_restore_files(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    // The destructive target defaults to cwd. `--root` remains an
    // explicit override, but omission is not a refusal on this verb.
    let positional_ref = parsed.positional.first().map(String::as_str);

    // Every store verb loads the key before its own validation/work, even
    // when this FILES operation will not consume it.
    let (opened, _) = crate::open(parsed)?;
    let root_raw = match parsed.flag("root") {
        Some(root) => root.to_string(),
        None => std::env::current_dir()?.display().to_string(),
    };
    let store_root = opened.root.clone();
    let publisher = Publisher::open(&store_root)?;

    // Composite resolution is the history owner's exact `readLane` prelude:
    // current/default for null, then head-first, then record id/serial.
    let resolved = opened.store.resolve(positional_ref).map_err(flatten)?;
    let tip_id = resolved.id;

    // ---- 3. AUTHORITY ACQUIRED FIRST: planning observes
    // through THIS handle so the plan belongs to the directory execution
    // will own.
    let target_root = lexical_root(&root_raw);
    let rooted = PlatformRootedDir::open(&target_root)
        .map_err(|e| refusal("verbs/open-failed", e.to_string(), JsonObject::new()))?;
    let authority = LiveTreeAuthority::from_rooted(rooted, &target_root)
        .map_err(|e| refusal("verbs/open-failed", e.to_string(), JsonObject::new()))?;

    // ---- 4. PLAN THROUGH THE SHARED BRIDGE. `store_root_real` travels the
    // way load.rs carries it — ALWAYS, real-
    // resolved (the planner turns it into a root-relative prefix, which is
    // None when the store lives outside the planned tree). Floors come from
    // the checkpoint's own state lane or nowhere at all.
    let registry = LaneRegistryReader::engine_lanes();
    let blobs = BlobReader::new(publisher.paths());
    let records = RecordStoreReader::new(&publisher.paths().records_dir);
    let record_id = checkpoint_format::RecordId::new(&tip_id)?;
    let tip = records.read_if_present(&record_id).map_err(flatten)?;
    if tip.state != EntryState::Present {
        let short: String = record_id.as_str().chars().take(8).collect();
        return Err(refusal(
            "record/missing",
            format!("checkpoint record {short} is absent"),
            JsonObject::from([("id", JsonValue::from(record_id.as_str()))]),
        )
        .into());
    }
    let record = tip.record.ok_or_else(|| {
        refusal(
            "restore-files/files-cannot-tell",
            "present tip carried no readable record",
            JsonObject::new(),
        )
    })?;
    let files_payload = read_manifest(&blobs, &registry, &record, FILES_LANE).map_err(flatten)?;
    // Only an ABSENT state lane means "no floors"; any other read failure
    // refuses (a corrupt state manifest must not silently drop protections).
    let floor_paths = match read_manifest_if_present(&blobs, &registry, &record, STATE_LANE)
        .map_err(flatten)?
    {
        Some(state_payload) => floors_inside_root(&target_root, &state_lane_floors(&state_payload)),
        None => Vec::new(),
    };
    // --accept-different-root is a consent the caller states ONCE here: the
    // planner refuses a root-identity mismatch without it and renders the
    // DIFFERENT ROOT announcement with it (load forwards the same flag; a
    // literal `false` here would silently refuse every cross-root restore).
    let accept_override = parsed.flag_bool("accept-different-root");
    let store_real = lexical_root(store_root.display().to_string().as_str());
    let mut planned = build_restore_plan(
        &publisher,
        &files_payload,
        &target_root,
        &authority,
        Some(&store_real),
        floor_paths,
        None,
        accept_override,
    )?;
    planned.plan.source_tip = resolved
        .head
        .as_deref()
        .map(|head| format!("{head}@{tip_id}"));

    // ---- 5a. MEASURED CONSEQUENCE — one derivation for every branch. A
    // dry run prints it, a bare run REFUSES WITH it, a confirmed run binds
    // it. Computed BEFORE refusing.
    let captured = captured_paths(&publisher)?;
    let control_dir = store_root.join("restore");
    let preview = execute_restore::<StoreRescue>(
        &authority,
        &planned.plan,
        &ExecuteArgs {
            control_dir: control_dir.clone(),
            resume: false,
            dry_run: true,
        },
        None,
        None::<&StoreRescue>,
        Some(&blobs),
        Some(&captured),
        RESTORE_THRESHOLDS,
    )?;
    let announcement = preview.announcement;
    let rendered = preview.lines;
    let assessment = checkpoint_restore::announce::assess_delete_set(
        &announcement,
        Some(&captured),
        RESTORE_THRESHOLDS,
    );

    if parsed.flag_bool("dry-run") {
        // PRINT IT UNCHANGED + the two trailing lines; touch nothing.
        let mut lines = rendered;
        lines.push(String::new());
        lines.push("nothing was changed — this was a dry run".to_string());
        emit(
            parsed,
            &consequence_payload(&announcement, &assessment, None, &target_root, true)?,
            &lines,
            stdout,
        )?;
        return Ok(0);
    }

    if !parsed.flag_bool("yes") {
        // CONSEQUENCE BEFORE CONSENT: the already-measured objects ride in
        // the detail itself — never a reduced summary of them. A person reads
        // them as the same lines a dry run prints (a refusal is a single plain
        // line on stderr and no longer carries a JSON blob); under --json the
        // envelope's details carry them whole.
        if !parsed.flag_bool("json") {
            for line in &rendered {
                writeln!(stdout, "{line}").map_err(CliError::from)?;
            }
        }
        let detail = JsonObject::from([
            (
                "consequence",
                JsonValue::Object(JsonObject::from([
                    ("announcement", announcement_json(&announcement)?),
                    ("assessment", assessment_json(&assessment)?),
                ])),
            ),
            (
                "recover",
                JsonValue::from(format!(
                    "run `ckpt restore-files {} --root {} --dry-run` first",
                    positional_ref.unwrap_or(""),
                    target_root.display()
                )),
            ),
        ]);
        return Err(refusal(
            "cli/no-confirmation",
            "restore-files DELETES files not in the checkpoint; re-run with --yes once you have read the plan",
            detail,
        )
        .into());
    }

    // ---- 5b. CONFIRMED RUN. The unusual gate (restore/unusual-delete-set)
    // falls out of the assessment verbatim; the rescue inherits the
    // boundary + the source capture's own ignore set.
    let token = confirm_plan(
        &authority,
        &planned.plan,
        Some(&captured),
        RESTORE_THRESHOLDS,
        parsed.flag_bool("confirm-unusual"),
    )?;
    let rescue = StoreRescue {
        store_root: store_root.clone(),
        basis: "restore".to_string(),
        floor_paths: planned.plan.floor_paths.clone(),
        ignore: Some(payload_ignore_set(&files_payload)?),
    };
    let executed = execute_restore(
        &authority,
        &planned.plan,
        &ExecuteArgs {
            control_dir,
            resume: false,
            dry_run: false,
        },
        Some(&token),
        Some(&rescue),
        Some(&blobs),
        Some(&captured),
        RESTORE_THRESHOLDS,
    )?;

    // THE TWO SUCCESS LINES, BYTE-EXACT.
    // Both destructive numbers: `wrote` merges creates with replacements and
    // only one of those cost the user anything. The parenthetical prints
    // ALWAYS (the ECMAScript template interpolates unconditionally), 0/0 included.
    let post = &executed.announcement;
    let summary_line = format!(
        "deleted {} file(s), wrote {} ({} of them OVERWRITING {} bytes of changed content), verified {} already correct, announced {} delete(s)",
        executed.deleted.len(),
        executed.written.len(),
        post.overwrite_count(),
        post.overwrite_bytes(),
        executed.verified.len(),
        post.count(),
    );
    let rescue_ref = checkpoint_reconcile::rescue_ref_or_none(executed.rescue_ref.clone());
    let rescue_line = checkpoint_reconcile::rescue_sentence(
        "pre-restore",
        rescue_ref.as_deref(),
        "BEFORE deleting anything",
    );
    // THE CONSENT ECHO: a dry run renders the
    // announcement, but a cross-root restore has accepted
    // something out of the ordinary — so the renderer's own DIFFERENT ROOT
    // announcement rides the result screen here rather than being reduced
    // to silence once --yes is given. Ordinary same-root runs print only
    // the two success lines.
    let mut lines = Vec::new();
    if planned.plan.root_override.is_some() {
        lines.extend(render_announcement(&executed.announcement, &assessment));
        lines.push(String::new());
    }
    lines.push(rescue_line);
    lines.push(summary_line);
    emit(
        parsed,
        &consequence_payload(
            &executed.announcement,
            &assessment,
            Some(&executed),
            &target_root,
            false,
        )?,
        &lines,
        stdout,
    )?;
    Ok(0)
}

/// The machine payload (--json): announcement + assessment always; the
/// executed numbers when this was a real run — never a fabricated one.
fn consequence_payload(
    announcement: &checkpoint_restore::announce::Announcement,
    assessment: &checkpoint_restore::announce::Assessment,
    executed: Option<&checkpoint_restore::execute::ExecuteOutcome>,
    target_root: &Path,
    dry_run: bool,
) -> Result<JsonValue, CheckpointError> {
    let mut o = JsonObject::from([
        ("root", JsonValue::from(target_root.display().to_string())),
        ("dry_run", JsonValue::Bool(dry_run)),
        ("announcement", announcement_json(announcement)?),
        ("assessment", assessment_json(assessment)?),
    ]);
    if let Some(executed) = executed {
        o.set(
            "deleted",
            JsonValue::Array(
                executed
                    .deleted
                    .iter()
                    .map(|p| JsonValue::from(p.as_str()))
                    .collect(),
            ),
        );
        o.set(
            "written",
            JsonValue::Array(
                executed
                    .written
                    .iter()
                    .map(|p| JsonValue::from(p.as_str()))
                    .collect(),
            ),
        );
        o.set(
            "verified",
            JsonValue::Array(
                executed
                    .verified
                    .iter()
                    .map(|p| JsonValue::from(p.as_str()))
                    .collect(),
            ),
        );
        o.set(
            "rescue_ref",
            match checkpoint_reconcile::rescue_ref_or_none(executed.rescue_ref.clone()) {
                Some(r) => JsonValue::from(r),
                None => JsonValue::Null,
            },
        );
        o.set(
            "rescue_head",
            match &executed.rescue_head {
                Some(h) => JsonValue::from(h.as_str()),
                None => JsonValue::Null,
            },
        );
        o.set(
            "summary",
            JsonValue::Object(JsonObject::from([
                ("deleted", JsonValue::Int(executed.deleted.len() as i64)),
                ("written", JsonValue::Int(executed.written.len() as i64)),
                (
                    "announced_overwrites",
                    JsonValue::Int(announcement.overwrite_count() as i64),
                ),
                (
                    "announced_overwrite_bytes",
                    JsonValue::Int(announcement.overwrite_bytes() as i64),
                ),
                ("verified", JsonValue::Int(executed.verified.len() as i64)),
                ("announced", JsonValue::Int(announcement.count() as i64)),
            ])),
        );
    }
    Ok(JsonValue::Object(o))
}

/// The lines that say WHAT a capture notice skipped, for the notices whose
/// rows a person must see to act on (a mount point's contents are not saved;
/// naming the directory is the point). Other notices keep their count line.
pub(crate) fn notice_detail_lines<'a>(
    code: &str,
    total: usize,
    paths: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    if code != "files/mount-point-skipped" {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    for path in paths {
        lines.push(format!("   not saved: {path} is a separate filesystem"));
    }
    if total > lines.len() {
        lines.push(format!("   and {} more (see --json)", total - lines.len()));
    }
    lines
}

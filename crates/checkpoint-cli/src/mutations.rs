//! The mutating verbs (Gate 4 Finding 2 — the real product ceremony):
//! `init --project <id>`, `save --files --root <dir>`, and the destructive
//! `restore-files` gesture frozen in test/probes/restore-ceremony.mjs.
//!
//! Composition laws honored here (GATE4-INTERFACES.md):
//! - restore-files acquires its LiveTreeAuthority FIRST and plans through
//!   the SAME bridge (`checkpoint_verbs::plan`) load uses;
//! - no root is ever invented from cwd: an omitted `--root` refuses typed
//!   BEFORE anything is touched (the `load/no-root` pin, own vocabulary);
//! - measured consequence is computed even when it is merely being refused,
//!   exactly like bin/checkpoint.mjs:1086-1093 — the refusal carries the
//!   already-measured announcement + assessment, never a reduced summary.

use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use checkpoint_capture::payload::{root_identity, CaptureRequest};
use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney};
use checkpoint_store::{CreateOptions, HeadStore, MoveOptions, Publisher};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::store::{resolve_store, resolve_store_root, CliError};

/// The mutation verbs' default head — the same name the JS engine uses.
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

/// A root-taking mutation verb never invents where to act from cwd.
fn no_root_refusal(code: &'static str) -> CheckpointError {
    refusal(
        code,
        format!(
            "{code} — this verb takes the directory to act on from --root <dir>; \
             it is NEVER inferred from the working directory"
        ),
        JsonObject::new(),
    )
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

/// `init --project <id>`: bootstrap (or idempotently reopen) the disposable
/// store. THE ROOT ID IS DERIVED, NOT REMEMBERED: it is the deterministic
/// root identity of the store-root path itself (`root_identity`), so a
/// reopen of the same path derives the same ownership pair without any side
/// channel — and a different path is by construction a foreign store.
pub fn cmd_init(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let project = parsed.flag("project").ok_or_else(|| {
        refusal(
            "cli/usage",
            "init needs --project <id> (`checkpoint-rs init --project <id>`)",
            JsonObject::new(),
        )
    })?;
    if project.trim().is_empty() {
        return Err(refusal(
            "cli/usage",
            "--project needs a non-empty project id",
            JsonObject::new(),
        )
        .into());
    }
    let store_root = resolve_store_root(parsed)?;
    let root_id = root_identity(&store_root);
    let outcome = checkpoint_store::init_store(&store_root, project, &root_id, now_epoch_ms)?;
    let payload = JsonValue::Object(JsonObject::from([
        ("store", JsonValue::from(store_root.display().to_string())),
        ("project_id", JsonValue::from(project)),
        ("root_id", JsonValue::from(root_id.as_str())),
        ("created", JsonValue::Bool(outcome.created)),
    ]));
    let lines = vec![format!(
        "{} store {}",
        if outcome.created {
            "initialized"
        } else {
            "reopened"
        },
        store_root.display()
    )];
    emit(parsed, &payload, &lines, stdout)?;
    Ok(0)
}

// ---------------------------------------------------------------------------
// save
// ---------------------------------------------------------------------------

/// `save --files --root <dir>`: capture a files lane through the full save
/// journey (publish manifests → mint record), then create-or-move head
/// `main` onto the new record and fall back to pointing `current` at it
/// when the store tracks no current yet (exactly what checkpoint_locked
/// does after its record write). `save_journey` itself moves no head
/// (Gate-2 scope law), so the CLI owns that half here.
pub fn cmd_save(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    if !parsed.flag_bool("files") {
        return Err(refusal(
            "cli/usage",
            "save captures files only with --files (`checkpoint-rs save --files --root <dir>`)",
            JsonObject::from([("flag", JsonValue::from("files"))]),
        )
        .into());
    }
    let raw_root = match parsed.flag("root") {
        Some(root) if !root.trim().is_empty() => root.to_string(),
        _ => return Err(no_root_refusal("save/no-root").into()),
    };
    let opened = resolve_store(parsed)?;
    let publisher = Publisher::open(&opened.root)?;
    let project_id = opened.config.project_id().unwrap_or("").to_string();
    let root_id = opened.config.root_id().unwrap_or("").to_string();

    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: &project_id,
        root_id: &root_id,
        producer_app: "checkpoint",
        producer_version: env!("CARGO_PKG_VERSION"),
        now: &now_iso,
        files: Some(FilesJourneySpec {
            // THE CALLER NAMED THE CAPTURE ROOT; nothing is inferred.
            root_path: lexical_root(&raw_root),
            request: CaptureRequest {
                store_root: Some(opened.root.clone()),
                ..CaptureRequest::default()
            },
        }),
        env: None,
        state: None,
        parent: None,
    };
    let receipt = save_journey(&mut journey)?;
    let record = receipt.save.record.clone();
    let record_id = record.id().as_str().to_string();
    let serial = record.short_serial().unwrap_or_default();

    checkpoint_store::with_lock(&opened.root, "save", |_lock| {
        let heads = HeadStore::new(&publisher);
        if heads.exists(DEFAULT_HEAD)? {
            heads.move_head(DEFAULT_HEAD, &record_id, &MoveOptions { reason: "save" })?;
        } else {
            heads.create(DEFAULT_HEAD, &record_id, &CreateOptions::default())?;
        }
        // Make `current` point at main IF THE STORE TRACKS ONE AT ALL: an
        // existing current stays exactly where it stands; only an absent one
        // falls to main.
        if heads.current()?.is_none() {
            heads.set_current(DEFAULT_HEAD)?;
        }
        Ok(())
    })?;

    // Capture notices ride out as their own quiet lines (data → text here,
    // structured in the --json payload).
    let mut extra_lines: Vec<String> = Vec::new();
    let mut notice_rows: Vec<JsonValue> = Vec::new();
    for n in &receipt.notices {
        extra_lines.push(format!(
            "!! {}: skipped {} entr{}",
            n.code,
            n.total_skipped,
            if n.total_skipped == 1 { "y" } else { "ies" }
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
        ("head", JsonValue::from(DEFAULT_HEAD)),
        ("checkpoint_id", JsonValue::from(record_id.as_str())),
    ]);
    if !notice_rows.is_empty() {
        payload.set("notices", JsonValue::Array(notice_rows));
    }
    let mut lines = vec![format!("checkpoint {serial} ({record_id})")];
    lines.append(&mut extra_lines);
    emit(parsed, &JsonValue::Object(payload), &lines, stdout)?;
    Ok(0)
}

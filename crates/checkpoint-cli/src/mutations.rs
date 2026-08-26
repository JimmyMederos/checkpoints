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

// ---------------------------------------------------------------------------
// restore-files — THE DESTRUCTIVE ONE
// ---------------------------------------------------------------------------

use checkpoint_capture::ignore::IgnoreSet;
use checkpoint_cas::BlobReader;
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::heads::{CurrentHead, HeadStoreReader};
use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE, STATE_LANE};
use checkpoint_history::records::{EntryState, RecordStoreReader};
use checkpoint_restore::announce::{
    render_announcement, DeleteThresholds, DEFAULT_DELETE_THRESHOLDS,
};
use checkpoint_restore::consequence_json::{announcement_json, assessment_json};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs};
use checkpoint_restore::rescue::{witness_source, StoreRescue};
use checkpoint_restore::LiveTreeAuthority;
use checkpoint_verbs::plan::{build_restore_plan, captured_paths, floors_inside_root};

const RESTORE_THRESHOLDS: DeleteThresholds = DEFAULT_DELETE_THRESHOLDS;

fn flatten(err: checkpoint_history::error::Error) -> CheckpointError {
    match err {
        checkpoint_history::error::Error::Checkpoint(e) => e,
        checkpoint_history::error::Error::Io(io_err) => {
            CheckpointError::io(io_err, "store read", JsonObject::new())
        }
    }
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
    Ok(IgnoreSet { source, patterns })
}

/// `restore-files [<ref>] --root <dir> [--dry-run] [--yes] [--confirm-unusual]`
///
/// The composition order is the law (GATE4-INTERFACES.md pin 6), mirrored on
/// load.rs and bin/checkpoint.mjs:1049-1120:
///
/// 1. root first — an omitted `--root` refuses `restore-files/no-root`
///    BEFORE anything is touched (never a cwd fallback);
/// 2. tip pinned (positional ref or the store's current head);
/// 3. LiveTreeAuthority acquired FIRST over the named root;
/// 4. build_restore_plan through the shared bridge; witnessed source_tip;
/// 5. measured consequence via the SAME dry derivation everywhere — printed
///    by --dry-run unchanged, refused with (`cli/no-confirmation`) when no
///    --yes, executed only behind a consent token whose unusual gate falls
///    out of assess_delete_set.
pub fn cmd_restore_files(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    // ---- 1. THE ROOT IS NOT INVENTED. Decide before touching anything.
    let root_raw = match parsed.flag("root") {
        Some(root) if !root.trim().is_empty() => root.to_string(),
        _ => return Err(no_root_refusal("restore-files/no-root").into()),
    };
    let positional_ref = parsed.positional.first().map(String::as_str);

    let opened = resolve_store(parsed)?;
    let store_root = opened.root.clone();
    let publisher = Publisher::open(&store_root)?;

    // ---- 2. THE TIP IS PINNED. A positional ref names a head directly;
    // otherwise the store's current head answers, exactly like readLane(null).
    let heads_reader = HeadStoreReader::new(
        &publisher.paths().heads_dir,
        &publisher.paths().current_file,
    );
    let head_name = match positional_ref.filter(|r| !r.is_empty()) {
        Some(r) => r.to_string(),
        None => match heads_reader.current().map_err(flatten)? {
            CurrentHead::Name(value) => match value.as_str() {
                Some(name) => name.to_string(),
                None => {
                    return Err(refusal(
                        "restore-files/no-ref",
                        "current-head.json carried no name; pass <ref> explicitly",
                        JsonObject::new(),
                    )
                    .into())
                }
            },
            _ => {
                return Err(refusal(
                    "restore-files/no-ref",
                    "no ref given and the store has no current head — name one \
                     (`checkpoint-rs restore-files <ref> --root <dir>`)",
                    JsonObject::new(),
                )
                .into())
            }
        },
    };
    let head_value = heads_reader.read(&head_name).map_err(flatten)?;
    let tip_id = head_value
        .as_object()
        .and_then(|o| o.get("checkpoint_id"))
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            refusal(
                "restore-files/bad-head",
                format!("ref \"{head_name}\" carries no checkpoint_id"),
                JsonObject::new(),
            )
        })?
        .to_string();

    // ---- 3. AUTHORITY ACQUIRED FIRST (Wave-3 review P1): planning observes
    // through THIS handle so the plan belongs to the directory execution
    // will own.
    let target_root = lexical_root(&root_raw);
    let rooted = PlatformRootedDir::open(&target_root)
        .map_err(|e| refusal("verbs/open-failed", e.to_string(), JsonObject::new()))?;
    let authority = LiveTreeAuthority::from_rooted(rooted, &target_root)
        .map_err(|e| refusal("verbs/open-failed", e.to_string(), JsonObject::new()))?;

    // ---- 4. PLAN THROUGH THE SHARED BRIDGE. `store_root_real` travels the
    // way load.rs and bin/checkpoint.mjs:1064-1073 carry it — ALWAYS, real-
    // resolved (the planner turns it into a root-relative prefix, which is
    // None when the store lives outside the planned tree). Floors come from
    // the checkpoint's own state lane or nowhere at all.
    let registry = LaneRegistryReader::engine_lanes();
    let blobs = BlobReader::new(publisher.paths());
    let records = RecordStoreReader::new(&publisher.paths().records_dir);
    let record_id = checkpoint_format::RecordId::new(&tip_id)
        .map_err(|e| refusal("restore-files/bad-head", e.to_string(), JsonObject::new()))?;
    let tip = records.read_if_present(&record_id).map_err(flatten)?;
    if tip.state != EntryState::Present {
        let short: String = record_id.as_str().chars().take(8).collect();
        return Err(refusal(
            "restore-files/files-cannot-tell",
            format!(
                "the record for {short} has been collected, so whether this \
                 checkpoint held any files is UNKNOWABLE — your working tree was NOT touched"
            ),
            JsonObject::new(),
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
    let floor_paths = match read_manifest(&blobs, &registry, &record, STATE_LANE) {
        Ok(state_payload) => floors_inside_root(&target_root, &state_lane_floors(&state_payload)),
        Err(_) => Vec::new(),
    };
    // --accept-different-root is a consent the caller states ONCE here: the
    // planner refuses a root-identity mismatch without it and renders the
    // DIFFERENT ROOT announcement with it (bin/checkpoint.mjs:1072 forwards
    // the same flag; the literal `false` was the review's Finding 4).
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
    planned.plan.source_tip = Some(witness_source(&store_root, &head_name)?);

    // ---- 5a. MEASURED CONSEQUENCE — one derivation for every branch. A
    // dry run prints it, a bare run REFUSES WITH it, a confirmed run binds
    // it. Computed BEFORE refusing, exactly like the JS handler.
    let captured = captured_paths(&publisher);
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
        // PRINT IT UNCHANGED + the two trailing JS lines; touch nothing.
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
        // the detail itself — never a reduced summary of them.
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
                    "run `checkpoint-rs restore-files {} --root {} --dry-run` first",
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

    // THE TWO SUCCESS LINES, BYTE-EXACT against bin/checkpoint.mjs:1110/1117.
    // Both destructive numbers: `wrote` merges creates with replacements and
    // only one of those cost the user anything. The parenthetical prints
    // ALWAYS (the JS template interpolates unconditionally), 0/0 included.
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
    let rescue_line = format!(
        "rescued the pre-restore tree as checkpoint {} BEFORE deleting anything",
        executed.rescue_ref.clone().unwrap_or_default()
    );
    // THE CONSENT ECHO (review Finding 4): the frozen JS renders the
    // announcement for a dry run only, but a cross-root restore has accepted
    // something out of the ordinary — so the renderer's own DIFFERENT ROOT
    // announcement rides the result screen here rather than being reduced
    // to silence once --yes is given. Ordinary same-root runs stay at
    // byte-parity with bin/checkpoint.mjs:1110-1117.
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
            match &executed.rescue_ref {
                Some(r) => JsonValue::from(r.as_str()),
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

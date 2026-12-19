//! `ckpt ws adopt` and `ckpt ws list`: the registry verbs (Workspaces v1,
//! build-order step 3). Registry operations only: neither moves or deletes
//! anything in a working tree.
//!
//! ```text
//! ckpt ws adopt [<path>] [--name <name>] [--store <dir>] [--json]
//! ckpt ws list  [--status] [--all] [--store <dir>] [--json]
//! ```
//!
//! The store is `--store`, else the workspace marker's, else the nearest; it
//! must already exist (`ckpt init`). `adopt` exits 0 on success and 1 on a
//! refusal. `list` exits 0 when every record could be read (a missing
//! workspace is a fact, not a failure), and 3 (`cannot tell`) when a registry
//! file was damaged or, with `--status`, when a status could not be
//! completed. The `--json` documents are specified on [`adopt_json`] and
//! [`list_json`].

use std::io::Write;
use std::path::PathBuf;

use checkpoint_format::error::refusal;
use checkpoint_format::{shell_quote, JsonObject, JsonValue};
use checkpoint_workspace::reclaim::{
    forget_command, selector as named, status_command, verify_command,
};
use checkpoint_workspace::registry::{
    liveness, AdoptKind, AdoptOutcome, AdoptRequest, Listing, Liveness, MarkerState, PathState,
    Record, RecordState, Registry, MARKER_FILE, STATE_READY,
};
use checkpoint_workspace::session::NO_SESSIONS_ON;
use checkpoint_workspace::{workspace_status, WorkspaceStatus};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{has_default_name, resolve_store, CliError};
use crate::ws_verbs::{saved_text, vcs_text};

/// Schema of both documents.
pub const REGISTRY_VIEW_SCHEMA: i64 = 1;
/// At most this many `--status` walks run at once.
const MAX_STATUS_THREADS: usize = 8;

fn usage(message: &str, got: String) -> CliError {
    refusal(
        "cli/usage",
        message,
        JsonObject::from([("got", JsonValue::from(got))]),
    )
    .into()
}

/// The record as shown to users: everything but the marker nonce.
pub(crate) fn public_record(record: &Record) -> JsonObject {
    let mut object = record.to_json().into_object().unwrap_or_default();
    object.remove("marker_nonce");
    object
}

pub(crate) fn cmd_ws_adopt(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    if parsed.positional.len() > 2 {
        return Err(usage(
            "ws adopt takes at most one path",
            parsed.positional[1..].join(" "),
        ));
    }
    // The tree is always named. Defaulting to the working directory
    // registered whatever directory the person happened to be in, a
    // subdirectory of the project included, and wrote a marker there.
    let Some(raw) = parsed.positional.get(1) else {
        return Err(usage(
            "ws adopt needs the path of the working tree to register: `ckpt ws adopt <path>`",
            String::new(),
        ));
    };
    let tree = PathBuf::from(raw);
    let opened = resolve_store(parsed)?;
    // The project directory (the store's own parent) is not a workspace of
    // itself: its saves belong on the project's heads.
    let project_dir = opened
        .root
        .parent()
        .filter(|_| has_default_name(&opened.root))
        .and_then(|parent| checkpoint_fs::ntfs::real_path(parent).ok());
    // On Windows the registry looks itself, at more than this.
    let tree_real = checkpoint_fs::ntfs::real_path(&tree)
        .ok()
        .filter(|_| !cfg!(windows));
    if matches!((&project_dir, &tree_real), (Some(dir), Some(real)) if checkpoint_fs::ntfs::same_path(dir, real))
    {
        return Err(refusal(
            "ws/adopt-project-root",
            format!(
                "{} is the project directory itself, not a workspace of it. Nothing was \
                 registered. A workspace is another working tree (a git worktree, an agent's \
                 clone); name that: `ckpt ws adopt <path>`.",
                tree.display()
            ),
            JsonObject::from([("path", JsonValue::from(tree.display().to_string()))]),
        )
        .into());
    }
    let registry = Registry::open(&opened.root);
    let outcome = match registry.claim(&tree)? {
        Some(claimed) => claimed,
        None => registry.adopt(AdoptRequest {
            tree: &tree,
            name: parsed.flag("name"),
            project_id: opened.config.project_id(),
        })?,
    };
    emit(
        parsed,
        &adopt_json(&outcome),
        &adopt_lines(&outcome),
        stdout,
    )?;
    Ok(0)
}

/// The `ws adopt --json` document (schema 1):
///
/// ```text
/// { "schema": 1,
///   "action": "registered" | "already_registered" | "marker_repaired"
///           | "moved" | "copied" | "claimed",
///   "from": "<old path>"?,   // moved
///   "of": "<workspace_id>"?, // copied
///   "workspace": { <registry record without marker_nonce> },
///   "marker": "<path of the marker written or checked>",
///   "git_excluded": true | false | null,  // false: exclusion could not be confirmed
///   "named_streams": { "entries": n,
///     "sample": [ { "path": "...", "streams": ["..."] } ] }?,  // Windows
///   "changeable_by": { "accounts": ["..."], "command": "icacls ..." }? }  // Windows
/// ```
pub(crate) fn adopt_json(outcome: &AdoptOutcome) -> JsonValue {
    let mut doc = JsonObject::new();
    doc.set("schema", JsonValue::Int(REGISTRY_VIEW_SCHEMA));
    let action = match &outcome.kind {
        AdoptKind::Registered => "registered",
        AdoptKind::AlreadyRegistered => "already_registered",
        AdoptKind::MarkerRepaired => "marker_repaired",
        AdoptKind::Moved { .. } => "moved",
        AdoptKind::Copied { .. } => "copied",
        AdoptKind::Claimed => "claimed",
    };
    doc.set("action", JsonValue::from(action));
    match &outcome.kind {
        AdoptKind::Moved { from } => doc.set("from", JsonValue::from(from.as_str())),
        AdoptKind::Copied { of } => doc.set("of", JsonValue::from(of.as_str())),
        _ => {}
    }
    doc.set(
        "workspace",
        JsonValue::Object(public_record(&outcome.record)),
    );
    doc.set(
        "marker",
        JsonValue::from(
            std::path::Path::new(&outcome.record.path)
                .join(MARKER_FILE)
                .to_string_lossy()
                .as_ref(),
        ),
    );
    doc.set(
        "git_excluded",
        outcome
            .git_excluded
            .map_or(JsonValue::Null, JsonValue::Bool),
    );
    if let Some(found) = &outcome.named_streams {
        let sample = found.sample.iter().map(|(path, streams)| {
            let streams = streams.iter().map(|name| JsonValue::from(name.as_str()));
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(path.as_str())),
                ("streams", JsonValue::Array(streams.collect())),
            ]))
        });
        doc.set(
            "named_streams",
            JsonValue::Object(JsonObject::from([
                (
                    "entries",
                    JsonValue::Int(i64::try_from(found.entries).unwrap_or(i64::MAX)),
                ),
                ("sample", JsonValue::Array(sample.collect())),
            ])),
        );
    }
    if let Some(accounts) = &outcome.changeable_by {
        let all = accounts.iter().map(|who| JsonValue::from(who.as_str()));
        let command = access_command(&outcome.record.path);
        doc.set(
            "changeable_by",
            JsonValue::Object(JsonObject::from([
                ("accounts", JsonValue::Array(all.collect())),
                ("command", JsonValue::from(command.as_str())),
            ])),
        );
    }
    JsonValue::Object(doc)
}

/// What shows who may do what in the folder `path` (Windows).
fn access_command(path: &str) -> String {
    format!("icacls {}", shell_quote(path))
}

fn adopt_lines(outcome: &AdoptOutcome) -> Vec<String> {
    let record = &outcome.record;
    let head = match &outcome.kind {
        AdoptKind::Registered => format!("registered {} ({})", record.name, record.workspace_id),
        AdoptKind::AlreadyRegistered => format!(
            "already registered: {} ({}); nothing changed",
            record.name, record.workspace_id
        ),
        AdoptKind::MarkerRepaired => format!(
            "already registered: {} ({}); marker rewritten",
            record.name, record.workspace_id
        ),
        AdoptKind::Moved { from } => format!(
            "registered {} ({}) moved here from {from}",
            record.name, record.workspace_id
        ),
        AdoptKind::Copied { of } => format!(
            "registered {} ({}) as a new workspace: its marker belonged to {of}, which still exists",
            record.name, record.workspace_id
        ),
        AdoptKind::Claimed => format!(
            "{} ({}) is this project's; it is {}, and nothing but its record was changed",
            record.name, record.workspace_id, record.state
        ),
    };
    let mut lines = vec![head, format!("  path   {}", record.path)];
    if !matches!(
        outcome.kind,
        AdoptKind::AlreadyRegistered | AdoptKind::Claimed
    ) {
        lines.push(format!("  marker {MARKER_FILE} written in the tree"));
    }
    if outcome.git_excluded == Some(false) {
        lines.push(
            "  note   could not add the marker to the repository's info/exclude; \
             git may show it as untracked"
                .to_string(),
        );
    }
    if let Some(found) = outcome.named_streams.as_ref().filter(|f| f.entries > 0) {
        let first = found
            .sample
            .first()
            .map_or(String::new(), |(path, streams)| {
                format!(" ({path}: {})", streams.join(", "))
            });
        lines.push(format!(
            "  note   {} file(s) or folder(s) have named data streams{first}; `ws save` \
             does not save those, and a stale reclaim leaves the workspace alone",
            found.entries
        ));
    }
    if let Some(who) = outcome.changeable_by.as_ref().filter(|who| !who.is_empty()) {
        lines.push(format!(
            "  note   other accounts may change the files in it: {} ({} shows its access list)",
            who.join(", "),
            checkpoint_reconcile::restore_command::fenced(&access_command(&record.path))
        ));
    }
    lines
}

/// The one word `ws list` shows for a row: any non-ready lifecycle state says
/// so instead of reporting its (moved or deleted) path. Matched exhaustively
/// over [`RecordState`] so a new state cannot silently fall through.
fn row_health(row: &Row) -> &'static str {
    match RecordState::parse(&row.record.state) {
        Some(RecordState::Reclaiming) => "reclaiming",
        Some(RecordState::Reclaimed) => "reclaimed",
        Some(RecordState::Restoring) => "restoring",
        Some(RecordState::Creating) => "creating",
        Some(RecordState::Recycling) => "recycling",
        Some(RecordState::Recycled) => "recycled",
        Some(RecordState::Preserved) => "preserved",
        Some(RecordState::Damaged) => "damaged",
        Some(RecordState::Quarantined) => "quarantined",
        Some(RecordState::Held) => "held",
        Some(RecordState::Ready) | None => health(&row.live),
    }
}

/// What `ws list` says about one record's health, in one word.
fn health(live: &Liveness) -> &'static str {
    match (&live.path, &live.marker) {
        (PathState::Missing, _) => "missing",
        (PathState::NotDirectory, _) => "not_a_directory",
        (PathState::Unreadable(_), _) => "unreadable",
        (PathState::Ok, MarkerState::Ok) => "ok",
        (PathState::Ok, MarkerState::Missing) => "marker_missing",
        (PathState::Ok, MarkerState::Mismatch) => "marker_mismatch",
        (PathState::Ok, MarkerState::Unreadable(_)) => "marker_unreadable",
        (PathState::Ok, MarkerState::NotChecked) => "unreadable",
    }
}

fn health_text(health: &str) -> &'static str {
    match health {
        "ok" => "ok",
        "missing" => "MISSING",
        "not_a_directory" => "NOT A DIRECTORY",
        "unreadable" => "UNREADABLE",
        "marker_missing" => "NO MARKER",
        "marker_mismatch" => "MARKER MISMATCH",
        _ => "MARKER UNREADABLE",
    }
}

fn marker_state_text(state: &MarkerState) -> &'static str {
    match state {
        MarkerState::Ok => "ok",
        MarkerState::Missing => "missing",
        MarkerState::Mismatch => "mismatch",
        MarkerState::Unreadable(_) => "unreadable",
        MarkerState::NotChecked => "not_checked",
    }
}

fn path_state_text(state: &PathState) -> &'static str {
    match state {
        PathState::Ok => "ok",
        PathState::Missing => "missing",
        PathState::NotDirectory => "not_a_directory",
        PathState::Unreadable(_) => "unreadable",
    }
}

/// One row of the listing: the record, its cheap liveness, and (only with
/// `--status`) the full status of the tree.
pub(crate) struct Row {
    record: Record,
    live: Liveness,
    /// The store of the project it is of, when that is another one.
    other_store: Option<std::path::PathBuf>,
    status: Option<Result<WorkspaceStatus, JsonObject>>,
}

pub(crate) fn validate_registry_args(parsed: &ParsedArgs) -> Result<(), CliError> {
    let sub = parsed.positional[0].as_str();
    let (missing, extra) = match sub {
        "list" => (None, "ws list takes no arguments"),
        "path" => (
            Some("ws path takes a workspace: `ckpt ws path <name>`"),
            "ws path takes exactly one workspace",
        ),
        "release" => (
            Some(if cfg!(target_os = "macos") {
                "ws release takes the workspace to release: its exact name or id"
            } else {
                "ws release takes the workspace to release: a name, an id or a path"
            }),
            "ws release takes exactly one workspace",
        ),
        _ => unreachable!("registry argument validation is only for list, path and release"),
    };
    if let Some(message) = missing.filter(|_| parsed.positional.len() == 1) {
        return Err(usage(message, parsed.rest.join(" ")));
    }
    let expected = if sub == "list" { 1 } else { 2 };
    let unexpected = &parsed.positional[expected..];
    if !unexpected.is_empty() || !parsed.rest.is_empty() {
        let got: Vec<&str> = unexpected
            .iter()
            .chain(&parsed.rest)
            .map(String::as_str)
            .collect();
        return Err(usage(extra, got.join(" ")));
    }
    if sub == "list"
        && (parsed.flag_bool("stale")
            || (cfg!(target_os = "macos") && parsed.flag("stale").is_some()))
    {
        let message = if cfg!(target_os = "macos") {
            "ws list does not support --stale"
        } else {
            "ws list --stale is not available yet (stale policy arrives with ws reclaim)"
        };
        return Err(usage(message, "--stale".to_string()));
    }
    Ok(())
}

pub(crate) fn cmd_ws_list(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    let listing = registry.list()?;
    let others = registry.other_stores(&listing.records);
    let mut rows: Vec<Row> = listing
        .records
        .iter()
        .zip(others)
        .map(|(record, other_store)| Row {
            live: liveness(record),
            record: record.clone(),
            other_store,
            status: None,
        })
        .collect();
    if parsed.flag_bool("status") {
        add_statuses(&mut rows, &opened.root);
    }
    let cannot_tell = !listing.damaged.is_empty()
        || rows.iter().any(|row| match &row.status {
            Some(Ok(status)) => status.is_cannot_tell(),
            Some(Err(_)) => true,
            None => false,
        });
    emit(
        parsed,
        &list_json(&opened.root, &listing, &rows),
        &list_lines(&opened.root, &listing, &rows, parsed.flag_bool("all")),
        stdout,
    )?;
    Ok(if cannot_tell { 3 } else { 0 })
}

/// Run `ws status` for every workspace whose path is a directory, a few at a
/// time. A tree that is not there gets no status (the row already says so).
fn add_statuses(rows: &mut [Row], store: &std::path::Path) {
    let threads = std::thread::available_parallelism()
        .map_or(2, usize::from)
        .clamp(1, MAX_STATUS_THREADS);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<&mut Row>> =
        rows.iter_mut().map(std::sync::Mutex::new).collect();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some(slot) = slots.get(index) else { break };
                let Ok(mut row) = slot.lock() else { break };
                // Only a live tree has a status: a reclaimed or reclaiming
                // one is in the trash area or gone. Another project's is that
                // one's to compare.
                if row.live.path != PathState::Ok
                    || row.record.state != STATE_READY
                    || row.other_store.is_some()
                {
                    continue;
                }
                let result = workspace_status(std::path::Path::new(&row.record.path), store)
                    .map_err(|err| {
                        JsonObject::from([
                            ("code", JsonValue::from(err.code)),
                            ("message", JsonValue::from(err.message.as_str())),
                        ])
                    });
                row.status = Some(result);
            });
        }
    });
}

/// The `ws list --json` document (schema 1):
///
/// ```text
/// { "schema": 1, "store": "<store dir>", "count": n,
///   "workspaces": [ {
///       <registry record without marker_nonce>,
///       "health": "ok" | "missing" | "not_a_directory" | "unreadable"
///               | "marker_missing" | "marker_mismatch" | "marker_unreadable"
///               | "creating" | "reclaiming" | "reclaimed" | "quarantined"
///               | "held" | "restoring" | "recycling" | "recycled"
///               | "preserved" | "damaged",
///       "other_store": null | "<store dir>",  // the project it is of, when
///                                // that is another one than this store's
///       "torn_risk": null | "restarted" | "restart_unknown",  // see `ws verify`
///       "live": { "path": "ok"|"missing"|"not_a_directory"|"unreadable",
///                 "marker": "ok"|"missing"|"mismatch"|"unreadable"|"not_checked" },
///       "status": <the `ws status --json` document>   // only with --status,
///               | { "error": { "code", "message" } }  // and only for a tree
///     } ],                                            // that is present
///   "damaged": [ { "file": "<registry file>", "reason": "<why>" } ] }
/// ```
///
/// Oldest registration first. A workspace whose path is gone is listed with
/// `health: "missing"`, never dropped.
pub(crate) fn list_json(store: &std::path::Path, listing: &Listing, rows: &[Row]) -> JsonValue {
    let workspaces = rows
        .iter()
        .map(|row| {
            let mut object = public_record(&row.record);
            if NO_SESSIONS_ON.is_some() && row.record.session.is_some() {
                object.set("session_state", JsonValue::from("unknown"));
            }
            object.set("health", JsonValue::from(row_health(row)));
            object.set(
                "other_store",
                row.other_store.as_ref().map_or(JsonValue::Null, |other| {
                    JsonValue::from(other.to_string_lossy().as_ref())
                }),
            );
            object.set(
                "torn_risk",
                row.record
                    .torn_risk()
                    .map_or(JsonValue::Null, |risk| JsonValue::from(risk.word())),
            );
            object.set(
                "live",
                JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(path_state_text(&row.live.path))),
                    (
                        "marker",
                        JsonValue::from(marker_state_text(&row.live.marker)),
                    ),
                ])),
            );
            match &row.status {
                Some(Ok(status)) => object.set("status", status.to_json()),
                Some(Err(error)) => object.set(
                    "status",
                    JsonValue::Object(JsonObject::from([(
                        "error",
                        JsonValue::Object(error.clone()),
                    )])),
                ),
                None => {}
            }
            JsonValue::Object(object)
        })
        .collect();
    JsonValue::Object(JsonObject::from([
        ("schema", JsonValue::Int(REGISTRY_VIEW_SCHEMA)),
        ("store", JsonValue::from(store.to_string_lossy().as_ref())),
        ("count", JsonValue::Int(rows.len() as i64)),
        ("workspaces", JsonValue::Array(workspaces)),
        (
            "damaged",
            JsonValue::Array(
                listing
                    .damaged
                    .iter()
                    .map(|d| {
                        JsonValue::Object(JsonObject::from([
                            ("file", JsonValue::from(d.file.as_str())),
                            ("reason", JsonValue::from(d.reason.as_str())),
                        ]))
                    })
                    .collect(),
            ),
        ),
    ]))
}

/// A record the lifecycle is done with: reclaimed (the tree deleted, its
/// rescue recorded) or recycled (the tree taken over by another workspace or,
/// after an abandoned recycle, left on disk unregistered). The text listing
/// counts it instead of listing it unless `--all`; `--json` always lists it.
fn finished(record: &Record) -> bool {
    matches!(
        RecordState::parse(&record.state),
        Some(RecordState::Reclaimed | RecordState::Recycled)
    )
}

fn list_lines(store: &std::path::Path, listing: &Listing, rows: &[Row], all: bool) -> Vec<String> {
    let mut lines = vec![format!(
        "{} workspace(s) registered in {}",
        rows.len(),
        store.display()
    )];
    let hidden = if all {
        0
    } else {
        rows.iter().filter(|row| finished(&row.record)).count()
    };
    let rows: Vec<&Row> = rows
        .iter()
        .filter(|row| all || !finished(&row.record))
        .collect();
    let name_width = rows
        .iter()
        .map(|r| r.record.name.chars().count())
        .max()
        .unwrap_or(0);
    for row in rows {
        let word = match RecordState::parse(&row.record.state) {
            Some(RecordState::Reclaiming) => "RECLAIMING",
            Some(RecordState::Reclaimed) => "RECLAIMED",
            Some(RecordState::Restoring) => "RESTORING",
            Some(RecordState::Creating) => "CREATING",
            Some(RecordState::Recycling) => "RECYCLING",
            Some(RecordState::Recycled) => "RECYCLED",
            Some(RecordState::Preserved) => "PRESERVED",
            Some(RecordState::Damaged) => "DAMAGED",
            Some(RecordState::Quarantined) => "QUARANTINED",
            Some(RecordState::Held) => "HELD",
            Some(RecordState::Ready) | None => health_text(health(&row.live)),
        };
        let line = format!(
            "  {:<name_width$}  {word:<17}{}",
            row.record.name, row.record.path
        );
        lines.push(line);
        if let Some(other) = &row.other_store {
            lines.push(format!(
                "      {}",
                another_projects(store, &row.record, other)
            ));
            continue;
        }
        if let Some(note) = crate::ws_reclaim_verbs::state_note(store, &row.record) {
            lines.push(format!("      {note}"));
        }
        if let Some(risk) = row.record.torn_risk() {
            lines.push(format!("      {}", risk.line(store, named(&row.record))));
        }
        #[cfg(not(target_os = "macos"))]
        if let Some(admin) = checkpoint_workspace::registry::leftover_lock(&row.record) {
            lines.push(format!(
                "      ckpt's own lock is still on its worktree registration ({}): the run that \
                 made it stopped before removing it; the next {} of it removes it",
                admin.display(),
                if cfg!(windows) {
                    "`ckpt ws release` or `ckpt ws reclaim`"
                } else {
                    "`ckpt ws run`, `ws release`, `ws reclaim` or `ws new --recycle`"
                }
            ));
        }
        if let Some(session) = &row.record.session {
            use checkpoint_workspace::session::{session_state, ScopeState};
            lines.push(match session_state(session) {
                ScopeState::Running { processes } => format!(
                    "      in session since {} ({})",
                    session.started_at,
                    checkpoint_workspace::session::processes_in(processes, &session.unit)
                ),
                ScopeState::Ended => format!(
                    "      its session ({}) ended: released at the next stale reclaim",
                    session.unit
                ),
                ScopeState::CannotTell(why) => {
                    format!("      session {}: cannot tell ({why})", session.unit)
                }
            });
        } else if let Some(at) = &row.record.released_at {
            if row.record.state == STATE_READY {
                lines.push(format!("      released {at}"));
            }
        }
        if row.record.state == STATE_READY {
            match &row.live.path {
                PathState::Unreadable(why) => {
                    lines.push(format!("      cannot read the path: {why}"))
                }
                PathState::Missing if cfg!(target_os = "macos") => {
                    lines.push("      the path no longer exists; the record is kept".to_string())
                }
                PathState::Missing => lines.push(
                    "      the path no longer exists; the record is kept (re-adopt the tree if \
                     it moved)"
                        .to_string(),
                ),
                _ => {}
            }
            if let MarkerState::Unreadable(why) = &row.live.marker {
                lines.push(format!("      cannot read the marker: {why}"));
            }
        }
        match &row.status {
            Some(Ok(status)) => {
                let class = &status.classification;
                lines.extend(status.policy.lines().iter().map(|l| format!("      {l}")));
                lines.extend(
                    status
                        .policy
                        .warning_line()
                        .map(|warning| format!("      {warning}")),
                );
                lines.push(format!(
                    "      data {} / {} files, git-tracked {}, ignored {}  {}",
                    bytes(class.project_data.bytes as f64),
                    class.project_data.files,
                    bytes(class.vcs_tracked.bytes as f64),
                    bytes(class.ignored.bytes as f64),
                    vcs_text(&status.vcs)
                ));
                lines.push(format!("      saved: {}", saved_text(&status.saved)));
                if class.is_cannot_tell() {
                    lines.push(format!(
                        "      CANNOT TELL: {} unreadable path(s); run {}",
                        class.cannot_tell.len(),
                        status_command(store, &row.record.path)
                    ));
                }
            }
            Some(Err(error)) => {
                let text = |key: &str| {
                    error
                        .get(key)
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                        .to_string()
                };
                lines.push(format!(
                    "      status failed: {} ({})",
                    text("message"),
                    text("code")
                ));
            }
            None => {}
        }
    }
    for d in &listing.damaged {
        lines.push(format!("  DAMAGED {}: {}", d.file, d.reason));
    }
    if hidden > 0 {
        lines.push(format!(
            "{hidden} finished workspace(s) (reclaimed or recycled) hidden; --all shows them"
        ));
    }
    lines
}

/// What is said of the record of a workspace that is another project's.
fn another_projects(store: &std::path::Path, record: &Record, other: &std::path::Path) -> String {
    format!(
        "a workspace of another project, whose store is {}: this project is a copy of that one, \
         or its store is. No command here changes it; {} drops this project's record of it",
        other.display(),
        forget_command(store, Some(&record.workspace_id), &[])
    )
}

/// `ckpt ws path <workspace> [--json]`: the folder a workspace lives in
/// (`ws new` puts new ones in neutral `slot-NN` folders; the name lives in
/// the registry). By name, id or path; a name shared with history (a
/// reclaimed or recycled record) prefers the live workspace.
pub(crate) fn cmd_ws_path(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let selector = &parsed.positional[1];
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    let record = if cfg!(target_os = "macos") {
        registry.resolve_name_or_id(selector)?
    } else {
        registry.resolve(selector)?
    };
    let doc = JsonValue::Object(JsonObject::from([
        ("schema", JsonValue::Int(REGISTRY_VIEW_SCHEMA)),
        ("name", JsonValue::from(record.name.as_str())),
        (
            "workspace_id",
            JsonValue::from(record.workspace_id.as_str()),
        ),
        ("path", JsonValue::from(record.path.as_str())),
        ("state", JsonValue::from(record.state.as_str())),
    ]));
    // Beside the answer: a script that goes there would work in the tree of
    // the other project.
    if let Some(other) = registry.other_store(&record) {
        let whose = another_projects(&opened.root, &record, &other);
        eprintln!("ckpt: {} is {whose}", record.name);
    }
    emit(parsed, &doc, std::slice::from_ref(&record.path), stdout)?;
    Ok(0)
}

/// Record or take back a release in the registry. Outside macOS,
/// this may also clear the ready workspace's own Git lock.
pub(crate) fn cmd_ws_release(
    parsed: &ParsedArgs,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let selector = &parsed.positional[1];
    let undo = parsed.flag_bool("undo");
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    // As `ws path`: on macOS only an exact name or id selects a workspace
    // (#79); a path is resolved only on Linux.
    let record = if cfg!(target_os = "macos") {
        registry.resolve_name_or_id(selector)?
    } else {
        registry.resolve(selector)?
    };
    // What the release clears of the session (`session::release_clears`)
    // goes in its own update, which refuses a workspace that is not ready
    // without changing anything.
    let (clear, earlier_boot) = record.session.as_ref().map_or((None, None), |s| {
        let (clear, earlier) = checkpoint_workspace::session::release_clears(s, undo);
        (clear.map(str::to_owned), earlier.then(|| s.unit.clone()))
    });
    let (record, cleared) =
        registry.set_released_clearing(&record.workspace_id, !undo, clear.as_deref())?;
    let mut doc = JsonObject::new();
    doc.set("schema", JsonValue::Int(REGISTRY_VIEW_SCHEMA));
    doc.set(
        "action",
        JsonValue::from(if undo { "unreleased" } else { "released" }),
    );
    doc.set("workspace", JsonValue::Object(public_record(&record)));
    let line = match &record.released_at {
        Some(at) if cfg!(target_os = "macos") => format!(
            "released {} ({}) at {at} in the workspace registry",
            record.name, record.workspace_id
        ),
        Some(at) => format!(
            "released {} ({}) at {at}: a stale reclaim may take it once it is idle",
            record.name, record.workspace_id
        ),
        None if cfg!(target_os = "macos") => format!(
            "cleared the release of {} ({}) in the workspace registry",
            record.name, record.workspace_id
        ),
        None => format!(
            "{} ({}) is in use again: not released",
            record.name, record.workspace_id
        ),
    };
    let mut lines = vec![line];
    if let Some(unit) = clear.as_deref().filter(|_| cleared) {
        doc.set("session_cleared", JsonValue::from(unit));
    }
    if let Some(unit) = earlier_boot {
        if cleared {
            lines.push(format!(
                "the session recorded by `ckpt ws run` in an earlier boot of this machine ({unit}) \
                 was cleared on your say-so"
            ));
        } else if record.session.as_ref().is_some_and(|s| s.unit == unit) {
            lines.push(format!(
                "its session ({unit}) was recorded by `ckpt ws run` in an earlier boot of this \
                 machine and is kept: whether it ended cannot be told. If nothing of it runs any \
                 more, `ckpt ws release {}` clears it on your say-so",
                record.name
            ));
        }
    }
    if let Some(os) = NO_SESSIONS_ON.filter(|_| undo && record.session.is_some()) {
        let note = format!(
            "{os} cannot establish whether the recorded systemd session ended. The session was \
             preserved and your intent to keep the workspace was recorded."
        );
        doc.set("session_state", JsonValue::from("unknown"));
        doc.set("note", JsonValue::from(note.as_str()));
        lines.push(note);
    }
    emit(parsed, &JsonValue::Object(doc), &lines, stdout)?;
    Ok(0)
}

/// `ckpt ws verify <workspace> [--json]`: check that every file git calls
/// unmodified in a tree `ws new` made without a sync holds git's bytes, and
/// make them durable (HAZARDS H168 (c); see `checkpoint_workspace::verify`).
///
/// ```text
/// { "schema": 1, "action": "verified" | "differs" | "changed" | "nothing_to_do",
///   "workspace": <registry record without marker_nonce>,
///   "checked": n, "modified": n, "unwatched": n, "synced": n,
///   "differs": [ "<path>" ] }
/// ```
///
/// Exit 0 when verified or there was nothing to do, 1 when files differ
/// (nothing is changed then) or on a refusal, 3 when files changed while
/// they were being checked (nothing recorded).
pub(crate) fn cmd_ws_verify(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    use checkpoint_workspace::verify::VerifyAction;
    let selector = match parsed.positional.len() {
        2 => parsed.positional[1].as_str(),
        n if n < 2 => {
            return Err(usage(
                "ws verify takes the workspace to verify: a name, an id or a path",
                String::new(),
            ))
        }
        _ => {
            return Err(usage(
                "ws verify takes exactly one workspace",
                parsed.positional[2..].join(" "),
            ))
        }
    };
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    // As `ws path`: on macOS only an exact name or id selects a workspace
    // (#79); a path is resolved only on Linux.
    let record = if cfg!(target_os = "macos") {
        registry.resolve_name_or_id(selector)?
    } else {
        registry.resolve(selector)?
    };
    let outcome = checkpoint_workspace::verify::verify_tree(&registry, &record)?;
    let mut doc = JsonObject::new();
    doc.set("schema", JsonValue::Int(REGISTRY_VIEW_SCHEMA));
    doc.set("action", JsonValue::from(outcome.action.word()));
    doc.set(
        "workspace",
        JsonValue::Object(public_record(&outcome.record)),
    );
    for (key, value) in [
        ("checked", outcome.checked),
        ("modified", outcome.modified),
        ("unwatched", outcome.unwatched),
        ("synced", outcome.synced),
    ] {
        doc.set(key, JsonValue::Int(value as i64));
    }
    doc.set(
        "differs",
        JsonValue::Array(
            outcome
                .differs
                .iter()
                .map(|p| JsonValue::from(p.as_str()))
                .collect(),
        ),
    );
    let name = &outcome.record.name;
    let path = &outcome.record.path;
    let verify = verify_command(&opened.root, named(&outcome.record));
    let mut lines = Vec::new();
    match outcome.action {
        VerifyAction::NothingToDo => lines.push(format!(
            "{name}: nothing to verify (its tree was synced when it was made, was verified \
             before, or was not made by `ws new`)"
        )),
        VerifyAction::Verified => lines.push(format!(
            "verified {name} ({path}): {} tracked regular file(s) git calls unmodified hold \
             git's bytes and are on disk; {} modified and {} not watched by git \
             (skip-worktree, assume-unchanged) were left alone. It is no longer flagged as \
             possibly torn",
            outcome.checked, outcome.modified, outcome.unwatched
        )),
        VerifyAction::Changed => lines.push(format!(
            "{name}: files or git's index changed while they were being checked, so nothing \
             was recorded; run {verify} again when the tree is quiet"
        )),
        VerifyAction::Differs => {
            lines.push(format!(
                "{name} ({path}): {} file(s) git calls unmodified do not match its index (under \
                 the current filters and line-ending rules). A power loss soon after `ws new` \
                 leaves this, but so does a write git's stat check missed, so nothing was \
                 changed:",
                outcome.differs.len()
            ));
            for file in &outcome.differs {
                lines.push(format!("  {file}"));
            }
            let aside = format!(
                ".ckpt-differs-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs())
            );
            if cfg!(unix) {
                lines.push(
                    "To keep each one's current bytes and take git's back: a new directory \
                     (mkdir refuses a name that exists) takes the file by a rename, so whatever \
                     is at the name then is kept, and `git checkout-index` writes git's bytes \
                     only where nothing is (it never overwrites):"
                        .to_string(),
                );
                for file in &outcome.differs {
                    let base = file.rsplit('/').next().unwrap_or(file);
                    let kept = format!("{path}/{file}{aside}");
                    lines.push(format!(
                        "  mkdir -- {} && mv -- {} {} && git -C {} checkout-index -u -- {}",
                        shell_quote(&kept),
                        shell_quote(&format!("{path}/{file}")),
                        shell_quote(&format!("{kept}/{base}")),
                        shell_quote(path),
                        shell_quote(file)
                    ));
                }
            } else {
                lines.push(format!(
                    "To keep each one's current bytes and take git's back, make a new folder \
                     <file>{aside} (a name not taken), move the file into it, then run \
                     `git checkout-index -u -- <file>` in {path} (it writes git's bytes only \
                     where nothing is)."
                ));
            }
            lines.push(format!("then run {verify} again"));
        }
    }
    emit(parsed, &JsonValue::Object(doc), &lines, stdout)?;
    Ok(match outcome.action {
        VerifyAction::NothingToDo | VerifyAction::Verified => 0,
        VerifyAction::Differs => 1,
        VerifyAction::Changed => 3,
    })
}

#[cfg(test)]
mod tests;

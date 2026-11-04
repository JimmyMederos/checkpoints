//! `ckpt ws adopt` and `ckpt ws list`: the registry verbs (Workspaces v1,
//! build-order step 3). Registry operations only: neither moves or deletes
//! anything in a working tree.
//!
//! ```text
//! ckpt ws adopt [<path>] [--name <name>] [--store <dir>] [--json]
//! ckpt ws list  [--status] [--store <dir>] [--json]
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
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_workspace::registry::{
    liveness, AdoptKind, AdoptOutcome, AdoptRequest, Listing, Liveness, MarkerState, PathState,
    Record, Registry, MARKER_FILE, STATE_DAMAGED, STATE_PRESERVED, STATE_READY, STATE_RECLAIMED,
    STATE_RECLAIMING,
};
use checkpoint_workspace::{workspace_status, WorkspaceStatus};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store, CliError};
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
fn public_record(record: &Record) -> JsonObject {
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
        .filter(|_| opened.root.file_name().and_then(|n| n.to_str()) == Some(".checkpoints"))
        .and_then(|parent| std::fs::canonicalize(parent).ok());
    if project_dir.is_some() && std::fs::canonicalize(&tree).ok() == project_dir {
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
    let outcome = registry.adopt(AdoptRequest {
        tree: &tree,
        name: parsed.flag("name"),
        project_id: opened.config.project_id(),
    })?;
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
///           | "moved" | "copied",
///   "from": "<old path>"?,   // moved
///   "of": "<workspace_id>"?, // copied
///   "workspace": { <registry record without marker_nonce> },
///   "marker": "<path of the marker written or checked>",
///   "git_excluded": true | false | null }  // null: not a git tree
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
    JsonValue::Object(doc)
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
    };
    let mut lines = vec![head, format!("  path   {}", record.path)];
    if outcome.kind != AdoptKind::AlreadyRegistered {
        lines.push(format!("  marker {MARKER_FILE} written in the tree"));
    }
    if outcome.git_excluded == Some(false) {
        lines.push(
            "  note   could not add the marker to the repository's info/exclude; \
             git will show it as untracked"
                .to_string(),
        );
    }
    lines
}

/// The one word `ws list` shows for a row: a record that is mid-reclaim or
/// already reclaimed says so instead of reporting its (moved or deleted) path.
fn row_health(row: &Row) -> &'static str {
    match row.record.state.as_str() {
        STATE_RECLAIMING => "reclaiming",
        STATE_RECLAIMED => "reclaimed",
        checkpoint_workspace::registry::STATE_RESTORING => "restoring",
        checkpoint_workspace::registry::STATE_CREATING => "creating",
        checkpoint_workspace::registry::STATE_RECYCLING => "recycling",
        checkpoint_workspace::registry::STATE_RECYCLED => "recycled",
        STATE_PRESERVED => "preserved",
        STATE_DAMAGED => "damaged",
        _ => health(&row.live),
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
    status: Option<Result<WorkspaceStatus, JsonObject>>,
}

pub(crate) fn cmd_ws_list(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    if parsed.positional.len() > 1 {
        return Err(usage(
            "ws list takes no arguments",
            parsed.positional[1..].join(" "),
        ));
    }
    if parsed.flag_bool("stale") {
        return Err(usage(
            "ws list --stale is not available yet (stale policy arrives with ws reclaim)",
            "--stale".to_string(),
        ));
    }
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    let listing = registry.list()?;
    let mut rows: Vec<Row> = listing
        .records
        .iter()
        .map(|record| Row {
            live: liveness(record),
            record: record.clone(),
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
        &list_lines(&opened.root, &listing, &rows),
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
                // one is in the trash area or gone.
                if row.live.path != PathState::Ok || row.record.state != STATE_READY {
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
///               | "marker_missing" | "marker_mismatch" | "marker_unreadable",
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
            object.set("health", JsonValue::from(row_health(row)));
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

fn list_lines(store: &std::path::Path, listing: &Listing, rows: &[Row]) -> Vec<String> {
    let mut lines = vec![format!(
        "{} workspace(s) registered in {}",
        rows.len(),
        store.display()
    )];
    let name_width = rows
        .iter()
        .map(|r| r.record.name.chars().count())
        .max()
        .unwrap_or(0);
    for row in rows {
        let word = match row.record.state.as_str() {
            STATE_RECLAIMING => "RECLAIMING",
            STATE_RECLAIMED => "RECLAIMED",
            checkpoint_workspace::registry::STATE_RESTORING => "RESTORING",
            checkpoint_workspace::registry::STATE_CREATING => "CREATING",
            checkpoint_workspace::registry::STATE_RECYCLING => "RECYCLING",
            checkpoint_workspace::registry::STATE_RECYCLED => "RECYCLED",
            STATE_PRESERVED => "PRESERVED",
            STATE_DAMAGED => "DAMAGED",
            checkpoint_workspace::registry::STATE_QUARANTINED => "QUARANTINED",
            checkpoint_workspace::registry::STATE_HELD => "HELD",
            _ => health_text(health(&row.live)),
        };
        let line = format!(
            "  {:<name_width$}  {word:<17}{}",
            row.record.name, row.record.path
        );
        lines.push(line);
        if let Some(note) = crate::ws_reclaim_verbs::state_note(&row.record) {
            lines.push(format!("      {note}"));
        }
        if let Some(admin) = checkpoint_workspace::registry::leftover_lock(&row.record) {
            lines.push(format!(
                "      ckpt's own lock is still on its worktree registration ({}): the run that \
                 made it stopped before removing it; the next `ckpt ws run`, `ws release`, `ws \
                 reclaim` or `ws new --recycle` of it removes it",
                admin.display()
            ));
        }
        if let Some(session) = &row.record.session {
            use checkpoint_workspace::session::{session_state, ScopeState};
            lines.push(match session_state(session) {
                ScopeState::Running { processes } => format!(
                    "      in session since {} ({processes} process(es) in {})",
                    session.started_at, session.unit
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
                lines.push(format!("      {}", status.policy.describe()));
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
                        "      CANNOT TELL: {} unreadable path(s); run `ckpt ws status {}`",
                        class.cannot_tell.len(),
                        row.record.path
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
    lines
}

/// `ckpt ws path <workspace> [--json]`: the folder a workspace lives in
/// (`ws new` puts new ones in neutral `slot-NN` folders; the name lives in
/// the registry). By name, id or path; a name shared with history (a
/// reclaimed or recycled record) prefers the live workspace.
pub(crate) fn cmd_ws_path(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let selector = match parsed.positional.len() {
        2 => parsed.positional[1].clone(),
        n if n < 2 => {
            return Err(usage(
                "ws path takes a workspace: `ckpt ws path <name>`",
                String::new(),
            ))
        }
        _ => {
            return Err(usage(
                "ws path takes exactly one workspace",
                parsed.positional[2..].join(" "),
            ))
        }
    };
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    let record = registry.resolve(&selector)?;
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
    emit(parsed, &doc, std::slice::from_ref(&record.path), stdout)?;
    Ok(0)
}

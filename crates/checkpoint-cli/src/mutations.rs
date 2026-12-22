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

use checkpoint_fs::ntfs::{path_within, real_path, same_path};
use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{shell_quote, CheckpointError, JsonObject, JsonValue};

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_store::save::{
    captured_files_lane_with_notices, checkpoint, checkpoint_if_changed,
    checkpoint_onto_existing_head, CheckpointArgs,
};
use checkpoint_store::Publisher;
use checkpoint_verbs::interrupted::RestoreRun;
use checkpoint_workspace::policy::{self, detect::Kind, PolicySource, ResolvedPolicy};
use checkpoint_workspace::reclaim::{save_command, selector};
use checkpoint_workspace::{starter, tree_marker, TreeMarker};

use crate::args::ParsedArgs;
use crate::discover::{Origin, StoreLocation};
use crate::emit::emit;
use crate::store::{
    explicit_store_root, has_default_name, init_hint, locate_store, resolve_store, CliError,
    OpenedStore, DEFAULT_STORE_DIR,
};
use crate::store_exclude::keep_from_git;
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
/// store's stamped root identity byte-for-byte.
pub fn cmd_init(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    // `init` creates a store where it stands (or where --store says): it
    // never adopts a store found further up.
    crate::in_workspace::refuse_init(parsed)?;
    let store_root = explicit_store_root(parsed)?;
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

    let outcome = checkpoint_store::init_store(&store_root, &project, &root_id, now_epoch_ms)?;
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
    // A `.ckptignore` turns off that a project's build output is detected, in
    // every worktree of it.
    let detected = starter::detect(&starter::root_names(&init_project_root(parsed)?));
    if parsed.command != "protect" || starter::leaves_no_mark(&detected) {
        offer_starter_ignore(parsed, &mut payload, &mut lines)?;
    }
    let mut payload = JsonValue::Object(payload);
    keep_from_git(&store_root, &mut payload, &mut lines);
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
///
/// The guard is returned and HELD by the caller for the whole save: a restore
/// that began after the check would otherwise rewrite the tree under the
/// capture (HAZARDS R8).
///
/// Only a save that could record the mixture, or move a head the record's
/// resolution relies on, is refused: a save of another directory beside the
/// interrupted one runs (HAZARDS H135).
fn refuse_over_interrupted_restore(
    store_root: &Path,
    tree: &Path,
    publisher: &Publisher,
) -> Result<
    (
        checkpoint_verbs::restore_guard::SharedRestoreGuard,
        String,
        bool,
    ),
    CliError,
> {
    // The head this save will move: the same choice `checkpoint` makes. The
    // caller saves onto THIS head, by name, so the head that was checked is
    // the head that moves even if the current head changes before the store
    // lock is taken (H135 review).
    let heads = checkpoint_store::HeadStore::new(publisher);
    let head = heads
        .current()?
        .unwrap_or_else(|| checkpoint_store::DEFAULT_HEAD_NAME.to_string());
    // A head that exists now must still exist under the lock: one deleted
    // in between is refused, not created again (H135 review).
    let existed = heads.exists(&head)?;
    let hold = checkpoint_verbs::interrupted::refuse_while_restore_open_unless_beside(
        store_root,
        "save/interrupted-restore-present",
        tree,
        &head,
    )?;
    Ok((hold, head, existed))
}

/// `save --files --root <dir>`: capture the files lane, then run it through
/// the FULL production save verb [`checkpoint`]. Everything the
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
    let tree = save_root(parsed, &location, &opened)?;
    let publisher = Publisher::open(&opened.root)?;
    let (_restore_hold, checked_head, head_existed) =
        refuse_over_interrupted_restore(&opened.root, &tree, &publisher)?;
    let project_id = opened.config.project_id().unwrap_or("").to_string();
    let root_id = opened.config.root_id().unwrap_or("").to_string();

    // THE CALLER NAMED THE CAPTURE ROOT; nothing is inferred. The lane value
    // comes from the one capture helper in checkpoint-store.
    let detected = detected_output(&tree, &opened.root);
    let request = CaptureRequest {
        store_root: Some(opened.root.clone()),
        ignore: detected.as_ref().map(|policy| policy.ignore.clone()),
        ..CaptureRequest::default()
    };
    let (files_payload, file_notices) =
        captured_files_lane_with_notices(&publisher, &tree, &request)?;

    // parent/promote: None/false — derivation and rescue live inside
    // checkpoint(); the head is the current one, checked above.
    // Like `git commit`, a save that would record exactly the head's tip
    // writes no new checkpoint unless asked to (--allow-unchanged).
    let ts = now_iso();
    let skip_unchanged = !parsed.flag_bool("allow-unchanged");
    let save = |args: &CheckpointArgs<'_>| {
        if head_existed {
            checkpoint_onto_existing_head(
                &publisher,
                &project_id,
                &root_id,
                now_epoch_ms,
                args,
                skip_unchanged,
            )
        } else if skip_unchanged {
            checkpoint_if_changed(&publisher, &project_id, &root_id, now_epoch_ms, args)
        } else {
            checkpoint(&publisher, &project_id, &root_id, now_epoch_ms, args)
        }
    };
    let receipt = save(&CheckpointArgs {
        lanes: vec![("files".to_string(), files_payload)],
        producer_app: "ckpt",
        producer_version: env!("CARGO_PKG_VERSION"),
        ts: &ts,
        parent: None,
        head: Some(&checked_head),
        promote: false,
        source_tree: Some(&tree),
        message: message.as_deref(),
    })?;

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
    // A retry that completed the interrupted save returns that checkpoint,
    // which may already carry this very message.
    let recorded = record.value().get("message").and_then(JsonValue::as_str);
    if receipt.unchanged && message.is_some() && recorded != message.as_deref() {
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
        lines.extend(notice_lines(&n.code, n.total_skipped, &n.rows));
        let mut row = JsonObject::from([
            ("level", JsonValue::from(n.level.as_str())),
            ("code", JsonValue::from(n.code.as_str())),
            ("total_skipped", JsonValue::from(n.total_skipped as i64)),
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
    notice_rows.extend(receipt.notices.iter().cloned().map(JsonValue::Object));

    let mut payload = JsonObject::from([
        ("record", JsonValue::Object(record.value().clone())),
        ("head", JsonValue::Object(receipt.head.clone())),
        ("checkpoint_id", JsonValue::from(record_id.as_str())),
        ("unchanged", JsonValue::Bool(receipt.unchanged)),
        ("root", JsonValue::from(tree.display().to_string())),
    ]);
    if let Some(policy) = &detected {
        lines.extend(policy.lines());
        lines.push("  that is not saved; with an empty .ckptignore here all of it is".to_string());
        payload.set("policy", policy.to_json());
    }
    if let Some(rescue) = &receipt.rescue_head {
        payload.set("rescue_head", JsonValue::from(rescue.as_str()));
    }
    if let Some(displaced) = &receipt.displaced_tip {
        payload.set("displaced_tip", JsonValue::from(displaced.as_str()));
    }
    if !notice_rows.is_empty() {
        payload.set("notices", JsonValue::Array(notice_rows));
    }
    let mut payload = JsonValue::Object(payload);
    keep_from_git(&opened.root, &mut payload, &mut lines);
    emit(parsed, &payload, &lines, stdout)?;
    Ok(0)
}

/// The build output in `tree` that a save leaves out though no `.ckptignore` says
/// so, by the rules for a workspace, but for the `bin/` of .NET: settings that
/// somebody wrote are beside the program there (`appsettings.Local.json`).
/// `None`: there is none, or a file says what is left out.
fn detected_output(tree: &Path, store: &Path) -> Option<ResolvedPolicy> {
    std::fs::symlink_metadata(tree.join(checkpoint_capture::IGNORE_FILE)).err()?;
    let policy = policy::resolve(tree, store).ok()?;
    if policy.source != PolicySource::Auto {
        return None;
    }
    policy.without(Kind::DotnetBin)
}

/// An ordinary restore into `root`, told what the saves of `root` leave out
/// though no `.ckptignore` in it says so: they do not have it, so a restore
/// that deleted it could not be taken back by loading a later save. The plan reads
/// the root's own file, and refuses a root that is no directory.
pub(crate) fn restore_into(root: &Path, store: &Path) -> Result<RestoreRun, CliError> {
    let own_file = root.join(checkpoint_capture::IGNORE_FILE);
    let mut run = RestoreRun::default();
    if root.is_dir() && std::fs::symlink_metadata(own_file).is_err() {
        run.left_out = policy::left_out_of(root, store)?;
    }
    Ok(run)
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
            Some(parent) if has_default_name(&location.path) => {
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
        .filter(|_| has_default_name(&location.path))
        .and_then(|parent| real_path(parent).ok());
    let same_dir = |tree: &Path| {
        project_dir
            .as_deref()
            .is_some_and(|dir| real_path(tree).is_ok_and(|tree| same_path(&tree, dir)))
    };
    let marked = found
        .and_then(|found| found.workspace_tree.clone())
        .or_else(|| checkpoint_workspace::says_workspace(&root).then(|| root.clone()))
        .or_else(|| registered_workspace(opened, &root, found, project_dir.as_deref()))
        .filter(|tree| !same_dir(tree))
        .or_else(|| workspace_above(opened, &root, project_dir.as_deref()));
    if let Some(tree) = marked {
        let guidance = if cfg!(target_os = "macos") {
            "Saving to a workspace's own head is unavailable on macOS.".to_string()
        } else if cfg!(windows) {
            // Of the store the tree belongs to, which this one need not be.
            let store = checkpoint_workspace::workspace_store(&tree).ok().flatten();
            let command = save_command(
                store.as_deref().unwrap_or(&opened.root),
                &tree.to_string_lossy(),
            );
            format!("{command} saves the tree onto the workspace's own head.")
        } else if let Ok(TreeMarker::Workspace { store, record }) = tree_marker(&tree) {
            format!(
                "It is the workspace {}: {} saves the tree onto the workspace's own head.",
                record.name,
                save_command(&store, selector(&record))
            )
        } else {
            "Use `ckpt ws save <name>` (`ckpt ws list` shows the names): \
             it saves the tree onto the workspace's own head."
                .to_string()
        };
        return Err(refusal(
            "save/workspace-tree",
            format!(
                "{} is a workspace tree (registered, or marked with {WORKSPACE_MARKER}). Saving it onto the \
                 project's head would record the wrong directory there. {guidance}",
                tree.display()
            ),
            JsonObject::from([("tree", JsonValue::from(tree.display().to_string()))]),
        )
        .into());
    }

    if !stated {
        if let Some(recorded) = recorded_root_id(opened, &root)? {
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
    let root = real_path(root).ok();
    let cwd = found
        .and(std::env::current_dir().ok())
        .and_then(|cwd| real_path(&cwd).ok());
    let mut live = listing
        .records
        .iter()
        .filter(|record| !checkpoint_workspace::registry::is_history(&record.state));
    live.find_map(|record| {
        let tree = real_path(Path::new(&record.path)).ok()?;
        if project_dir.is_some_and(|dir| same_path(&tree, dir)) {
            return None;
        }
        let is_root = root.as_deref().is_some_and(|root| same_path(root, &tree));
        let inside = cwd.as_deref().is_some_and(|cwd| path_within(cwd, &tree));
        (is_root || inside).then_some(tree)
    })
}

/// The workspace of this store that `root` is a folder of, by the registry or
/// by the marker of a folder above it: its files belong on the workspace's
/// head (HAZARDS H64). Not for a project whose own directory is inside a
/// workspace, or for a folder of that project. A workspace of another store is
/// no business of this one: whoever names the root and the store said so.
fn workspace_above(
    opened: &OpenedStore,
    root: &Path,
    project_dir: Option<&Path>,
) -> Option<PathBuf> {
    let root = real_path(root).ok()?;
    let above = |tree: &Path| {
        path_within(&root, tree)
            && !same_path(&root, tree)
            && !project_dir.is_some_and(|dir| path_within(&root, dir) && path_within(dir, tree))
    };
    let store = real_path(&opened.root).unwrap_or_else(|_| opened.root.clone());
    // A marker that is there and cannot be read may be this store's.
    let marked = |tree: &Path| {
        checkpoint_workspace::says_workspace(tree)
            && match checkpoint_workspace::workspace_store(tree) {
                Ok(named) => named
                    .is_some_and(|named| same_path(&real_path(&named).unwrap_or(named), &store)),
                Err(err) => err.code != "ws/status-identity",
            }
    };
    if let Some(tree) = root.ancestors().find(|at| above(at) && marked(at)) {
        return Some(tree.to_path_buf());
    }
    let registry = checkpoint_workspace::registry::Registry::open(&opened.root);
    let listing = registry.list().ok()?;
    listing
        .records
        .iter()
        .filter(|record| !checkpoint_workspace::registry::is_history(&record.state))
        .filter_map(|record| real_path(Path::new(&record.path)).ok())
        .find(|tree| above(tree))
}

/// The root identity the current head's latest checkpoint was captured
/// from, or `None` when the store has no head yet (nothing to compare with).
/// A head whose checkpoint cannot be read is an error, never "no identity".
fn recorded_root_id(opened: &OpenedStore, root: &Path) -> Result<Option<String>, CliError> {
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
    let record = opened.store.records.read(&record_id).map_err(|error| {
        checkpoint_store::save::unreadable_tip(
            &opened.store.heads,
            &opened.store.records,
            resolved.head.as_deref().unwrap_or(DEFAULT_HEAD),
            error,
        )
    })?;
    // The list itself is not asked: a save onto a head whose list has lost a
    // part is what writes that part anew.
    let payload = open_lane(
        &opened.store.blobs,
        &opened.store.registry,
        &record,
        FILES_LANE,
    )
    .map(|lane| lane.payload)
    .map_err(|error| {
        // The record itself is fine, so a save onto it works once the
        // directory does not have to be confirmed from the list.
        let mut error = flatten(error);
        let damaged = ["cas/corrupt-object", "cas/missing-object"].contains(&error.code);
        error.message = format!(
            "{}. That object begins the file list of the current head's checkpoint and says which \
             directory it was saved from, so nothing was saved now. If {} is the project of this \
             store, `ckpt save --root {} --store {}` saves it{}",
            error.message,
            root.display(),
            shell_quote(&root.to_string_lossy()),
            shell_quote(&opened.root.to_string_lossy()),
            if damaged {
                ", and writes the object anew if the files are the same as in that checkpoint"
            } else {
                ""
            },
        );
        error
    })?;
    Ok(payload
        .as_object()
        .and_then(|object| object.get("root_id"))
        .and_then(JsonValue::as_str)
        .map(str::to_string))
}

use checkpoint_history::lanes::{open_lane, FILES_LANE};

fn flatten(err: checkpoint_history::error::Error) -> CheckpointError {
    err.into_checkpoint("store read")
}

/// The lines of one capture notice of a save: how much was skipped, and WHAT,
/// for the notices whose rows a person must see to act on (the contents of a
/// mount point or of a nested worktree are not saved; naming the directory is
/// the point).
pub(crate) fn notice_lines(code: &str, total: usize, rows: &[(String, String)]) -> Vec<String> {
    let more = |shown: usize| if total > shown { ", ..." } else { "" };
    match code {
        // Not a skip: one line saying what could not be detected.
        "files/mount-table-unreadable" => {
            let why = rows.first().map_or("", |(_, kind)| kind.as_str());
            return vec![format!("!! {code}: {why}")];
        }
        "files/nested-worktree-skipped" => {
            let shown: Vec<&str> = rows.iter().take(3).map(|(path, _)| path.as_str()).collect();
            return vec![format!(
                "!! {code}: {total} nested Git worktree(s) not saved here: {}{}; each is saved \
                 on its own, {}with `ckpt ws adopt <path>` once and then `ckpt ws save <path>`",
                shown.join(", "),
                more(shown.len()),
                if cfg!(target_os = "linux") {
                    "by `ckpt protect`, or "
                } else {
                    ""
                },
            )];
        }
        _ => {}
    }
    let mut lines = vec![format!(
        "!! {code}: skipped {total} entr{}",
        if total == 1 { "y" } else { "ies" }
    )];
    if code == "files/mount-point-skipped" {
        for (path, _) in rows {
            lines.push(format!("   not saved: {path} is a separate filesystem"));
        }
        if total > rows.len() {
            lines.push(format!("   and {} more (see --json)", total - rows.len()));
        }
    }
    lines
}

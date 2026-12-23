//! `ckpt ws save` and `ckpt ws reclaim` (Workspaces v1, build-order step 4).
//!
//! ```text
//! ckpt ws save    <name|id|path> [--store <dir>] [--json]
//! ckpt ws reclaim <name|id|path> [--dry-run | --yes] [--keep-branch]
//!                                [--store <dir>] [--json]
//! ```
//!
//! The store is `--store`, else the store the workspace marker of the tree
//! you are in names, else the nearest `.checkpoints` above (`crate::store`).
//!
//! `ws save` captures the workspace's tree (its own `.ckptignore`) onto the
//! workspace's head in the store with the same machinery as `ckpt save`; a
//! tree that matches the head writes nothing. Exit 0, or 1 on a refusal.
//!
//! `ws reclaim` deletes the whole tree after rescuing its project data, and
//! is consequence-first like every destructive verb here: `--dry-run`
//! prints the plan and writes nothing; without `--yes` it prints the same
//! plan and refuses; `--yes` runs it. Exit codes follow `ws status`: 0 done
//! (or, for `--dry-run`, "this would go ahead"), 1 a refusal (for `--dry-run`:
//! "this would refuse"), 3 "cannot tell" (an unreadable path or unreadable
//! version-control state). The `--json` documents are specified on
//! `checkpoint_workspace::reclaim::ReclaimPlan::to_json` and
//! [`reclaimed_json`].

use std::io::Write;

use checkpoint_format::config::StoreConfig;
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_workspace::reclaim::{
    self, public_record, Location, Plan, ReclaimOptions, ReclaimPlan, ReclaimReport, RescueState,
    ResumePlan, SaveOutcome, SavedBy, VcsReclaim,
};
use checkpoint_workspace::registry::{
    Record, Registry, STATE_CREATING, STATE_DAMAGED, STATE_HELD, STATE_PRESERVED,
    STATE_QUARANTINED, STATE_RECLAIMED, STATE_RECLAIMING, STATE_RECYCLED, STATE_RECYCLING,
    STATE_RESTORING,
};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store, CliError};
use crate::ws_verbs::short;

const SCHEMA: i64 = 1;

/// How many ignored roots the human plan lists before "and N more".
const IGNORED_ROOTS_SHOWN: usize = 20;

fn usage(message: &str, got: String) -> CliError {
    refusal(
        "cli/usage",
        message,
        JsonObject::from([("got", JsonValue::from(got))]),
    )
    .into()
}

fn count(value: u64) -> JsonValue {
    JsonValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

fn one_selector<'a>(parsed: &'a ParsedArgs, verb: &str) -> Result<&'a str, CliError> {
    match parsed.positional.len() {
        2 => Ok(parsed.positional[1].as_str()),
        n if n < 2 => Err(usage(
            &format!("ws {verb} takes the workspace to act on: a name, an id or a path"),
            String::new(),
        )),
        _ => Err(usage(
            &format!("ws {verb} takes exactly one workspace"),
            parsed.positional[2..].join(" "),
        )),
    }
}

// ---------------------------------------------------------------------
// ws save
// ---------------------------------------------------------------------

pub(crate) fn cmd_ws_save(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let selector = one_selector(parsed, "save")?;
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    let record = registry.resolve(selector)?;
    let outcome = save_one(&registry, &opened.config, &record, SavedBy::Hand)?;
    emit(
        parsed,
        &saved_json(&outcome),
        &saved_lines(&outcome),
        stdout,
    )?;
    Ok(0)
}

/// Before `tree` is saved onto the head of `workspace_id`: refused only when
/// the workspace is, holds or sits inside an interrupted restore's directory,
/// or its head is one the restore's record relies on (HAZARDS H135, R7).
pub(crate) fn beside_a_restore(
    registry: &Registry,
    tree: &str,
    workspace_id: &str,
) -> Result<checkpoint_verbs::restore_guard::SharedRestoreGuard, CheckpointError> {
    checkpoint_verbs::interrupted::refuse_while_restore_open_unless_beside(
        registry.store(),
        "ws/interrupted-restore-present",
        std::path::Path::new(tree),
        reclaim::head_name(workspace_id),
    )
}

/// The save of one workspace, by `ws save` or by a run of `ckpt protect`.
pub(crate) fn save_one(
    registry: &Registry,
    config: &StoreConfig,
    record: &Record,
    by: SavedBy,
) -> Result<SaveOutcome, CheckpointError> {
    let _restore_hold = beside_a_restore(registry, &record.path, &record.workspace_id)?;
    let ident = reclaim::identity_from(config.project_id(), config.root_id());
    reclaim::save_workspace(registry, &ident, record, by)
}

/// The `ws save --json` document (schema 1):
///
/// ```text
/// { "schema": 1, "action": "saved" | "unchanged",
///   "workspace": { <registry record without marker_nonce> },
///   "head": "<workspace head>", "checkpoint_id": "<id>", "serial": "<short>",
///   "unchanged": bool, "files": n, "bytes": n,
///   "policy": { "source", "file", "inherited", "hash", .. },  // the .ckptignore used
///   "notices": [ { "level", "code", "rows": [ { "path", "kind" } ] }
///                | { "level", "code", "message" } ] }
/// ```
fn saved_json(outcome: &SaveOutcome) -> JsonValue {
    let receipt = &outcome.receipt;
    JsonValue::Object(JsonObject::from([
        ("schema", JsonValue::Int(SCHEMA)),
        (
            "action",
            JsonValue::from(if receipt.unchanged {
                "unchanged"
            } else {
                "saved"
            }),
        ),
        (
            "workspace",
            JsonValue::Object(public_record(&outcome.record)),
        ),
        ("head", JsonValue::from(receipt.head.as_str())),
        (
            "checkpoint_id",
            JsonValue::from(receipt.checkpoint_id.as_str()),
        ),
        ("serial", JsonValue::from(receipt.serial.as_str())),
        ("unchanged", JsonValue::Bool(receipt.unchanged)),
        ("files", count(outcome.files)),
        ("bytes", count(outcome.bytes)),
        ("policy", outcome.policy.to_json()),
        (
            "notices",
            JsonValue::Array(
                receipt
                    .notices
                    .iter()
                    .map(|n| {
                        JsonValue::Object(JsonObject::from([
                            ("level", JsonValue::from(n.level.as_str())),
                            ("code", JsonValue::from(n.code.as_str())),
                            ("total_skipped", count(n.total_skipped as u64)),
                            (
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
                            ),
                        ]))
                    })
                    .chain(receipt.store_notices.iter().cloned().map(JsonValue::Object))
                    .collect(),
            ),
        ),
    ]))
}

fn saved_lines(outcome: &SaveOutcome) -> Vec<String> {
    let receipt = &outcome.receipt;
    let mut lines = vec![if receipt.unchanged {
        format!(
            "nothing changed since {} on head {}; no checkpoint written ({})",
            receipt.serial, receipt.head, outcome.record.name
        )
    } else {
        format!(
            "saved {} onto head {} ({}: {} files, {})",
            receipt.serial,
            receipt.head,
            outcome.record.name,
            outcome.files,
            bytes(outcome.bytes as f64)
        )
    }];
    lines.extend(outcome.policy.lines());
    lines.extend(
        outcome
            .policy
            .warning_line()
            .map(|warning| format!("!! {warning}")),
    );
    for notice in &receipt.notices {
        lines.extend(crate::mutations::notice_lines(
            &notice.code,
            notice.total_skipped,
            &notice.rows,
        ));
    }
    lines
}

// ---------------------------------------------------------------------
// ws reclaim
// ---------------------------------------------------------------------

/// The registry a `ws reclaim` (and `ws reclaim --stale`) works with.
///
/// THE RESTORE GUARD, SHARED, FOR THE WHOLE RUN (HAZARDS R13 residual): a
/// restore that begins in a workspace after the reclaim's last look at the
/// restore record cannot start while a run that may move a tree (`acting`)
/// holds it, so the tree is not moved out from under a restore that is
/// writing into it. That run reads the restore record THROUGH the hold
/// (HAZARDS R19), when it plans and in its last look before the rename: the
/// record judged is the one in the `restore/` the lock stands in, and one that
/// cannot be read refuses the reclaim. A look (`--dry-run`, or a run that will
/// not delete) only asks whether a restore is running and leaves nothing
/// behind.
pub(crate) fn reclaim_registry(
    store_root: &std::path::Path,
    acting: bool,
) -> Result<Registry, CliError> {
    use checkpoint_verbs::restore_guard::RestoreGuard;
    let registry = Registry::open(store_root);
    if !acting {
        RestoreGuard::probe(store_root)?;
        return Ok(registry);
    }
    let hold = std::sync::Arc::new(RestoreGuard::acquire_shared(store_root)?);
    let read = reclaim::RestoreRecordReader::new(move || hold.inspect_intent());
    Ok(registry.with_restore_record(read))
}

pub(crate) fn cmd_ws_reclaim(
    parsed: &ParsedArgs,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let stale = parsed.flag_bool("stale");
    let move_back = parsed.flag_bool("move-back");
    if stale && move_back {
        return Err(usage(
            "--stale and --move-back contradict each other",
            "--stale --move-back".to_string(),
        ));
    }
    if stale {
        return crate::ws_stale_verbs::cmd_ws_reclaim_stale(parsed, stdout);
    }
    for flag in ["idle", "grace", "released-only", "sudo-scan", "purge-only"] {
        if parsed.flag(flag).is_some() || parsed.flag_bool(flag) {
            return Err(usage(
                &format!("--{flag} goes with --stale"),
                format!("--{flag}"),
            ));
        }
    }
    let selector = one_selector(parsed, "reclaim")?;
    let dry_run = parsed.flag_bool("dry-run");
    if move_back {
        if dry_run {
            return Err(usage(
                "--move-back takes no --dry-run: it moves the workspace back",
                "--move-back --dry-run".to_string(),
            ));
        }
        return crate::ws_stale_verbs::cmd_ws_move_back(parsed, selector, stdout);
    }
    let yes = parsed.flag_bool("yes");
    let opened = resolve_store(parsed)?;
    checkpoint_reconcile::restore_command::with_recovery_store(&opened.root, || {
        reclaim_in_store(parsed, selector, dry_run, yes, &opened, stdout)
    })
}

fn reclaim_in_store(
    parsed: &ParsedArgs,
    selector: &str,
    dry_run: bool,
    yes: bool,
    opened: &crate::store::OpenedStore,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let acting = yes && !dry_run;
    let registry = reclaim_registry(&opened.root, acting)?;
    let record = registry.resolve(selector)?;
    // One reclaim of a workspace at a time, held from before the plan is made
    // until the run returns (HAZARDS H170). A look takes nothing.
    let _lock = if acting {
        Some(registry.reclaim_lock(&record.workspace_id)?)
    } else {
        None
    };
    // The record as it is now that no other reclaim can be changing it.
    let record = if acting {
        let record = registry.resolve(&record.workspace_id)?;
        checkpoint_format::seam::pause_point("ws-reclaim:locked-before-plan");
        record
    } else {
        record
    };
    let ident = reclaim::identity_from(opened.config.project_id(), opened.config.root_id());
    let options = ReclaimOptions {
        keep_branch: parsed.flag_bool("keep-branch"),
        stale: false,
        recycle: false,
    };
    let name = reclaim::selector(&record).to_string();
    #[cfg(windows)]
    let _progress = (!parsed.flag_bool("json")).then(show_progress);
    let plan = reclaim::plan(&registry, record, &options)?;

    match &plan {
        Plan::AlreadyReclaimed(record) => {
            let report = reclaim::execute(&registry, &ident, plan.clone())?;
            emit(
                parsed,
                &reclaimed_json(&report, dry_run),
                &already_lines(registry.store(), record),
                stdout,
            )?;
            Ok(0)
        }
        Plan::Resume(resume) => {
            let lines = resume_lines(resume);
            if dry_run || !yes {
                emit(parsed, &resume.to_json(dry_run), &lines, stdout)?;
                if dry_run {
                    return Ok(0);
                }
                return Err(needs_yes(&name));
            }
            if !parsed.flag_bool("json") {
                for line in &lines {
                    writeln!(stdout, "{line}").map_err(CliError::from)?;
                }
            }
            match reclaim::execute(&registry, &ident, plan.clone()) {
                Ok(report) => {
                    emit(
                        parsed,
                        &reclaimed_json(&report, false),
                        &reclaimed_lines(registry.store(), &report),
                        stdout,
                    )?;
                    Ok(0)
                }
                // A tree or record that cannot be shown to be the right one is
                // "cannot tell": it leaves as the envelope and exits 3 through
                // `refusal::exit_code_for`, exactly like a fresh run.
                Err(err) => Err(err.into()),
            }
        }
        Plan::Fresh(fresh) => {
            let lines = plan_lines(fresh, dry_run);
            let verdict_code = match fresh.verdict() {
                "cannot_tell" => 3,
                "refused" => 1,
                _ => 0,
            };
            if dry_run || !yes || verdict_code != 0 {
                emit(parsed, &fresh.to_json(dry_run), &lines, stdout)?;
                if dry_run {
                    return Ok(verdict_code);
                }
                if let Some(blocker) = fresh.blockers.first() {
                    if verdict_code == 3 {
                        return Ok(3);
                    }
                    return Err(
                        refusal(blocker.code, blocker.message.clone(), blocker.detail()).into(),
                    );
                }
                return Err(needs_yes(&name));
            }
            if !parsed.flag_bool("json") {
                for line in &lines {
                    writeln!(stdout, "{line}").map_err(CliError::from)?;
                }
            }
            match reclaim::execute(&registry, &ident, plan.clone()) {
                Ok(report) => {
                    emit(
                        parsed,
                        &reclaimed_json(&report, false),
                        &reclaimed_lines(registry.store(), &report),
                        stdout,
                    )?;
                    Ok(0)
                }
                // `ws/cannot-tell` exits 3 through `refusal::exit_code_for`.
                Err(err) => Err(err.into()),
            }
        }
    }
}

/// Windows: a reclaim asks every entry of the tree who uses it, which takes
/// seconds for a large one, so what takes long is named on standard error.
/// Through a handle of its own: this run holds the lock of `std::io::stderr`
/// from its beginning to its end, and another thread would wait for that.
#[cfg(windows)]
pub(crate) fn show_progress() -> Option<reclaim::progress::Shown> {
    use std::os::windows::io::AsHandle;
    let own = std::io::stderr().as_handle().try_clone_to_owned().ok()?;
    let own = std::fs::File::from(own);
    Some(reclaim::progress::show(move |line| {
        let _ = (&own).write_all(format!("ckpt: {line}\n").as_bytes());
    }))
}

fn needs_yes(name: &str) -> CliError {
    refusal(
        "ws/reclaim-needs-yes",
        reclaim_confirmation(name).describe(|code| {
            format!("reclaim deletes the whole tree. Read the plan above, then run {code}")
        }),
        JsonObject::new(),
    )
    .into()
}

fn reclaim_confirmation(name: &str) -> checkpoint_reconcile::restore_command::RestoreCommand {
    use checkpoint_reconcile::restore_command::{render, Destination};
    render(
        "ws reclaim",
        Some(name),
        None,
        &["--yes"],
        Destination::default(),
    )
}

fn row(label: &str, text: String) -> String {
    format!("  {label:<14}{text}")
}

fn totals(files: u64, size: u64) -> String {
    format!("{files} files, {}", bytes(size as f64))
}

fn vcs_lines(plan: &ReclaimPlan) -> Vec<String> {
    match &plan.vcs {
        VcsReclaim::None => vec![row("vcs", "no git repository here".to_string())],
        VcsReclaim::Unsupported { kind, reason } => {
            vec![row("vcs", format!("{kind}: {reason}"))]
        }
        VcsReclaim::Unknown { reason } => {
            vec![row("vcs", format!("UNKNOWN ({reason})"))]
        }
        VcsReclaim::Git(git) => {
            use checkpoint_workspace::reclaim::Storage;
            let place = match (&git.branch, &git.head) {
                (Some(branch), Some(head)) => format!("{branch} @ {}", short(head)),
                (Some(branch), None) => format!("{branch} (no commits yet)"),
                (None, Some(head)) => format!("detached @ {}", short(head)),
                (None, None) => "no commits yet".to_string(),
            };
            let layout = match (git.storage, git.linked) {
                (Storage::InsideTree, _) => {
                    "standalone clone: its repository is deleted with the tree"
                }
                (Storage::Outside, true) => "linked worktree: the repository stays",
                (Storage::Outside, false) => "the repository is outside the tree and stays",
            };
            let mut out = vec![row("vcs", format!("git {place} ({layout})"))];
            let unpushed = if git.storage == Storage::InsideTree {
                git.unpushed_all
            } else {
                git.unpushed_head
            };
            let mut detail = format!("{unpushed} unpushed commit(s)");
            if git.storage == Storage::InsideTree {
                detail.push_str(&format!(
                    ", {} stash entr{}",
                    git.stashes,
                    if git.stashes == 1 { "y" } else { "ies" }
                ));
            }
            if git.storage == Storage::Outside && git.unpushed_head > 0 && plan.keep_branch {
                detail.push_str(&format!(
                    "; --keep-branch: they stay on {} in {}",
                    git.branch.as_deref().unwrap_or("the repository"),
                    git.common_dir.display()
                ));
            }
            if let Some(kind) = git.in_progress {
                detail.push_str(&format!("; {kind} in progress"));
            }
            out.push(row("", detail));
            if git.storage == Storage::Outside && git.linked {
                out.push(row(
                    "",
                    format!(
                        "the worktree's registration in {} is removed afterwards",
                        git.common_dir.display()
                    ),
                ));
            }
            out
        }
    }
}

fn plan_lines(plan: &ReclaimPlan, dry_run: bool) -> Vec<String> {
    let record = &plan.record;
    let mut lines = vec![format!(
        "ws reclaim plan for {} ({})",
        record.name, record.workspace_id
    )];
    lines.push(reclaim::LEGACY_SAFETY_WARNING.to_string());
    lines.push(row("tree", record.path.clone()));
    if plan.resumed_in_place {
        lines.push(row(
            "resuming",
            "an earlier reclaim of this workspace stopped before moving the tree".to_string(),
        ));
    }
    if let Some(status) = &plan.status {
        let class = &status.classification;
        lines.extend(status.policy.lines().iter().map(|l| format!("  {l}")));
        lines.extend(status.policy.warning_line().map(|w| format!("  {w}")));
        let rescue = match &plan.rescue {
            RescueState::Already { checkpoint } => format!(
                "head {} already holds the tree (checkpoint {}); no new checkpoint",
                plan.head,
                short(checkpoint)
            ),
            RescueState::New {
                added,
                modified,
                removed,
                sample,
            } => {
                let shown: Vec<&str> = sample.iter().take(3).map(String::as_str).collect();
                format!(
                    "a new checkpoint on head {} ({} added, {} changed, {} removed since its \
                     last save: {})",
                    plan.head,
                    added,
                    modified,
                    removed,
                    shown.join(", ")
                )
            }
            RescueState::First => format!("the first checkpoint on head {}", plan.head),
            RescueState::Unknown { reason } => format!("UNKNOWN ({reason})"),
        };
        lines.push(row("rescue", rescue));
        let (files, size) = plan.saved_totals();
        lines.push(row(
            "saved",
            format!(
                "{} saved, then deleted with the tree ({} project data, {} git-tracked)",
                totals(files, size),
                totals(class.project_data.files, class.project_data.bytes),
                totals(class.vcs_tracked.files, class.vcs_tracked.bytes)
            ),
        ));
        lines.push(row(
            "freed",
            if class.ignored.files == 0 && class.ignored.bytes == 0 {
                "nothing unsaved: no file here is ignored".to_string()
            } else {
                format!(
                    "{} NOT saved ({}), freed without rescue",
                    totals(class.ignored.files, class.ignored.bytes),
                    status.policy.basis()
                )
            },
        ));
        lines.push(row("policy", plan.policy_basis()));
        // EVERY ignored root, by path: what the plan frees without rescue is
        // never summarised away. The first screenful here, all of it in --json.
        let roots = plan.ignored_by_path();
        for (index, root) in roots.iter().take(IGNORED_ROOTS_SHOWN).enumerate() {
            lines.push(row(
                if index == 0 { "ignored" } else { "" },
                format!(
                    "{:<40} {:>8} files {:>10}",
                    root.path,
                    root.files,
                    bytes(root.bytes as f64)
                ),
            ));
        }
        if roots.len() > IGNORED_ROOTS_SHOWN {
            lines.push(row(
                "",
                format!(
                    "and {} more (see --json)",
                    roots.len() - IGNORED_ROOTS_SHOWN
                ),
            ));
        }
    }
    lines.extend(vcs_lines(plan));
    if let Some(lost) = plan.named_streams.as_ref().and_then(|s| s.sentence()) {
        lines.push(row("NOT saved", lost));
    }
    lines.push(row(
        "trash",
        format!(
            "{} (the tree's path is free the moment it is renamed there)",
            plan.trash_path.display()
        ),
    ));
    for blocker in &plan.blockers {
        lines.push(format!(
            "  {} [{}] {}",
            if blocker.cannot_tell {
                "CANNOT TELL"
            } else {
                "REFUSED"
            },
            blocker.code,
            blocker.message
        ));
    }
    lines.push(if dry_run {
        if plan.blockers.is_empty() {
            "this was a dry run: nothing was written or deleted. To reclaim, re-run with --yes"
                .to_string()
        } else {
            "this was a dry run: nothing was written or deleted, and a real run would refuse \
             for the reason(s) above"
                .to_string()
        }
    } else if plan.blockers.is_empty() {
        "reclaiming:".to_string()
    } else {
        "nothing was written or deleted".to_string()
    });
    lines
}

fn resume_lines(plan: &ResumePlan) -> Vec<String> {
    let record = &plan.record;
    let mut lines = vec![format!(
        "ws reclaim of {} ({}) is already under way",
        record.name, record.workspace_id
    )];
    lines.push(reclaim::LEGACY_SAFETY_WARNING.to_string());
    lines.push(row("state", record.state.clone()));
    lines.push(row(
        "where",
        match plan.location {
            Location::InTrash => "the tree is in the trash area".to_string(),
            Location::Gone => "the tree is gone".to_string(),
        },
    ));
    lines.push(row("note", plan.note.clone()));
    if let Some(info) = &record.reclaim {
        lines.push(row("phase", info.phase.clone()));
        lines.push(row(
            "rescue",
            format!(
                "head {} at checkpoint {}",
                record.rescue_head.as_deref().unwrap_or("?"),
                short(info.rescue_checkpoint.as_deref().unwrap_or("?"))
            ),
        ));
    }
    lines.push(
        reclaim_confirmation(reclaim::selector(record))
            .describe(|code| format!("re-run with --yes to finish: {code}")),
    );
    lines
}

fn already_lines(store: &std::path::Path, record: &Record) -> Vec<String> {
    let info = record.reclaim.as_ref();
    let mut lines = vec![format!(
        "{} ({}) was already reclaimed{}; nothing to do",
        record.name,
        record.workspace_id,
        info.and_then(|i| i.reclaimed_at.as_deref())
            .map(|t| format!(" at {t}"))
            .unwrap_or_default()
    )];
    lines.extend(restore_lines(store, record));
    lines
}

fn restore_lines(store: &std::path::Path, record: &Record) -> Vec<String> {
    let Some(head) = record.rescue_head.as_deref() else {
        return Vec::new();
    };
    use checkpoint_reconcile::restore_command::{
        preview_in_empty_dir, preview_in_store_empty_dir, render, Destination,
    };
    let files = preview_in_empty_dir(head);
    // Each names the store, so it can be pasted in any folder.
    if cfg!(windows) {
        let files = preview_in_store_empty_dir(store, head);
        return vec![
            row("rescue head", head.to_string()),
            row(
                "restore",
                format!(
                    "{} (puts the workspace back at its path, then use --yes)",
                    reclaim::restore_command(store, record, &["--dry-run"])
                ),
            ),
            row("", format!("or the files alone: {files}")),
        ];
    }
    let workspace = render(
        "ws restore",
        Some(reclaim::selector(record)),
        None,
        &["--dry-run"],
        Destination::default(),
    );
    vec![
        row("rescue head", head.to_string()),
        row(
            "restore",
            format!(
                "{} (puts the workspace back at its path, then use --yes)",
                workspace.plain()
            ),
        ),
        row("", format!("or the files alone: {files}")),
    ]
}

fn reclaimed_lines(store: &std::path::Path, report: &ReclaimReport) -> Vec<String> {
    let record = &report.record;
    let info = record.reclaim.as_ref();
    let mut lines = vec![format!(
        "reclaimed {} ({}){}",
        record.name,
        record.workspace_id,
        if report.resumed {
            " (finished an earlier run)"
        } else {
            ""
        }
    )];
    if let Some(info) = info {
        lines.push(row(
            "rescue",
            format!(
                "{} held on head {} at checkpoint {}{}",
                totals(info.saved_files, info.saved_bytes),
                report.rescue_head,
                short(report.rescue_checkpoint.as_deref().unwrap_or("?")),
                if report.wrote_checkpoint {
                    ""
                } else {
                    " (already saved; no new checkpoint)"
                }
            ),
        ));
    }
    if let Some(note) = info.and_then(|i| i.note.as_deref()) {
        lines.push(row("note", note.to_string()));
    }
    if report.objects_verified > 0 {
        lines.push(row(
            "verified",
            format!(
                "{} object(s), {} read back and re-hashed; the tree matched the head",
                report.objects_verified,
                bytes(report.bytes_verified as f64)
            ),
        ));
    }
    if report.delta_rescues > 0 {
        lines.push(row(
            "delta",
            format!(
                "{} extra rescue(s) of files written after the first save",
                report.delta_rescues
            ),
        ));
    }
    // The plan's test: an ignored empty file is still something ignored.
    let (ignored_files, ignored_bytes) =
        info.map_or((0, 0), |i| (i.ignored_files, i.ignored_bytes));
    lines.push(row(
        "freed",
        if ignored_files == 0 && ignored_bytes == 0 {
            format!("{} (none of it ignored)", bytes(report.bytes_freed as f64))
        } else {
            format!(
                "{} ({} of it not saved: ignored by its policy)",
                bytes(report.bytes_freed as f64),
                totals(ignored_files, ignored_bytes)
            )
        },
    ));
    if let Some(cleanup) = info.and_then(|i| i.vcs_cleanup.as_ref()) {
        lines.push(row(
            "git",
            format!(
                "worktree registration {}{}",
                cleanup.state,
                cleanup
                    .detail
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default()
            ),
        ));
    }
    lines.extend(restore_lines(store, record));
    lines
}

/// The document for a completed (or already completed) reclaim (schema 1):
///
/// ```text
/// { "schema": 1, "action": "reclaimed" | "already_reclaimed", "executed": bool,
///   "workspace": { <registry record without marker_nonce> },
///   "rescue_head": "<head>", "rescue_checkpoint": "<id>", "wrote_checkpoint": bool,
///   "delta_rescues": n, "objects_verified": n, "bytes_verified": n,
///   "bytes_freed": n, "resumed": bool, "already_reclaimed": bool,
///   "saved": { "files", "bytes" }, "ignored_freed": { "files", "bytes" },
///   "vcs_cleanup": { "kind", "state", "detail", ... } | null }
/// ```
fn reclaimed_json(report: &ReclaimReport, dry_run: bool) -> JsonValue {
    let mut doc = report.to_json().into_object().unwrap_or_default();
    doc.set("schema", JsonValue::Int(SCHEMA));
    doc.set("safety", reclaim::legacy_safety());
    doc.set(
        "action",
        JsonValue::from(if report.already_reclaimed {
            "already_reclaimed"
        } else {
            "reclaimed"
        }),
    );
    doc.set("dry_run", JsonValue::Bool(dry_run));
    doc.set("executed", JsonValue::Bool(!report.already_reclaimed));
    doc.set(
        "workspace",
        JsonValue::Object(public_record(&report.record)),
    );
    JsonValue::Object(doc)
}

/// The state words `ws list` uses for a record that is not simply `ready`.
pub(crate) fn state_note(store: &std::path::Path, record: &Record) -> Option<String> {
    let sweep = reclaim::sweep_command(store);
    let back = reclaim::move_back_command(store, reclaim::selector(record));
    match record.state.as_str() {
        STATE_PRESERVED => Some("PRESERVED: recovery archives retained; physical remnants may remain; no further deletion is allowed".to_string()),
        STATE_RECLAIMING | STATE_RECLAIMED | STATE_CREATING | STATE_RESTORING
        | STATE_RECYCLING | STATE_RECYCLED | STATE_QUARANTINED | STATE_HELD
            if cfg!(target_os = "macos") =>
        {
            Some("Workspace recovery is unavailable on macOS. Keep any remaining tree and recovery artifacts.".to_string())
        }
        // The linked prototype's commands are archived at tag
        // `archive/prototypes-2026-11-02` in the private archive (not on main).
        STATE_RECLAIMING if record.backend == "broker-linked-prototype" => Some("RECLAIMING: use the linked operation status and preserve commands; ordinary reclaim cannot resume this operation".to_string()),
        STATE_RECLAIMING
            if record
                .reclaim
                .as_ref()
                .is_some_and(|i| i.due_at.is_some()) =>
        {
            let phase = match record.reclaim.as_ref() {
                Some(info) if checkpoint_workspace::reclaim::purge_not_begun(info) => "purging",
                Some(info) => info.phase.as_str(),
                None => "",
            };
            Some(match phase {
                "deleting" => format!(
                    "RECLAIMING: its purge matched the rescue and the delete stopped part way; {sweep} (or {}) finishes it",
                    reclaim::named_command(store, reclaim::selector(record), "--yes")
                ),
                "purging" => format!(
                    "RECLAIMING: a purge stopped part way; {sweep} purges it again (every check repeated), {back} returns it"
                ),
                _ => format!(
                    "RECLAIMING: a stale reclaim stopped before its quarantine; {sweep} continues it, {back} returns it"
                ),
            })
        }
        STATE_RECLAIMING => Some(format!(
            "RECLAIMING: finish it with {}",
            reclaim::named_command(store, reclaim::selector(record), "--yes")
        )),
        STATE_RECYCLING => {
            let info = record.recycle.as_ref();
            let into = info.map_or("?", |i| i.into_name.as_str());
            Some(format!(
                "RECYCLING into `{into}` (phase {}); {} finishes it, {} lets go of it",
                info.map_or("?", |i| i.phase.as_str()),
                reclaim::new_command(store, into, "--continue"),
                if cfg!(windows) {
                    reclaim::new_command(store, into, "--abandon")
                } else {
                    "`--abandon`".to_string()
                }
            ))
        }
        STATE_RECYCLED => {
            let info = record.recycle.as_ref();
            Some(format!(
                "recycled into `{}`; its rescue {}: {} brings it back",
                info.map_or("?", |i| i.into_name.as_str()),
                info.and_then(|i| i.rescue_tip())
                    .map_or("?", |c| c.get(..12).unwrap_or(c)),
                reclaim::restore_elsewhere(store, &record.workspace_id)
            ))
        }
        STATE_QUARANTINED => {
            let info = record.reclaim.as_ref();
            Some(format!(
                "quarantined in {} until {}; then {sweep} deletes it if it still matches its rescue; {back} returns it now",
                info.map_or("", |i| i.trash_path.as_str()),
                info.and_then(|i| i.due_at.as_deref()).unwrap_or("?"),
            ))
        }
        STATE_HELD => Some(format!(
            "HELD in {}: {}; nothing deletes it; {back} returns it",
            record.reclaim.as_ref().map_or("", |i| i.trash_path.as_str()),
            record
                .reclaim
                .as_ref()
                .and_then(|i| i.note.as_deref())
                .unwrap_or("no reason recorded"),
        )),
        STATE_DAMAGED => Some(format!(
            "DAMAGED: {}",
            record
                .reclaim
                .as_ref()
                .and_then(|i| i.note.as_deref())
                .unwrap_or("the tree is gone and the rescue could not be verified")
        )),
        STATE_RECLAIMED => {
            let info = record.reclaim.as_ref();
            let head = record.rescue_head.as_deref().unwrap_or("none");
            let back = reclaim::restore_command(store, record, &["--dry-run"]);
            Some(format!(
                "reclaimed{}: rescue head {head}, freed {}; {back} shows how it comes back",
                info.and_then(|i| i.reclaimed_at.as_deref())
                    .map(|t| format!(" {t}"))
                    .unwrap_or_default(),
                bytes(info.and_then(|i| i.bytes_freed).unwrap_or(0) as f64),
            ))
        }
        STATE_CREATING if cfg!(windows) => Some(format!(
            "CREATING at {}: a `ws new` stopped part way; {}",
            record.path,
            reclaim::unfinished_new(store, record)
        )),
        STATE_CREATING => Some(format!(
            "CREATING at {}: a `ws new` stopped part way; {} finishes it, `--abandon` undoes it",
            record.path,
            reclaim::new_command(store, &record.name, "--continue")
        )),
        STATE_RESTORING => Some(format!(
            "RESTORING to {}: a restore stopped part way (its rescue is held out of GC retention \
             until it ends); {}",
            record
                .restore
                .as_ref()
                .map_or(record.path.as_str(), |op| op.target.as_str()),
            reclaim::unfinished_restore(store, record)
        )),
        _ => reclaim::if_removed(store, record),
    }
}

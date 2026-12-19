//! `ckpt ws new`: a new agent workspace (a linked git worktree, registered).
//!
//! ```text
//! ckpt ws new <name> [--rev <git-rev>] [--branch <new-branch> | --detach]
//!                    [--path <dir>] [--sync] [--threads <n>] [--dry-run]
//!                    [--store <dir>] [--json]
//! ckpt ws new <name> --recycle [<the flags above but --path>] [--sudo-scan] [--no-fallback]
//! ckpt ws new <name> --recycle-from <workspace|slot> [...]
//! ckpt ws new <name> --continue | --abandon
//! ```
//!
//! `--recycle` turns a released workspace's tree into the new workspace in
//! place (`checkpoint_workspace::recycle`): the eligible one whose commit
//! differs least, or a fresh `ws new` when none is (`--no-fallback`
//! refuses instead). `--recycle-from` names the one to take, and refuses
//! with the reason when it cannot be. Two flags rather than an optional
//! value: the argument parser has no optional-value flags, and a bare
//! `--recycle <x>` would read `<x>` as a second name.
//!
//! Creates; never replaces. It deletes only what it made and nobody else
//! saw: the staging of a tree that was never placed, and its own marker in
//! a tree it lets go of (every other file of a placed tree is kept). No
//! `--yes`: nothing existing is at stake. Exit 0 done (for `--dry-run`: "this would go ahead"), 1 a refusal,
//! 2 usage. The protocol is in `checkpoint_workspace::create`; the `--json`
//! documents are `NewPlan::to_json` and `NewReport::to_json`.

use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_reconcile::Durability;
use checkpoint_workspace::create::{self, BranchChoice, Method, NewRequest, Resume};
use checkpoint_workspace::recycle;
use checkpoint_workspace::registry::Registry;

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{has_default_name, resolve_store, CliError};
use crate::ws_sudo_scan::Need;
use crate::ws_verbs::short;

fn usage(message: impl Into<String>, got: String) -> CliError {
    refusal(
        "cli/usage",
        message.into(),
        JsonObject::from([("got", JsonValue::from(got))]),
    )
    .into()
}

pub(crate) fn cmd_ws_new(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let name = match parsed.positional.len() {
        2 => parsed.positional[1].clone(),
        n if n < 2 => {
            return Err(usage(
                "ws new takes the new workspace's name: `ckpt ws new <name>`",
                String::new(),
            ))
        }
        _ => {
            return Err(usage(
                "ws new takes exactly one name",
                parsed.positional[2..].join(" "),
            ))
        }
    };
    let detach = parsed.flag_bool("detach");
    let branch = match (parsed.flag("branch"), detach) {
        (Some(_), true) => {
            return Err(usage(
                "--branch and --detach contradict each other",
                "--branch --detach".to_string(),
            ))
        }
        (Some(b), false) => BranchChoice::Named(b.to_string()),
        (None, true) => BranchChoice::Detach,
        (None, false) => BranchChoice::Default,
    };
    let resume = match (parsed.flag_bool("continue"), parsed.flag_bool("abandon")) {
        (true, true) => {
            return Err(usage(
                "--continue and --abandon contradict each other",
                "--continue --abandon".to_string(),
            ))
        }
        (true, false) => Resume::Continue,
        (false, true) => Resume::Abandon,
        (false, false) => Resume::No,
    };
    let recycle_from = parsed.flag("recycle-from").map(str::to_string);
    let recycle = parsed.flag_bool("recycle") || recycle_from.is_some();
    let dry_run = parsed.flag_bool("dry-run");
    if dry_run {
        let mode = match resume {
            Resume::Continue => Some("--continue"),
            Resume::Abandon => Some("--abandon"),
            Resume::No => None,
        };
        if let Some(mode) = mode {
            return Err(usage(
                format!("{mode} takes no --dry-run: it resolves an interrupted ws new"),
                format!("{mode} --dry-run"),
            ));
        }
    }
    if resume != Resume::No
        && (parsed.flag("rev").is_some()
            || parsed.flag("branch").is_some()
            || detach
            || parsed.flag("path").is_some()
            || recycle)
    {
        return Err(usage(
            "--continue and --abandon take the interrupted run as it was recorded: no --rev, \
             --branch, --detach, --path or --recycle",
            String::new(),
        ));
    }
    let threads = match parsed.flag("threads") {
        None => checkpoint_reconcile::default_write_threads(),
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if (1..=64).contains(&n) => n,
            _ => {
                return Err(usage(
                    format!("--threads takes a whole number from 1 to 64; got {raw:?}"),
                    raw.to_string(),
                ))
            }
        },
    };
    let opened = resolve_store(parsed)?;
    // The project is the directory holding the store.
    let project_dir = opened
        .root
        .parent()
        .filter(|_| has_default_name(&opened.root));
    if let Some(dir) = project_dir {
        if let Err(err) = checkpoint_fs::ntfs::canonicalize_plain(dir) {
            if err.kind() == std::io::ErrorKind::InvalidInput {
                return Err(refusal(
                    "ws/new-no-project",
                    format!("ws new cannot use the project at {}: {err}", dir.display()),
                    JsonObject::new(),
                )
                .into());
            }
        }
    }
    let project_root = project_dir
        .and_then(|p| checkpoint_fs::ntfs::canonicalize_plain(p).ok())
        .ok_or_else(|| {
            CliError::from(refusal(
                "ws/new-no-project",
                format!(
                    "the store {} is not a project's `.checkpoints` directory, so there is no \
                     project repository to make a worktree of; run ws new in the project",
                    opened.root.display()
                ),
                JsonObject::new(),
            ))
        })?;
    if parsed.flag_bool("sync") && parsed.flag_bool("no-sync") {
        return Err(usage(
            "--sync and --no-sync contradict each other",
            "--sync --no-sync".to_string(),
        ));
    }
    // A recycle syncs the files it places unless --no-sync (it removes
    // files, and a name it placed must have its bytes). A new tree holds
    // nothing git does not: it gets one filesystem barrier only with --sync
    // (the record keeps the boot, so a resume after a restart builds it
    // again: H168). A resumed run keeps the mode it recorded.
    let recycle_durability = if parsed.flag_bool("no-sync") {
        Durability::Recreatable
    } else {
        Durability::Durable
    };
    let fresh_durability = if parsed.flag_bool("sync") {
        Durability::Durable
    } else {
        Durability::Recreatable
    };
    let mut request = NewRequest {
        store: opened.root.clone(),
        project_root,
        project_id: opened.config.project_id().map(str::to_string),
        root_id: opened.config.root_id().map(str::to_string),
        name,
        rev: parsed.flag("rev").map(str::to_string),
        branch,
        path: parsed.flag("path").map(PathBuf::from),
        durability: recycle_durability,
        threads,
        threads_explicit: parsed.flag("threads").is_some(),
        resume,
    };
    let registry = Registry::open(&opened.root);
    let ident = checkpoint_workspace::reclaim::identity_from(
        opened.config.project_id(),
        opened.config.root_id(),
    );
    if recycle && parsed.flag("path").is_some() {
        return Err(usage(
            "--recycle keeps the recycled tree where it is (its build output only works there): \
             no --path",
            "--path".to_string(),
        ));
    }
    if parsed.flag_bool("no-fallback") && !recycle {
        return Err(usage(
            "--no-fallback goes with --recycle",
            "--no-fallback".to_string(),
        ));
    }
    let interrupted = resume != Resume::No && recycle::is_interrupted(&registry, &request.name)?;
    // Only a recycle, or the --continue of one, scans processes, so only
    // they read CKPT_SUDO_SCAN (--abandon does not).
    let sudo_scan = if recycle || (interrupted && resume == Resume::Continue) {
        crate::ws_sudo_scan::sudo_scan_requested(parsed.flag_bool("sudo-scan"))?
    } else {
        parsed.flag_bool("sudo-scan")
    };
    if interrupted {
        let report = recycle::resume(
            &registry,
            &ident,
            &request,
            resume == Resume::Abandon,
            sudo_scan,
        )
        .map_err(|err| with_next(parsed, sudo_scan, err))?;
        emit(
            parsed,
            &report.to_json(),
            &recycle_lines(registry.store(), &report),
            stdout,
        )?;
        return Ok(0);
    }
    let mut fallback: Option<Fallback> = None;
    if recycle {
        let choice = match &recycle_from {
            Some(from) => recycle::Choice::Named(from.clone()),
            None => recycle::Choice::Auto,
        };
        let request = recycle::RecycleRequest {
            new: request.clone(),
            choice,
            sudo_scan,
        };
        let planned = if dry_run {
            recycle::preview(&registry, request)
        } else {
            recycle::plan(&registry, request)
        }
        .map_err(|err| with_next(parsed, sudo_scan, err))?;
        match planned {
            recycle::Planned::Recycle(plan) => {
                if dry_run {
                    emit(parsed, &plan.to_json(), &recycle_plan_lines(&plan), stdout)?;
                    return Ok(0);
                }
                let report = recycle::execute(&registry, &ident, *plan)?;
                emit(
                    parsed,
                    &report.to_json(),
                    &recycle_lines(registry.store(), &report),
                    stdout,
                )?;
                return Ok(0);
            }
            recycle::Planned::Nothing {
                reason, considered, ..
            } => {
                // A refusal writes nothing, so the same command can be run again.
                let refused = parsed.flag_bool("no-fallback") || recycle_from.is_some();
                let next = next_steps(parsed, &considered, sudo_scan, dry_run || refused);
                if refused {
                    return Err(refusal(
                        "ws/recycle-none",
                        format!("nothing was recycled: {reason}"),
                        JsonObject::from([
                            ("considered", recycle::considered_json(&considered)),
                            ("next", crate::ws_sudo_scan::strings_json(&next)),
                        ]),
                    )
                    .into());
                }
                fallback = Some(Fallback {
                    reason,
                    considered,
                    next,
                });
            }
        }
    }
    request.durability = fresh_durability;
    let retry_request = request.clone();
    if dry_run {
        let plan = create::preview(&registry, request)?;
        let mut lines = vec![format!(
            "would create workspace {} at {}",
            plan.request.name,
            plan.target.display()
        )];
        lines.push(row(
            "commit",
            format!("{} ({})", short(&plan.commit), plan.rev),
        ));
        lines.push(row(
            "branch",
            match &plan.branch {
                Some(b) => format!("{b} (new)"),
                None => "none (detached)".to_string(),
            },
        ));
        lines.push(row(
            "how",
            match &plan.method {
                Method::Fast => match plan.cached_checkpoint() {
                    Some(id) => format!("from the store (checkpoint {})", short(id)),
                    None => "from the store, importing the commit's tree first".to_string(),
                },
                Method::Git { reason } if cfg!(target_os = "macos") => {
                    format!("private Git checkout, because {reason}")
                }
                Method::Git { reason } => format!("git worktree add, because {reason}"),
            },
        ));
        let mut doc = plan.to_json();
        add_fallback(&mut doc, &mut lines, &fallback);
        emit(parsed, &doc, &lines, stdout)?;
        return Ok(0);
    }
    let plan = create::plan(&registry, request)?;
    // Two `ws new` started together pick the same lowest free slot; the one
    // that finds it claimed (nothing of it was written) takes the next.
    let mut attempt = create::execute(&registry, plan);
    let mut tries = 0;
    while let Err(err) = &attempt {
        let raced = matches!(
            err.code,
            "ws/new-path-claimed" | "ws/new-target-appeared" | "ws/new-target-exists"
        );
        if !raced
            || retry_request.path.is_some()
            || retry_request.resume != Resume::No
            || tries >= 8
        {
            break;
        }
        tries += 1;
        attempt = create::plan(&registry, retry_request.clone())
            .and_then(|plan| create::execute(&registry, plan));
    }
    let report = attempt?;
    let mut lines = Vec::new();
    if report.record.state == "abandoned" {
        lines.push(format!(
            "abandoned the unfinished `ws new {}`: ckpt no longer records it (what is left on \
             disk and in git, if anything, is said below)",
            report.record.name
        ));
    } else {
        lines.push(format!(
            "created workspace {} at {}",
            report.record.name, report.record.path
        ));
        lines.push(row(
            "git",
            format!(
                "{} at {}{}",
                match &report.branch {
                    Some(b) => format!("new branch {b}"),
                    None => "detached".to_string(),
                },
                short(&report.commit),
                if report.index_prepared {
                    "; index written from the checkout (git status is clean and quick)"
                } else {
                    ""
                }
            ),
        ));
        lines.push(row(
            "how",
            match &report.method {
                Method::Fast => format!(
                    "from the store{}: {} file(s), {} link(s), {}{}",
                    if report.imported {
                        " (tree imported first)"
                    } else {
                        ""
                    },
                    report.files,
                    report.links,
                    bytes(report.bytes as f64),
                    if report.synced { ", synced" } else { "" }
                ),
                Method::Git { reason } if cfg!(target_os = "macos") => {
                    format!("private Git checkout, because {reason}")
                }
                Method::Git { reason } => {
                    format!(
                        "git worktree add (the slow path){}, because {reason}",
                        if report.synced { ", synced" } else { "" }
                    )
                }
            },
        ));
        if let Some(grant) = report.opened_with() {
            lines.push(row(
                "access",
                format!(
                    "private to you and the system; {} lets another account read it (its name \
                     in place of ACCOUNT)",
                    checkpoint_reconcile::restore_command::fenced(&grant)
                ),
            ));
        } else if let Some(why) = report.access_changed() {
            lines.push(row(
                "access",
                format!(
                    "not private to you any more, as `ws new` makes it ({why}): whoever was let \
                     in can still get in. {} lists who may use it",
                    checkpoint_reconcile::restore_command::fenced(&format!(
                        "icacls {}",
                        checkpoint_format::shell_quote(&report.record.path)
                    ))
                ),
            ));
        }
        let timing: Vec<String> = report
            .timings
            .iter()
            .map(|(k, v)| format!("{k} {v} ms"))
            .collect();
        lines.push(row("time", timing.join(", ")));
        if cfg!(target_os = "macos") && report.record.torn_risk().is_some() {
            lines.push(format!(
                "The checkout is unsynced (restart_unknown). Run `ckpt ws verify {}`.",
                report.record.name
            ));
        }
    }
    for note in &report.notes {
        lines.push(row("note", note.clone()));
    }
    let mut doc = report.to_json();
    add_fallback(&mut doc, &mut lines, &fallback);
    emit(parsed, &doc, &lines, stdout)?;
    Ok(0)
}

/// Why a `--recycle` made a fresh workspace instead.
struct Fallback {
    reason: String,
    considered: Vec<recycle::Considered>,
    /// Commands that would let a recycle go ahead (see [`next_steps`]).
    next: Vec<String>,
}

/// A `--recycle` that found nothing to recycle made a fresh workspace: the
/// document says so (`recycle: {fallback, warm_build_lost, reason, next,
/// considered}`), and so do the lines. When released trees were there, the
/// build output in them was not reused: the lines say that, not just
/// "fresh".
fn add_fallback(doc: &mut JsonValue, lines: &mut Vec<String>, fallback: &Option<Fallback>) {
    let Some(Fallback {
        reason,
        considered,
        next,
    }) = fallback
    else {
        return;
    };
    let lost = !considered.is_empty();
    if let JsonValue::Object(o) = doc {
        o.set(
            "recycle",
            JsonValue::Object(JsonObject::from([
                ("fallback", JsonValue::Bool(true)),
                ("warm_build_lost", JsonValue::Bool(lost)),
                ("reason", JsonValue::from(reason.as_str())),
                ("next", crate::ws_sudo_scan::strings_json(next)),
                ("considered", recycle::considered_json(considered)),
            ])),
        );
    }
    lines.push(row(
        "recycle",
        if lost {
            format!(
                "NOT recycled: a fresh workspace instead, so the warm build (the build output \
                 in a released tree) is lost. {reason}"
            )
        } else {
            format!("nothing recycled, so a fresh workspace instead: {reason}")
        },
    ));
    for command in next {
        lines.push(row("", format!("run: {command}")));
    }
}

/// What to run so that a recycle refused only for processes the holder
/// scan could not inspect goes ahead. `same_command`: no workspace was
/// made, so this very command line, plus `--sudo-scan`, is the one to run;
/// otherwise the name is taken now and the next recycle needs a new one.
fn next_steps(
    parsed: &ParsedArgs,
    considered: &[recycle::Considered],
    sudo_scan: bool,
    same_command: bool,
) -> Vec<String> {
    let blocked = considered.iter().any(recycle::Considered::needs_sudo_scan);
    crate::ws_sudo_scan::next_steps(
        &parsed.argv,
        Need::of(blocked, sudo_scan),
        (!same_command).then_some("ckpt ws new <next-name> --recycle --sudo-scan"),
    )
}

/// A refusal of a recycle's plan or `--continue` that processes the holder
/// scan could not inspect caused (`--recycle-from`'s `ws/cannot-tell`)
/// gets `next` in its details. Nothing was made, so this command line, with
/// `--sudo-scan`, is the one to run again.
fn with_next(
    parsed: &ParsedArgs,
    sudo_scan: bool,
    mut err: checkpoint_format::CheckpointError,
) -> checkpoint_format::CheckpointError {
    let seen = !checkpoint_workspace::activity::uninspectable_of(&err.detail).is_empty();
    let next = crate::ws_sudo_scan::next_steps(&parsed.argv, Need::of(seen, sudo_scan), None);
    if !next.is_empty() {
        err.detail
            .set("next", crate::ws_sudo_scan::strings_json(&next));
    }
    err
}

fn recycle_plan_lines(plan: &recycle::RecyclePlan) -> Vec<String> {
    let mut lines = vec![format!(
        "would recycle {} ({}) into workspace {} at {}",
        plan.old.name,
        plan.old.workspace_id,
        plan.source.request.name,
        plan.tree.display()
    )];
    lines.push(row(
        "commit",
        format!("{} ({})", short(&plan.source.commit), plan.source.rev),
    ));
    lines.push(row(
        "branch",
        match &plan.source.branch {
            Some(b) => format!("{b} (new); {} keeps its branch", plan.old.name),
            None => "none (detached)".to_string(),
        },
    ));
    lines.push(row(
        "drift",
        plan.drift.map_or("unknown".to_string(), |n| {
            format!("about {n} path(s) differ from the tree's commit")
        }),
    ));
    lines.push(row(
        "rescue",
        format!(
            "{} file(s), {} saved and proven before anything changes",
            plan.saved.0,
            bytes(plan.saved.1 as f64)
        ),
    ));
    lines.push(row(
        "carried",
        format!(
            "{} file(s){} of rebuildable output kept as it is ({}{})",
            plan.carried.0,
            carried_size(plan.carried.1),
            if plan.carried.2.is_empty() {
                "nothing is ignored".to_string()
            } else {
                plan.carried.2.join(", ")
            },
            size_unmeasured(plan.carried.1)
        ),
    ));
    let mut policy = plan.policy.lines().into_iter();
    lines.extend(policy.next().map(|first| row("policy", first)));
    lines.extend(policy.map(|root| row("", root)));
    for c in &plan.considered {
        if let Some((code, why)) = &c.refusal {
            lines.push(row("skipped", format!("{}: {why} [{code}]", c.name)));
        }
    }
    for note in &plan.tool_state {
        lines.push(row("state", note.clone()));
    }
    for note in &plan.notes {
        lines.push(row("note", note.clone()));
    }
    lines
}

fn recycle_lines(store: &Path, report: &recycle::RecycleReport) -> Vec<String> {
    let mut lines = Vec::new();
    if report.abandoned {
        lines.push(format!(
            "abandoned the unfinished recycle into `{}`",
            report.record.name
        ));
    } else {
        lines.push(format!(
            "recycled {} into workspace {} at {}",
            report.old.name, report.record.name, report.record.path
        ));
        lines.push(row(
            "git",
            format!(
                "{} at {}; {}",
                match &report.branch {
                    Some(b) => format!("new branch {b}"),
                    None => "detached".to_string(),
                },
                short(&report.commit),
                report.git.detail
            ),
        ));
        lines.push(row(
            "files",
            format!(
                "{} removed, {} written, {} kept as they were{}",
                report.removed,
                report.written,
                report.kept,
                if report.rehashed > 0 {
                    format!(" ({} read again to be sure)", report.rehashed)
                } else {
                    String::new()
                }
            ),
        ));
        if !report.carried.2.is_empty() || report.carried.1.unwrap_or(0) > 0 {
            lines.push(row(
                "carried",
                format!(
                    "{} file(s){} of rebuildable output ({}{})",
                    report.carried.0,
                    carried_size(report.carried.1),
                    report.carried.2.join(", "),
                    size_unmeasured(report.carried.1)
                ),
            ));
        }
        lines.push(row(
            "rescue",
            format!(
                "{}: {} brings {}'s files back",
                report
                    .rescue
                    .iter()
                    .map(|c| short(c).to_string())
                    .collect::<Vec<_>>()
                    .join(" + "),
                checkpoint_workspace::reclaim::restore_elsewhere(store, &report.old.workspace_id),
                report.old.name
            ),
        ));
        // `plan.candidates` is measured from the start of the plan, so it
        // includes `plan`; `total` is the whole run, the plan included.
        let timing: Vec<String> = report
            .timings
            .iter()
            .map(|(k, v)| match *k {
                "plan.candidates" => format!("{k} {v} ms (includes plan)"),
                _ => format!("{k} {v} ms"),
            })
            .collect();
        lines.push(row("time", timing.join(", ")));
    }
    for note in &report.notes {
        lines.push(row("note", note.clone()));
    }
    for note in &report.tool_state {
        lines.push(row("state", format!("{note} (reported, not cleared)")));
    }
    lines
}

/// `, <size>` of the carried output, or nothing where its size was not
/// measured (a recycle on Linux counts it by name only).
fn carried_size(measured: Option<u64>) -> String {
    measured.map_or_else(String::new, |b| format!(", {}", bytes(b as f64)))
}

/// `; size not measured` where the carried output was counted by name only,
/// so the line does not read as if it had no size.
fn size_unmeasured(measured: Option<u64>) -> &'static str {
    if measured.is_none() {
        "; size not measured"
    } else {
        ""
    }
}

fn row(label: &str, text: String) -> String {
    format!("  {label:<8} {text}")
}

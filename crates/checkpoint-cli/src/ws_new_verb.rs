//! `ckpt ws new`: a new agent workspace (a linked git worktree, registered).
//!
//! ```text
//! ckpt ws new <name> [--rev <git-rev>] [--branch <new-branch> | --detach]
//!                    [--path <dir>] [--sync | --no-sync] [--threads <n>] [--dry-run]
//!                    [--fresh] [--sudo-scan] [--store <dir>] [--json]
//! ckpt ws new <name> --recycle [<the flags above but --path>] [--sudo-scan] [--no-fallback]
//! ckpt ws new <name> --recycle-from <workspace|slot> [...]
//! ckpt ws new <name> --continue | --abandon
//! ```
//!
//! Without a route flag ckpt chooses between a fresh tree and a recycle
//! (`crate::ws_new_route`). `--recycle` turns a released workspace's tree
//! into the new workspace in place (`checkpoint_workspace::recycle`): the eligible one whose commit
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
use crate::store_exclude::keep_from_git;
use crate::ws_new_route::{next_steps, row, with_next, Asked, Route};
use crate::ws_reclaim_verbs::beside_a_restore;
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
            || recycle
            || parsed.flag_bool("fresh"))
    {
        return Err(usage(
            "--continue and --abandon take the interrupted run as it was recorded: no --rev, \
             --branch, --detach, --path, --recycle or --fresh",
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
    let request = NewRequest {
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
    if recycle && parsed.flag_bool("fresh") {
        return Err(usage(
            "--fresh and --recycle contradict each other",
            "--fresh --recycle".to_string(),
        ));
    }
    if parsed.flag_bool("no-fallback") && !recycle {
        return Err(usage(
            "--no-fallback goes with --recycle",
            "--no-fallback".to_string(),
        ));
    }
    let asked = Asked::of(parsed, recycle);
    let interrupted = match resume {
        Resume::No => None,
        _ => recycle::interrupted(&registry, &request.name)?,
    };
    // Only a recycle, or the --continue of one, scans processes, so only
    // they read CKPT_SUDO_SCAN (--abandon does not). The automatic route
    // reads it once it found a released workspace (below).
    let sudo_scan = if recycle || (interrupted.is_some() && resume == Resume::Continue) {
        crate::ws_sudo_scan::sudo_scan_requested(parsed.flag_bool("sudo-scan"))?
    } else {
        parsed.flag_bool("sudo-scan")
    };
    if let Some(new) = interrupted {
        // It saves what changed since onto the old workspace's head.
        let _restore_hold = match &new.recycled_from {
            Some(from) if resume == Resume::Continue => {
                Some(beside_a_restore(&registry, &new.path, &from.workspace_id)?)
            }
            _ => None,
        };
        let report = recycle::resume(
            &registry,
            &ident,
            &request,
            resume == Resume::Abandon,
            sudo_scan,
        )
        .map_err(|err| with_next(parsed, sudo_scan, err))?;
        let mut doc = report.to_json();
        let mut lines = recycle_lines(registry.store(), &report);
        if !report.abandoned {
            keep_from_git(registry.store(), &mut doc, &mut lines);
        }
        emit(parsed, &doc, &lines, stdout)?;
        return Ok(0);
    }
    let mut route = Route::of_asked(asked);
    let mut fresh_request = request.clone();
    fresh_request.durability = fresh_durability;
    let plan_fresh = |request: NewRequest| {
        if dry_run {
            create::preview(&registry, request)
        } else {
            create::plan(&registry, request)
        }
    };
    // The automatic route plans once: a new tree when nothing of the project
    // is released (its listing of the registry says so: nothing more is
    // looked at), else the source half, which the recycle plan takes over.
    // The fresh tree is planned only when it is the one to make.
    let mut fresh_plan = None;
    if resume == Resume::No && asked == Asked::Auto {
        let mut plan = create::plan_auto(&registry, request.clone(), dry_run)?;
        if plan.released {
            let source = Some(plan);
            match try_recycle(
                parsed, &registry, &ident, &request, sudo_scan, source, stdout,
            )? {
                Tried::Done => return Ok(0),
                Tried::Fresh(why) => route = Some(why),
            }
        } else {
            plan.request.durability = fresh_durability;
            route = Some(Route::fresh(
                "no workspace of this project is released",
                true,
            ));
            fresh_plan = Some(plan);
        }
    } else if resume == Resume::No && route.is_none() {
        match try_recycle(parsed, &registry, &ident, &request, sudo_scan, None, stdout)? {
            Tried::Done => return Ok(0),
            Tried::Fresh(why) => route = Some(why),
        }
    }
    let retry_request = fresh_request.clone();
    let plan = match fresh_plan {
        Some(plan) => plan,
        None => plan_fresh(fresh_request)?,
    };
    if dry_run {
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
        if let Some(route) = &route {
            route.add_to(&mut doc, &mut lines);
        }
        emit(parsed, &doc, &lines, stdout)?;
        return Ok(0);
    }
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
    if let Some(route) = &route {
        route.add_to(&mut doc, &mut lines);
    }
    // `--abandon` only lets go of a run: it adds nothing to the repository.
    if report.record.state != "abandoned" {
        keep_from_git(registry.store(), &mut doc, &mut lines);
    }
    emit(parsed, &doc, &lines, stdout)?;
    Ok(0)
}

/// What [`try_recycle`] did.
enum Tried {
    /// Recycled (or previewed a recycle), and said so.
    Done,
    /// A fresh tree is to be made, for this route.
    Fresh(Route),
}

/// A recycle as `--recycle`, `--recycle-from` or the automatic route plans
/// it. Only the explicit flags refuse; the automatic route turns whatever
/// stops the recycle into a fresh tree and the reason.
fn try_recycle(
    parsed: &ParsedArgs,
    registry: &Registry,
    ident: &checkpoint_workspace::reclaim::StoreIdentity,
    request: &NewRequest,
    sudo_scan: bool,
    source: Option<create::NewPlan>,
    stdout: &mut impl Write,
) -> Result<Tried, CliError> {
    // The automatic route always comes with its source half planned;
    // `--recycle` and `--recycle-from` plan their own.
    let automatic = source.is_some();
    let asked = if automatic {
        Asked::Auto
    } else {
        Asked::Recycle
    };
    let dry_run = parsed.flag_bool("dry-run");
    let recycle_from = parsed.flag("recycle-from").map(str::to_string);
    let mut sudo_scan = sudo_scan;
    let mut build = None;
    if automatic {
        // Read only now that a released workspace is there.
        let seconds = recycle::cost::BuildSeconds::of_project(&request.project_root);
        if seconds.seconds == 0 {
            return Ok(Tried::Fresh(Route::fresh(
                format!(
                    "{} is 0, so ckpt does not recycle on its own (--recycle does)",
                    recycle::cost::BUILD_SECONDS_KEY
                ),
                true,
            )));
        }
        build = Some(seconds);
        sudo_scan = match crate::ws_sudo_scan::sudo_scan_requested(sudo_scan) {
            Ok(on) => on,
            Err(CliError::Checkpoint(err)) => {
                return Ok(Tried::Fresh(Route::fresh(
                    format!("no recycle was planned: {}", err.message),
                    true,
                )))
            }
            Err(err) => return Err(err),
        };
    }
    let choice = match &recycle_from {
        Some(from) => recycle::Choice::Named(from.clone()),
        None => recycle::Choice::Auto,
    };
    let recycle_request = recycle::RecycleRequest {
        new: request.clone(),
        choice,
        sudo_scan,
        automatic: build,
    };
    let planned = match source {
        Some(source) => recycle::plan_from(registry, recycle_request, source, dry_run),
        None if dry_run => recycle::preview(registry, recycle_request),
        None => recycle::plan(registry, recycle_request),
    };
    let planned = match planned {
        Ok(planned) => planned,
        Err(err) if automatic => {
            return Ok(Tried::Fresh(Route::fresh(
                format!(
                    "a recycle could not be planned: {} [{}]",
                    err.message, err.code
                ),
                true,
            )))
        }
        Err(err) => return Err(with_next(parsed, sudo_scan, err).into()),
    };
    match planned {
        recycle::Planned::Recycle(plan) => {
            let route = Route::recycled(&plan, asked, recycle_from.is_some());
            if dry_run {
                let mut doc = plan.to_json();
                let mut lines = recycle_plan_lines(&plan);
                route.add_to(&mut doc, &mut lines);
                emit(parsed, &doc, &lines, stdout)?;
                return Ok(Tried::Done);
            }
            let old = plan.old.workspace_id.clone();
            let run = beside_a_restore(registry, &plan.old.path, &old)
                .map_err(|error| recycle::Stopped {
                    error,
                    untouched: true,
                })
                .and_then(|_restore_hold| recycle::execute_or_stop(registry, ident, *plan));
            let report = match run {
                Ok(report) => report,
                // Stopped while nothing was changed or recorded (execute
                // says so, from what it held under its locks): a fresh tree.
                Err(stopped) if automatic && stopped.untouched => {
                    let fresh = route.stopped(&old, &stopped.error, |considered| {
                        next_steps(parsed, considered, sudo_scan, false)
                    });
                    return Ok(Tried::Fresh(fresh));
                }
                Err(stopped) => return Err(stopped.error.into()),
            };
            let mut doc = report.to_json();
            let mut lines = recycle_lines(registry.store(), &report);
            route.add_to(&mut doc, &mut lines);
            keep_from_git(registry.store(), &mut doc, &mut lines);
            emit(parsed, &doc, &lines, stdout)?;
            Ok(Tried::Done)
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
            Ok(Tried::Fresh(Route {
                considered,
                next,
                fallback: !automatic,
                ..Route::fresh(reason, automatic)
            }))
        }
    }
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

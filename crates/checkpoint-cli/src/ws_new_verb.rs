//! `ckpt ws new`: a new agent workspace (a linked git worktree, registered).
//!
//! ```text
//! ckpt ws new <name> [--rev <git-rev>] [--branch <new-branch> | --detach]
//!                    [--path <dir>] [--no-sync] [--threads <n>] [--dry-run]
//!                    [--store <dir>] [--json]
//! ckpt ws new <name> --continue | --abandon
//! ```
//!
//! Creates; never replaces. It deletes only what it made and nobody else
//! saw: the staging of a tree that was never placed, and its own marker in
//! a tree it lets go of (every other file of a placed tree is kept). No
//! `--yes`: nothing existing is at stake. Exit 0 done (for `--dry-run`: "this would go ahead"), 1 a refusal,
//! 2 usage. The protocol is in `checkpoint_workspace::create`; the `--json`
//! documents are `NewPlan::to_json` and `NewReport::to_json`.

use std::io::Write;
use std::path::PathBuf;

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_reconcile::Durability;
use checkpoint_workspace::create::{self, BranchChoice, Method, NewRequest, Resume};
use checkpoint_workspace::registry::Registry;

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store, CliError};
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
    if resume != Resume::No
        && (parsed.flag("rev").is_some()
            || parsed.flag("branch").is_some()
            || detach
            || parsed.flag("path").is_some())
    {
        return Err(usage(
            "--continue and --abandon take the interrupted run as it was recorded: no --rev, \
             --branch, --detach or --path",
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
    let project_root = opened
        .root
        .parent()
        .filter(|_| opened.root.file_name().and_then(|n| n.to_str()) == Some(".checkpoints"))
        .and_then(|p| std::fs::canonicalize(p).ok())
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
    let request = NewRequest {
        store: opened.root.clone(),
        project_root,
        project_id: opened.config.project_id().map(str::to_string),
        root_id: opened.config.root_id().map(str::to_string),
        name,
        rev: parsed.flag("rev").map(str::to_string),
        branch,
        path: parsed.flag("path").map(PathBuf::from),
        durability: if parsed.flag_bool("no-sync") {
            Durability::Recreatable
        } else {
            Durability::Durable
        },
        threads,
        resume,
    };
    let registry = Registry::open(&opened.root);
    let plan = create::plan(&registry, request)?;
    if parsed.flag_bool("dry-run") {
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
                Method::Git { reason } => format!("git worktree add, because {reason}"),
            },
        ));
        emit(parsed, &plan.to_json(), &lines, stdout)?;
        return Ok(0);
    }
    let report = create::execute(&registry, plan)?;
    let mut lines = Vec::new();
    if report.record.state == "abandoned" {
        lines.push(format!(
            "abandoned the unfinished `ws new {}`: nothing of it is left registered",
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
                    if report.synced {
                        ", synced"
                    } else if report.resumed {
                        ""
                    } else {
                        ", not synced (--no-sync)"
                    }
                ),
                Method::Git { reason } => {
                    format!("git worktree add (the slow path), because {reason}")
                }
            },
        ));
        let timing: Vec<String> = report
            .timings
            .iter()
            .map(|(k, v)| format!("{k} {v} ms"))
            .collect();
        lines.push(row("time", timing.join(", ")));
    }
    for note in &report.notes {
        lines.push(row("note", note.clone()));
    }
    emit(parsed, &report.to_json(), &lines, stdout)?;
    Ok(0)
}

fn row(label: &str, text: String) -> String {
    format!("  {label:<8} {text}")
}

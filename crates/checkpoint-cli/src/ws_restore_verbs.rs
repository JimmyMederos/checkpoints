//! `ckpt ws restore`: the way back from `ckpt ws reclaim` (park, unpark).
//!
//! ```text
//! ckpt ws restore <name|id|path> [--to <dir>] [--name <name>] [--files-only] [--dry-run | --yes]
//!                                [--store <dir>] [--json]
//! ckpt ws restore <name|id|path> --abandon
//! ```
//!
//! Consequence-first like every verb here that writes a tree: `--dry-run`
//! prints the plan and writes nothing; without `--yes` the plan is printed
//! and refused; `--yes` runs it. Exit 0 done (for `--dry-run`: "this would go
//! ahead"), 1 a refusal, 3 "cannot tell". The `--json` documents are
//! `checkpoint_workspace::restore::RestorePlan::to_json` and
//! `RestoreReport::to_json`. The protocol is in `checkpoint_workspace::restore`.

use std::io::Write;
use std::path::PathBuf;

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_workspace::reclaim::restore_command;
use checkpoint_workspace::registry::Registry;
use checkpoint_workspace::restore::{
    self, git::GitPlan, leftover_command, RestoreOptions, RestorePlan, RestoreReport, TargetState,
};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store, CliError};
use crate::ws_verbs::short;

fn usage(message: &str, got: String) -> CliError {
    refusal(
        "cli/usage",
        message,
        JsonObject::from([("got", JsonValue::from(got))]),
    )
    .into()
}

pub(crate) fn cmd_ws_restore(
    parsed: &ParsedArgs,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let selector = match parsed.positional.len() {
        2 => parsed.positional[1].as_str(),
        n if n < 2 => {
            return Err(usage(
                "ws restore takes the workspace to bring back: a name, an id or its old path",
                String::new(),
            ))
        }
        _ => {
            return Err(usage(
                "ws restore takes exactly one workspace",
                parsed.positional[2..].join(" "),
            ))
        }
    };
    let dry_run = parsed.flag_bool("dry-run");
    let yes = parsed.flag_bool("yes");
    let abandon = parsed.flag_bool("abandon");
    if abandon && (dry_run || parsed.flag("to").is_some() || parsed.flag("name").is_some()) {
        return Err(usage(
            "--abandon takes no other option: it lets go of an unfinished restore",
            String::new(),
        ));
    }
    let options = RestoreOptions {
        to: parsed.flag("to").map(PathBuf::from),
        name: parsed.flag("name").map(str::to_string),
        files_only: parsed.flag_bool("files-only"),
    };
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    let record = registry.resolve(selector)?;
    // One restore of a workspace at a time, held from before the plan is made
    // until the record is ready. A look only asks whether one is running.
    let _lock = if yes || abandon {
        Some(registry.restore_lock(&record.workspace_id)?)
    } else {
        registry.restore_running(&record.workspace_id)?;
        None
    };
    // The record as it is now that no other restore can be changing it.
    let record = registry.resolve(&record.workspace_id)?;
    if abandon {
        let record = restore::abandon(&registry, &record)?;
        let mut doc = JsonObject::new();
        doc.set("schema", JsonValue::Int(restore::RESTORE_SCHEMA));
        doc.set("action", JsonValue::from("abandoned"));
        doc.set(
            "workspace",
            JsonValue::Object(checkpoint_workspace::reclaim::public_record(&record)),
        );
        let left: Vec<String> = record
            .restore
            .iter()
            .flat_map(|op| op.staging.iter())
            .cloned()
            .collect();
        // One that can hold the owner's files is told, with no command that
        // removes it.
        #[cfg(windows)]
        let (kept, left): (Vec<String>, Vec<String>) =
            left.into_iter().partition(|p| restore::may_hold_yours(p));
        #[cfg(windows)]
        doc.set(
            "kept",
            JsonValue::Array(kept.iter().map(|p| JsonValue::from(p.as_str())).collect()),
        );
        doc.set(
            "leftovers",
            JsonValue::Array(left.iter().map(|p| JsonValue::from(p.as_str())).collect()),
        );
        let mut lines = vec![format!(
            "let go of the restore of {}: it is reclaimed again and its rescue is a rescue \
             again ({} shows how it comes back)",
            record.name,
            restore_command(registry.store(), &record, &["--dry-run"])
        )];
        for path in &left {
            lines.push(row(
                "leftover",
                format!("{path} (`{}`)", leftover_command(path)),
            ));
        }
        #[cfg(windows)]
        for path in &kept {
            lines.push(row(
                "kept",
                format!(
                    "{path} (its folder `tree` can hold files of yours: look, and move what you \
                     need out of it)"
                ),
            ));
        }
        emit(parsed, &JsonValue::Object(doc), &lines, stdout)?;
        return Ok(0);
    }
    #[cfg(not(windows))]
    let name = record.name.clone();
    #[cfg(windows)]
    let _progress = (!parsed.flag_bool("json")).then(crate::ws_reclaim_verbs::show_progress);
    let plan = restore::plan(&registry, record, &options)?;
    #[cfg(windows)]
    let lines = plan_lines(&plan, &the_same_with_yes(registry.store(), &plan, &options));
    #[cfg(not(windows))]
    let lines = plan_lines(
        &plan,
        &format!("`ckpt ws restore {} --yes`", plan.record.name),
    );
    let verdict_code = match plan.verdict() {
        "cannot_tell" => 3,
        "refused" => 1,
        _ => 0,
    };
    if dry_run || !yes || verdict_code != 0 {
        emit(parsed, &plan.to_json(dry_run), &lines, stdout)?;
        if dry_run {
            return Ok(verdict_code);
        }
        if let Some(blocker) = plan.blockers.first() {
            if verdict_code == 3 {
                return Ok(3);
            }
            return Err(refusal(blocker.code, blocker.message.clone(), JsonObject::new()).into());
        }
        // As it can be pasted: in any folder, with every option it had.
        #[cfg(windows)]
        let again = the_same_with_yes(registry.store(), &plan, &options);
        #[cfg(not(windows))]
        let again = format!(
            "ckpt ws restore {name} --yes{}",
            options
                .to
                .as_ref()
                .map(|to| format!(" --to {}", to.display()))
                .unwrap_or_default()
        );
        return Err(refusal(
            "ws/restore-needs-yes",
            format!(
                "restore writes a whole tree at {}; read the plan above, then re-run with \
                 --yes: {again}",
                plan.target.display(),
            ),
            JsonObject::new(),
        )
        .into());
    }
    if !parsed.flag_bool("json") {
        for line in &lines {
            writeln!(stdout, "{line}").map_err(CliError::from)?;
        }
    }
    let report = restore::execute(&registry, plan)?;
    emit(parsed, &report.to_json(), &report_lines(&report), stdout)?;
    Ok(0)
}

/// The command that was given, with `--yes`, as a command between backticks.
#[cfg(windows)]
fn the_same_with_yes(
    store: &std::path::Path,
    plan: &RestorePlan,
    options: &RestoreOptions,
) -> String {
    let quote = checkpoint_format::shell_quote;
    let mut flags = Vec::new();
    if options.to.is_some() {
        flags.push(format!("--to={}", quote(&plan.target.to_string_lossy())));
    }
    if let Some(name) = &options.name {
        flags.push(format!("--name={}", quote(name)));
    }
    if options.files_only {
        flags.push("--files-only".to_string());
    }
    flags.push("--yes".to_string());
    let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
    restore_command(store, &plan.record, &flags)
}

fn row(label: &str, text: String) -> String {
    format!("  {label:<14}{text}")
}

fn git_lines(git: &GitPlan) -> Vec<String> {
    match git {
        GitPlan::NotGit => vec![row(
            "git",
            "none (the tree was not a repository)".to_string(),
        )],
        GitPlan::Attach(attach) => vec![row(
            "git",
            format!(
                "registered again with {} {} (no file is checked out; the index is filled \
                 from HEAD)",
                attach.common_dir.display(),
                match &attach.branch {
                    Some(branch) => format!("on {branch} at {}", short(&attach.head)),
                    None => format!("detached at {}", short(&attach.head)),
                }
            ),
        )],
        GitPlan::FilesOnly {
            reason, commands, ..
        } => {
            let mut out = vec![row("git", format!("FILES ONLY: {reason}"))];
            if !commands.is_empty() {
                out.push(row("", "afterwards, by hand:".to_string()));
                out.extend(commands.iter().map(|c| format!("      {c}")));
            }
            out
        }
    }
}

fn plan_lines(plan: &RestorePlan, go_ahead: &str) -> Vec<String> {
    let record = &plan.record;
    let mut lines = vec![format!(
        "ws restore plan for {} ({})",
        record.name, record.workspace_id
    )];
    if plan.resume.is_some() {
        lines.push(row(
            "resuming",
            format!(
                "an earlier restore (operation {}) stopped part way",
                plan.op
            ),
        ));
    }
    lines.push(row(
        "from",
        format!(
            "checkpoint{} {} on head {} ({} files, {}; every object read back and verified: {})",
            if plan.checkpoints.len() > 1 { "s" } else { "" },
            plan.checkpoints
                .iter()
                .map(|c| short(c))
                .collect::<Vec<_>>()
                .join(" + "),
            plan.head,
            plan.files,
            bytes(plan.bytes as f64),
            if plan.target_state == TargetState::Placed {
                "already placed".to_string()
            } else {
                format!("{} objects", plan.objects_verified)
            }
        ),
    ));
    lines.push(row(
        "to",
        format!(
            "{} ({})",
            plan.target.display(),
            match plan.target_state {
                TargetState::Absent => "does not exist: it will be created",
                TargetState::EmptyDir => "an empty directory: it will be replaced",
                TargetState::Placed => "already holds the tree an earlier run placed",
            }
        ),
    ));
    if plan.name != record.name {
        lines.push(row("name", plan.name.clone()));
    }
    lines.push(row(
        "staging",
        format!(
            "built in {}, checked against the checkpoint, then renamed into place (nothing is \
             ever replaced)",
            plan.staging_parent()
                .join(format!(".ckpt-restore-{}-*", record.workspace_id))
                .display()
        ),
    ));
    lines.extend(git_lines(&plan.git));
    lines.push(row("not restored", plan.not_restored()));
    for path in &plan.leftovers {
        lines.push(row(
            "leftover",
            format!("{path} (`{}`)", leftover_command(path)),
        ));
    }
    for note in &plan.notes {
        lines.push(row("note", note.clone()));
    }
    for blocker in &plan.blockers {
        lines.push(row(
            if blocker.cannot_tell {
                "CANNOT TELL"
            } else {
                "REFUSED"
            },
            format!("{}: {}", blocker.code, blocker.message),
        ));
    }
    lines.push(match plan.verdict() {
        "ok" => format!("this restore would go ahead; run {go_ahead}"),
        "cannot_tell" => "this restore cannot be shown safe to run (exit 3)".to_string(),
        _ => "this restore would be refused".to_string(),
    });
    lines
}

fn report_lines(report: &RestoreReport) -> Vec<String> {
    let mut lines = vec![format!(
        "restored {} ({}) to {}: {} files, {} from checkpoint {}{}",
        report.record.name,
        report.record.workspace_id,
        report.target.display(),
        report.files,
        bytes(report.bytes as f64),
        short(&report.checkpoint),
        if report.resumed {
            " (finishing an earlier run)"
        } else {
            ""
        }
    )];
    lines.push(row(
        "git",
        format!("{}: {}", report.git.kind, report.git.detail),
    ));
    if !report.git.commands.is_empty() {
        lines.push(row("", "to finish by hand:".to_string()));
        lines.extend(report.git.commands.iter().map(|c| format!("      {c}")));
    }
    for note in &report.notes {
        lines.push(row("note", note.clone()));
    }
    lines.push("it is a ready workspace again (`ckpt ws list`)".to_string());
    lines
}

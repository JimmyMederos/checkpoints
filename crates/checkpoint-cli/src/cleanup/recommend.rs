//! A single review for the two recoverable actions. Never include an
//! unarchived trim, purge, or a quarantine that would remove exclusions.
mod impact;
use super::*;
use crate::emit::bytes;
use checkpoint_format::{hash_canonical, ContentHash};
use impact::{Action, Scope};
use std::io::BufRead;

struct Proposal {
    ids: Vec<String>,
    rows: Vec<Value>,
    lines: Vec<String>,
    handoffs: usize,
    token: String,
    filesystems: Value,
    scope: Value,
    exclusions: Vec<Value>,
}

fn propose(plan: &Plan, p: &ParsedArgs, scope: Scope<'_>) -> Result<Proposal, CliError> {
    let impact::Selection {
        candidates,
        filesystems,
        mut overview,
        exclusions,
    } = impact::select(plan, &scope)?;
    let mut lines = Vec::new();
    let mut rows = Vec::new();
    let mut ids = Vec::new();
    let mut handoffs = 0;
    let mut archives = 0;
    let mut input = 0u64;
    let mut rescue = 0u64;
    for candidate in candidates {
        let (row, f, id) = (candidate.row, candidate.facts, candidate.id);
        let project = &plan.projects[row.project];
        let archive = matches!(candidate.action, Action::Archive { .. });
        let kind = if archive {
            "archive_output"
        } else {
            "quarantine"
        };
        let label = if archive {
            "Archive listed artifacts, keep checkout"
        } else {
            "Quarantine"
        };
        let owner = if row.handoff() {
            handoffs += 1;
            "  ·  owner handoff"
        } else {
            ""
        };
        lines.push(format!("{id}  ·  {label}  ·  {:?}{owner}", row.path));
        lines.push(format!(
            "  Source device {}  ·  Destination device {}",
            f.device, candidate.destination
        ));
        let mut entry = JsonObject::from([
            ("action", kind.into()),
            (
                "project",
                project.project.dir.to_string_lossy().as_ref().into(),
            ),
            ("selection", id.into()),
            ("source_device", view::number(f.device)),
            ("destination_device", view::number(candidate.destination)),
            ("path", row.path.as_str().into()),
            ("branch", view::text(&row.branch)),
            ("head", view::text(&row.head)),
            ("handoff_required", row.handoff().into()),
        ]);
        if let Action::Archive { gzip } = candidate.action {
            entry.set(
                "estimated_archive_bytes",
                gzip.map_or(Value::Null, view::number),
            );
            if scope.estimate && gzip.is_none() {
                entry.set("estimate_issue", "compression_budget".into());
            }
            if let Some(cost) = gzip {
                lines.push(format!("  Estimated archive {}", bytes(cost as f64)));
            }
            archives += 1;
            let Some(directory) = archive::directory(&project.project) else {
                return Err(error("cleanup/archive", "no archive directory"));
            };
            lines.push(format!("  Save under {directory:?}"));
            entry.set(
                "archive_directory",
                directory.to_string_lossy().as_ref().into(),
            );
            input = input.saturating_add(row.archive_bytes());
            entry.set("unpushed", f.unpushed.map_or(Value::Null, view::number));
            if f.unpushed != Some(0) {
                lines.push("  Local commits stay in place.".into());
            }
            let mut files = Vec::new();
            for file in &f.binaries {
                lines.push(format!(
                    "  {:?}  ·  {}",
                    file.path,
                    bytes(file.allocated as f64)
                ));
                files.push(
                    JsonObject::from([
                        ("path", file.path.as_str().into()),
                        ("allocated_bytes", view::number(file.allocated)),
                        ("original_bytes", view::number(file.size)),
                        ("mode", format!("{:04o}", file.mode).into()),
                    ])
                    .into(),
                );
            }
            entry.set("files", Value::Array(files));
        } else {
            rescue = rescue.saturating_add(f.rescue_bytes);
            entry.set("store_exists", project.store_exists.into());
            if !project.store_exists {
                lines.push(format!(
                    "  First use may also save the primary checkout {:?}",
                    project.project.dir
                ));
            }
            lines.push(format!(
                "  Branch {:?}  ·  {} allocated  ·  {} to save before sharing",
                row.branch,
                bytes(f.allocated_bytes as f64),
                bytes(f.rescue_bytes as f64)
            ));
            entry.set("allocated_bytes", view::number(f.allocated_bytes));
            entry.set("rescue_logical_bytes", view::number(f.rescue_bytes));
        }
        rows.push(entry.into());
        ids.push(id.to_owned());
    }
    if scope.drive.is_some() || p.flag("only").is_some() {
        overview.insert(0, "Inspection totals cover all queried projects. Device estimates cover the selected actions only.".into());
    }
    if !rows.is_empty() {
        overview.push("Estimates exclude filesystem and receipt overhead. Review fewer trees with --only tree-ID,tree-ID.".into());
    }
    lines.splice(0..0, overview);
    lines.insert(0, format!(
        "{} quarantines  ·  {} archives  ·  {handoffs} owner handoffs  ·  {} other worktrees left alone",
        ids.len() - archives, archives, plan.rows.len() - ids.len()
    ));
    if !rows.is_empty() {
        lines.push(format!(
            "Rescue input {} before sharing. Quarantine keeps originals until a separate purge.",
            bytes(rescue as f64)
        ));
        if input > 0 {
            lines.push(format!("Archive input {} before compression. Originals leave the build only after smaller private copies verify. Rebuilding may be required.",bytes(input as f64)));
        }
        lines.push("Stop writers first. Approve only workspaces you control. A later refusal leaves earlier actions in place.".into());
    }
    // The diagnostic totals describe everything inspected. The approval and
    // per-device estimates describe only this scope, even on an empty preview.
    let scope = Value::from(JsonObject::from([
        (
            "source_device",
            scope.drive.map_or(Value::Null, view::number),
        ),
        ("only", p.flag("only").map_or(Value::Null, Value::from)),
        ("estimate", scope.estimate.into()),
    ]));
    let token = hash_canonical(&Value::Array(vec![
        "cleanup/recommend-v2".into(),
        scope.clone(),
        filesystems.clone(),
        Value::Array(rows.clone()),
    ]))?;
    Ok(Proposal {
        ids,
        rows,
        lines,
        handoffs,
        token,
        filesystems,
        exclusions,
        scope,
    })
}

fn usage() -> CliError {
    error("cli/usage","use cleanup recommend [projects...] to review, then repeat with --pick ID --yes, or use -i for a terminal review")
}

pub(super) fn run(p: &ParsedArgs, out: &mut impl Write, paths: &[String]) -> Result<i32, CliError> {
    let interactive = p.flag_bool("interactive");
    let pick = p.flag("pick");
    let handoff = p.flag_bool("handoff");
    if p.flag_bool("yes") != pick.is_some()
        || handoff && pick.is_none()
        || interactive && (pick.is_some() || p.flag_bool("json"))
    {
        return Err(usage());
    }
    if pick.is_some_and(|id| ContentHash::new(id).is_err()) {
        return Err(error(
            "cli/usage",
            "--pick needs the full ID from cleanup recommend",
        ));
    }
    let mut opts = Options {
        idle: stale::parse_age(p.flag("idle").unwrap_or("24h")).ok_or_else(usage)?,
        sudo_scan: crate::ws_sudo_scan::sudo_scan_requested(p.flag_bool("sudo-scan"))?,
        handoff,
        output_only: false,
        archive_output: false,
        recommend: true,
    };
    let scan = |options| Plan::preview(p, paths, options, false)?.with_context(p);
    let scope = Scope::parse(p)?;
    let mut plan = scan(opts)?;
    let mut preview = propose(&plan, p, scope)?;
    let observed = if interactive {
        let mut advice = JsonObject::from([("actions", Value::Array(preview.rows))]);
        diagnostics::append(&plan, opts.sudo_scan, &mut advice, &mut preview.lines);
        for line in &preview.lines {
            writeln!(out, "{line}")?;
        }
        if preview.ids.is_empty() {
            return Ok(if plan.incomplete() { 3 } else { 0 });
        }
        let expected = if preview.handoffs == 0 {
            "yes"
        } else {
            "handoff yes"
        };
        write!(
            out,
            "Type {expected:?} to approve this exact list, anything else to cancel: "
        )?;
        out.flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if !answer.ends_with('\n') || answer.trim() != expected {
            writeln!(out, "Cancelled.")?;
            return Ok(0);
        }
        opts.handoff = preview.handoffs != 0;
        let confirmed = preview.token;
        drop(plan);
        plan = scan(opts)?;
        preview = propose(&plan, p, Scope::parse(p)?)?;
        confirmed
    } else if let Some(pick) = pick {
        pick.to_owned()
    } else {
        let mut doc = JsonObject::from([
            ("schema", 1.into()),
            ("action", "recommend".into()),
            ("incomplete", plan.incomplete().into()),
            ("handoffs", view::number(preview.handoffs as u64)),
            ("actions", Value::Array(preview.rows)),
            ("filesystems", preview.filesystems),
            ("scope", preview.scope),
            ("estimate_exclusions", Value::Array(preview.exclusions)),
        ]);
        diagnostics::append(&plan, opts.sudo_scan, &mut doc, &mut preview.lines);
        if !preview.ids.is_empty() {
            let mut argv = vec!["ckpt", "cleanup", "recommend"];
            argv.extend(paths.iter().map(String::as_str));
            let options = [
                ("idle", "--idle"),
                ("context", "--context"),
                ("drive", "--drive"),
                ("only", "--only"),
            ];
            // A path beginning with -- needs the inline spelling on replay.
            let mut replay = Vec::new();
            for (key, flag) in options {
                if let Some(value) = p.flag(key) {
                    if value.starts_with("--") {
                        replay.push(format!("{flag}={value}"));
                    } else {
                        argv.extend([flag, value]);
                    }
                }
            }
            argv.extend(replay.iter().map(String::as_str));
            if p.flag_bool("estimate") {
                argv.push("--estimate");
            }
            if opts.sudo_scan {
                argv.push("--sudo-scan");
            }
            argv.extend(["--pick", &preview.token, "--yes"]);
            if preview.handoffs != 0 {
                argv.push("--handoff");
            }
            doc.set("pick", preview.token.as_str().into());
            view::command(&mut doc, &mut preview.lines, "apply_argv", &argv);
        }
        emit(p, &doc.into(), &preview.lines, out)?;
        return Ok(if plan.incomplete() { 3 } else { 0 });
    };
    if preview.ids.is_empty() || observed != preview.token {
        return Err(error(
            "cleanup/changed",
            "the proposed actions changed. Review again",
        ));
    }
    execute(p, out, &plan, &preview.ids, opts, Approval::Selection)
}

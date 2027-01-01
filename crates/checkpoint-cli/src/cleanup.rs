//! On-demand inventory of linked worktrees, including ones ckpt has never
//! seen. A plan is disposable. Confirmation always observes the trees again.
mod accounting;
pub(crate) mod agent;
mod apply;
mod batch;
mod recommend;
pub(crate) use apply::lock_tree;
mod archive;
pub(crate) mod builds;
mod context;
mod diagnostics;
pub(crate) mod find;
mod interactive;
mod plan;
mod policy;
mod recover;
mod report;
mod review;
mod space;
mod timer;
mod view;

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue as Value};
use checkpoint_workspace::inventory;
use checkpoint_workspace::protect::{self, Project};
use checkpoint_workspace::registry::{self, Record, Registry};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::store::{CliError, DEFAULT_STORE_DIR};
use crate::ws_stale_verbs as stale;

use plan::{Plan, Row};

fn error(code: &'static str, message: impl Into<String>) -> CliError {
    refusal(code, message.into(), JsonObject::new()).into()
}

fn stamp(at: SystemTime) -> String {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    checkpoint_store::iso_ms_utc(since.as_millis() as i64)
}

#[derive(Clone, Copy)]
struct Options {
    idle: Duration,
    sudo_scan: bool,
    handoff: bool,
    output_only: bool,
    archive_output: bool,
    recommend: bool,
}

pub(crate) fn cmd_cleanup(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let mut paths = parsed.positional.as_slice();
    let allowed = |flags: &[&str]| {
        if !parsed.rest.is_empty()
            || parsed
                .flags
                .iter()
                .any(|(key, _)| key != "json" && !flags.contains(&key.as_str()))
        {
            return Err(error(
                "cli/usage",
                "unexpected options for this cleanup command. See ckpt cleanup --help",
            ));
        }
        Ok(())
    };
    if parsed.flag_bool("fresh") && !paths.first().is_some_and(|command| command == "scan") {
        return Err(error(
            "cli/usage",
            "use --fresh only with ckpt cleanup scan",
        ));
    }
    if parsed.flag_bool("auto") {
        allowed(&["auto", "sudo-scan"])?;
        if !paths.is_empty() {
            return Err(error(
                "cli/usage",
                "use ckpt cleanup --auto for registered projects",
            ));
        }
        if crate::projects::registered_roots()?.is_empty() {
            return Err(error(
                "cleanup/no-projects",
                "first register a project with ckpt projects add <path>",
            ));
        }
        return timer::configure(parsed, stdout, true);
    }
    if let Some((cmd, args)) = paths.split_first() {
        match cmd.as_str() {
            "recommend" => {
                allowed(&[
                    "drive",
                    "only",
                    "estimate",
                    "idle",
                    "sudo-scan",
                    "context",
                    "pick",
                    "yes",
                    "handoff",
                    "interactive",
                ])?;
                return recommend::run(parsed, stdout, args);
            }
            "space" => {
                allowed(&["idle", "sudo-scan", "budget"])?;
                if !args.is_empty() {
                    return Err(error(
                        "cli/usage",
                        "cleanup space uses registered projects only",
                    ));
                }
                return accounting::run(parsed, stdout);
            }
            "review" => {
                allowed(&["idle", "sudo-scan", "context"])?;
                let idle = stale::parse_age(parsed.flag("idle").unwrap_or("24h"))
                    .ok_or_else(|| error("cli/usage", "invalid --idle age"))?;
                let opts = Options {
                    idle,
                    sudo_scan: crate::ws_sudo_scan::sudo_scan_requested(
                        parsed.flag_bool("sudo-scan"),
                    )?,
                    handoff: false,
                    output_only: false,
                    archive_output: false,
                    recommend: false,
                };
                return batch::review(parsed, stdout, args, opts);
            }
            "scan" | "status" => {
                let scan = cmd == "scan";
                allowed(if scan {
                    &["fresh", "idle", "sudo-scan"]
                } else {
                    &[]
                })?;
                if !args.is_empty() {
                    return Err(error(
                        "cli/usage",
                        "scan and status use registered projects only",
                    ));
                }
                return report::run(parsed, stdout, scan);
            }
            "off" => {
                allowed(&[])?;
                if !args.is_empty() {
                    return Err(error("cli/usage", "use ckpt cleanup off"));
                }
                return timer::configure(parsed, stdout, false);
            }
            "policy" => {
                allowed(&["yes", "idle", "sudo-scan"])?;
                return policy::run(parsed, stdout, args);
            }
            "recover" => {
                allowed(&[])?;
                return recover::run(parsed, stdout, args);
            }
            _ => {}
        }
    }
    if parsed.flag("drive").is_some()
        || parsed.flag("only").is_some()
        || parsed.flag_bool("estimate")
    {
        return Err(error(
            "cli/usage",
            "use --drive, --only and --estimate with cleanup recommend",
        ));
    }
    if parsed.flag("budget").is_some() {
        return Err(error("cli/usage", "use --budget with cleanup space"));
    }
    let interactive = parsed.flag_bool("interactive");
    if let Some(picks) = parsed.flag("pick") {
        if !interactive || !picks.split(',').all(valid_selection) {
            return Err(error("cli/usage", "use cleanup -i --pick <id>[,<id>...]"));
        }
    }
    let action = match paths.split_first() {
        Some((cmd, rest)) if matches!(cmd.as_str(), "plan" | "history" | "apply") => {
            if interactive {
                return Err(error(
                    "cli/usage",
                    "use ckpt cleanup -i without a subcommand",
                ));
            }
            paths = rest;
            cmd.as_str()
        }
        _ => "plan",
    };
    if action == "history" && parsed.flag("context").is_some() {
        return Err(error("cli/usage", "history does not accept --context"));
    }
    let find = parsed.flag("find");
    if find.is_some_and(|query| action != "history" || query.trim().is_empty()) {
        return Err(error("cli/usage", "use cleanup history --find <text>"));
    }
    let output_only = parsed.flag_bool("output-only");
    let archive_output = parsed.flag_bool("archive-output");
    if output_only && archive_output {
        return Err(error(
            "cli/usage",
            "choose either --output-only or --archive-output",
        ));
    }
    let yes = parsed.flag_bool("yes");
    let handoff = parsed.flag_bool("handoff");
    let root = parsed.flag("root");
    let sudo_scan = parsed.flag_bool("sudo-scan");
    let idle = parsed.flag("idle");
    if !parsed.rest.is_empty()
        || (action != "apply" && (yes || handoff || root.is_some()))
        || (action == "history" && (sudo_scan || idle.is_some() || output_only || archive_output))
    {
        return Err(error("cli/usage", "use cleanup [plan] [projects...], cleanup history [projects...] or cleanup apply <id>... --yes"));
    }
    let idle = stale::parse_age(idle.unwrap_or("24h")).ok_or_else(|| {
        error(
            "cli/usage",
            "--idle needs a whole number followed by s, m, h or d",
        )
    })?;
    let opts = Options {
        idle,
        sudo_scan: action != "history" && crate::ws_sudo_scan::sudo_scan_requested(sudo_scan)?,
        handoff,
        output_only,
        archive_output,
        recommend: false,
    };
    if interactive {
        return interactive::run(parsed, paths, opts, &mut std::io::stdin().lock(), stdout);
    }
    if action == "apply" {
        if !yes
            || paths.is_empty()
            || paths.iter().any(|id| !valid_selection(id))
            || paths.iter().collect::<BTreeSet<_>>().len() != paths.len()
        {
            return Err(error(
                "cli/usage",
                "cleanup apply requires distinct IDs from a preview and --yes",
            ));
        }
        let roots = root.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let plan = Plan::scan(&roots, opts, false)?.with_context(parsed)?;
        return execute(parsed, stdout, &plan, paths, opts, Approval::Selection);
    }
    let history = action == "history";
    let mut plan = Plan::preview(parsed, paths, opts, history)?.with_context(parsed)?;
    if let Some(query) = find {
        plan.filter_history(query);
    }
    let (mut doc, mut lines, mut incomplete) = view::report(&plan, opts, history);
    if !history && !output_only && !archive_output {
        if let Value::Object(report) = &mut doc {
            // Only the unscoped preview covers all account registrations.
            if paths.is_empty() {
                builds::snapshot(report, opts)?;
                report.set("ownership_key", plan.ownership_key.as_str().into());
            }
            review::enrich(report, &plan);
            if paths.is_empty() {
                builds::validate_snapshot(report)?;
                plan.check_ownership_key()?;
            }
            let summary = review::summarize(report);
            report.set("batch", batch::proposal(&plan));
            if let Some(section) = report.get("builds").and_then(Value::as_object) {
                let mut top = Vec::new();
                builds::dashboard(section, &mut top, false);
                lines.splice(0..0, top);
                incomplete |= section.get("incomplete") == Some(&Value::Bool(true));
            }
            if parsed.positional.is_empty() {
                lines = review::screen(report, summary);
            } else {
                lines.extend(summary);
            }
        }
    }
    emit(parsed, &doc, &lines, stdout)?;
    Ok(if incomplete { 3 } else { 0 })
}

fn valid_selection(id: &str) -> bool {
    id.strip_prefix("tree-")
        .is_some_and(|hash| hash.len() == 24 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn selection_index(plan: &Plan, id: &str) -> Result<usize, CliError> {
    let mut matching = plan
        .rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.selection.as_deref() == Some(id));
    matching.next().filter(|_| matching.next().is_none()).map(|(i,_)| i).ok_or_else(|| {
        error("cleanup/changed", format!("{id} no longer matches exactly one eligible worktree. Preview again with the same projects and options"))
    })
}

enum Outcome {
    Trim(checkpoint_workspace::reclaim::delete::Removed),
    Archive(archive::Receipt),
    Quarantine(Box<checkpoint_workspace::reclaim::ReclaimReport>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Approval {
    Selection,
    Policy,
}

fn execute(
    parsed: &ParsedArgs,
    stdout: &mut impl Write,
    plan: &Plan,
    ids: &[String],
    opts: Options,
    approval: Approval,
) -> Result<i32, CliError> {
    // Validate the whole selection before the first write, including handoff
    // permission. Each tree is still checked again when its turn comes.
    let by_policy = approval == Approval::Policy;
    let mut selected = Vec::new();
    for id in ids {
        let row = &plan.rows[selection_index(plan, id)?];
        if row.handoff() && !opts.handoff {
            return Err(error(
                "cleanup/handoff-required",
                format!(
                    "{id} needs an explicit --handoff from its owner after stopping all writers"
                ),
            ));
        }
        selected.push(row);
    }
    // Only the combined reviewer can mix these actions. No unarchived
    // trim is ever a recommended action.
    let mode = |r: &Row| Options {
        archive_output: opts.archive_output || (opts.recommend && r.archive_bytes() != 0),
        ..opts
    };
    let growth = space::Stores::observe(
        selected
            .iter()
            .filter(|r| {
                let mode = mode(r);
                !mode.output_only && !mode.archive_output
            })
            .map(|r| plan.projects[r.project].project.dir.as_path()),
    );
    let mut volumes = space::Volumes::default();
    for row in &selected {
        let opts = mode(row);
        if let Some(parent) = Path::new(&row.path).parent() {
            volumes.observe(parent);
        }
        if opts.archive_output {
            if let Some(dir) = crate::projects::state_dir() {
                if let Some(ancestor) = dir.ancestors().find(|p| p.is_dir()) {
                    volumes.observe(ancestor);
                }
            }
        } else if !opts.output_only {
            let root = &plan.projects[row.project].project.dir;
            volumes.observe(root);
            volumes.observe(&root.join(DEFAULT_STORE_DIR));
        }
    }
    let mut failed = false;
    let mut lines = Vec::new();
    let mut actions = Vec::new();
    for row in selected {
        let opts = mode(row);
        let project = &plan.projects[row.project].project;
        let tree = Path::new(&row.path);
        let recheck = || {
            plan.recheck_ownership(tree)?;
            if by_policy {
                crate::projects::registered_project(&project.dir)?;
            }
            let facts =
                inventory::inspect(project, tree).map_err(|why| error("cleanup/changed", why))?;
            if !facts.unknown.is_empty()
                || facts.staged
                || facts.in_progress.is_some()
                || facts.nested
                || facts.untracked_excluded > 0
                || facts.unpushed != Some(0)
                || (by_policy && !policy::clean(&facts))
                || (opts.recommend
                    && (facts.merged != Some(true)
                        || !facts.excluded.is_empty()
                        || !facts.has_remote_refs
                        || facts.changes.partial
                        || !facts.changes.paths.is_empty()))
                || row
                    .facts
                    .as_ref()
                    .is_none_or(|old| old.fingerprint != facts.fingerprint)
            {
                return Err(error(
                    "cleanup/changed",
                    "worktree, Git state or exclusions changed after inspection",
                ));
            }
            Ok(facts.policy_hash)
        };
        let result = if let Some(Err(err)) = plan.context.as_ref().map(context::Source::unchanged) {
            Err(err)
        } else if opts.output_only || opts.archive_output {
            apply::in_place(project, tree, row, opts, plan)
        } else {
            apply::quarantine(
                project,
                tree,
                row.record.as_ref(),
                opts,
                opts.handoff && row.handoff(),
                by_policy,
                recheck,
            )
            .map(Box::new)
            .map(Outcome::Quarantine)
        };
        let mut entry = JsonObject::from([
            ("path", Value::from(row.path.as_str())),
            ("selection", view::text(&row.selection)),
            (
                "project",
                Value::from(project.dir.to_string_lossy().as_ref()),
            ),
        ]);
        match result {
            Ok(Outcome::Archive(receipt)) => {
                lines.push(format!(
                    "Archived {} artifacts from {:?} in {:?}. Worktree kept.",
                    receipt.files, row.path, receipt.path
                ));
                recover::recovery_command(&mut entry, &mut lines, &receipt.path);
                entry.set("result", "output_archived".into());
                entry.set("archive", receipt.doc);
            }
            Ok(Outcome::Trim(removed)) => {
                entry.set("result", "output_removed".into());
                entry.set("removed_files", view::number(removed.files));
                entry.set("removed_logical_bytes", view::number(removed.bytes));
                lines.push(format!(
                    "Removed {} output files from {:?}. Worktree kept.",
                    removed.files, row.path
                ));
            }
            Ok(Outcome::Quarantine(done)) if done.record.state == registry::STATE_QUARANTINED => {
                entry.set("result", "quarantined".into());
                entry.set("receipt", done.to_json());
                lines.push(format!(
                    "Quarantined {:?}  ·  {} objects verified  ·  {} of excluded files removed",
                    row.path,
                    done.objects_verified,
                    crate::emit::bytes(done.bytes_freed as f64)
                ));
                view::recovery(
                    &mut entry,
                    &mut lines,
                    project,
                    &done.record,
                    done.rescue_checkpoint.as_deref(),
                );
            }
            Ok(Outcome::Quarantine(done)) => {
                failed = true;
                entry.set("result", "unexpected".into());
                entry.set("state", done.record.state.as_str().into());
                lines.push(format!(
                    "Unexpected state {:?} for {:?}. Check cleanup history.",
                    done.record.state, row.path
                ));
            }
            Err(e) => {
                failed = true;
                let (code, why) = match e.checkpoint() {
                    Some(err) => (err.code, err.message.clone()),
                    None => ("cleanup/failed", format!("{e:?}")),
                };
                entry.set("result", "stopped".into());
                entry.set("code", code.into());
                entry.set("message", Value::from(why.as_str()));
                lines.push(format!("Stopped {:?} [{code}] {why:?}", row.path));
            }
        }
        actions.push(Value::Object(entry));
    }
    if failed && (opts.archive_output || opts.recommend) {
        lines.push(
            "Some files may already be archived. Check cleanup history and the original paths."
                .into(),
        );
    } else if failed && opts.output_only {
        lines
            .push("Some output may already be removed. Inspect the tree and preview again.".into());
    } else if failed {
        lines.push(
            "Check ckpt cleanup history for any interrupted work before trying again.".into(),
        );
    }
    let doc = JsonObject::from([
        ("schema", Value::Int(1)),
        ("action", "apply".into()),
        ("policy", by_policy.into()),
        ("combined", opts.recommend.into()),
        ("output_only", opts.output_only.into()),
        ("archive_output", opts.archive_output.into()),
        ("filesystems", volumes.finish(&mut lines)),
        ("stores", growth.finish(&mut lines)),
        ("actions", Value::Array(actions)),
    ]);
    emit(parsed, &Value::Object(doc), &lines, stdout)?;
    Ok(i32::from(failed))
}

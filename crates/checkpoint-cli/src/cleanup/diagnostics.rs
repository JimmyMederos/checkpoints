//! Explain a live recommendation from the same observations used to make it.
//! These summaries are outside the approved action list and its digest.
use super::*;
use crate::emit::bytes;
use checkpoint_workspace::activity;
use view::number;

fn worktrees(n: usize) -> String {
    format!("{n} worktree{}", if n == 1 { "" } else { "s" })
}

#[derive(Default)]
struct Visibility {
    affected: usize,
    unavailable: usize,
    max_unreadable: Option<usize>,
}

impl Visibility {
    fn observe(&mut self, row: &Row) {
        // A shared scan may leave a count on an already blocked tree for
        // which no retry was needed. Only count actual inspection blockers.
        if !row.reasons.iter().any(|reason| {
            matches!(
                reason.code,
                "stale/process-unreadable"
                    | "stale/process-scan-unavailable"
                    | "stale/sudo-scan-failed"
            )
        }) {
            return;
        }
        self.affected += 1;
        // The same processes can appear on every row. Managed trees and
        // retries can have different observations, so never add these up.
        if let Some(n) = row.unreadable {
            self.max_unreadable = self.max_unreadable.max(Some(n));
        } else {
            self.unavailable += 1;
        }
    }

    fn describe(&self, sudo_scan: bool, doc: &mut JsonObject, lines: &mut Vec<String>) {
        let mut visibility = JsonObject::from([
            ("affected_trees", number(self.affected as u64)),
            ("scan_unavailable_trees", number(self.unavailable as u64)),
            (
                "max_unreadable_processes",
                self.max_unreadable
                    .map_or(Value::Null, |n| number(n as u64)),
            ),
            ("sudo_scan", sudo_scan.into()),
            ("helper_available", Value::Null),
        ]);
        if self.affected != 0 {
            lines.push(format!(
                "Process inspection incomplete on {}. Writers may still be active.",
                worktrees(self.affected)
            ));
        }
        if self.unavailable != 0 {
            lines.push(format!(
                "Could not list processes for {}. Check access to /proc.",
                worktrees(self.unavailable)
            ));
        }
        if let Some(n) = self.max_unreadable.filter(|n| *n > 0) {
            // File trust only. The full setup check would invoke sudo.
            let available = activity::usable_helper().is_ok();
            visibility.set("helper_available", available.into());
            let file = if available {
                "present and trusted"
            } else {
                "unavailable (missing or untrusted)"
            };
            let opt_in = if sudo_scan { "enabled" } else { "disabled" };
            lines.push(format!("Unreadable processes (maximum per check)  ·  {n}"));
            lines.push(format!(
                "Holder helper file {file}  ·  --sudo-scan {opt_in}"
            ));
            lines.push("Read about the optional helper without running sudo.".into());
            view::command(
                doc,
                lines,
                "next_diagnostic_argv",
                &["ckpt", "ws", "setup-holder-scan", "--help"],
            );
        }
        doc.set("process_visibility", visibility.into());
    }
}

fn project_errors(plan: &Plan, lines: &mut Vec<String>) -> Vec<Value> {
    let mut issues = Vec::new();
    let mut add = |path: &str, errors: &[String], unavailable: bool| {
        for error in errors {
            lines.push(format!("Check project {path:?}  ·  {error:?}"));
        }
        issues.push(
            JsonObject::from([
                ("project", path.into()),
                ("unavailable", unavailable.into()),
                ("errors", crate::ws_sudo_scan::strings_json(errors)),
            ])
            .into(),
        );
    };
    for (path, why) in &plan.unavailable {
        add(path, std::slice::from_ref(why), true);
    }
    for repo in &plan.projects {
        if !repo.errors.is_empty() {
            add(&repo.project.dir.to_string_lossy(), &repo.errors, false);
        }
    }
    issues
}

pub(super) fn append(plan: &Plan, sudo_scan: bool, doc: &mut JsonObject, lines: &mut Vec<String>) {
    let incomplete = plan.incomplete();
    let empty = doc
        .get("actions")
        .and_then(Value::as_array)
        .is_some_and(|a| a.is_empty());
    let mut totals = view::Totals::default();
    let mut visibility = Visibility::default();
    let mut unknown = 0;
    let mut checkpoints = 0;
    for row in &plan.rows {
        if let Some(facts) = &row.facts {
            totals.add(row, facts);
        }
        visibility.observe(row);
        unknown += usize::from(row.unknown());
        checkpoints += usize::from(row.checkpoint.is_some());
    }

    let mut summary = Vec::new();
    let projects = plan.projects.len() + plan.unavailable.len();
    let trees = plan.rows.len();
    let state = if incomplete { "incomplete" } else { "complete" };
    doc.set("completeness", state.into());
    summary.push(format!(
        "{}  ·  Projects {projects} ({} unavailable)  ·  Worktrees {trees} ({unknown} unresolved)",
        state.to_uppercase(),
        plan.unavailable.len()
    ));
    if empty {
        summary.push(if incomplete {
            "No recommended actions from the available evidence. Unresolved checks could change this result.".into()
        } else if trees == 0 {
            "No recommended actions. No linked worktrees found.".into()
        } else {
            "No recommended actions. No worktree in scope met the recommendation criteria.".into()
        });
    } else if incomplete {
        summary.push("Unresolved projects and worktrees are excluded from the proposal.".into());
    }
    visibility.describe(sudo_scan, doc, &mut summary);
    let errors = project_errors(plan, &mut summary);
    doc.set(
        "counts",
        JsonObject::from([
            ("projects", number(projects as u64)),
            (
                "unavailable_projects",
                number(plan.unavailable.len() as u64),
            ),
            ("projects_with_errors", number(errors.len() as u64)),
            ("trees", number(trees as u64)),
            ("incomplete_trees", number(unknown as u64)),
            ("trees_with_checkpoint", number(checkpoints as u64)),
        ])
        .into(),
    );
    doc.set("project_errors", Value::Array(errors));

    let groups = plan.blockers();
    if !groups.is_empty() {
        let counts = groups
            .iter()
            .map(|(code, n)| format!("{code} ({n})"))
            .collect::<Vec<_>>();
        summary.push(format!(
            "Blockers by worktree (may overlap)  ·  {}",
            counts.join("  ·  ")
        ));
    }
    doc.set(
        "blockers",
        Value::Array(
            groups
                .into_iter()
                .map(|(code, n)| {
                    JsonObject::from([("code", code.into()), ("trees", number(n as u64))]).into()
                })
                .collect(),
        ),
    );

    if incomplete && !doc.contains_key("next_diagnostic_argv") {
        let mut argv = vec!["ckpt", "cleanup", "plan"];
        // Keep one-off projects in scope, even when they could not be opened.
        argv.extend(plan.projects.iter().filter_map(|r| r.project.dir.to_str()));
        argv.extend(plan.unavailable.iter().map(|(path, _)| path.as_str()));
        if let Some(source) = &plan.context {
            argv.extend(["--context", &source.path]);
        }
        summary.push("Inspect the project and worktree checks in a read-only plan.".into());
        view::command(doc, &mut summary, "next_diagnostic_argv", &argv);
    }

    doc.set(
        "totals",
        JsonObject::from([
            ("measured", number(totals.measured)),
            ("allocated_bytes", number(totals.allocated)),
            ("detected_output_bytes", number(totals.output)),
        ])
        .into(),
    );
    if totals.measured > 0 {
        summary.push(format!(
            "Measured {}  ·  {} allocated  ·  {} detected output",
            worktrees(totals.measured as usize),
            bytes(totals.allocated as f64),
            bytes(totals.output as f64)
        ));
    }
    if checkpoints > 0 {
        summary.push(format!(
            "Recorded checkpoints for {}  ·  Contents unverified. See cleanup history for recovery receipts.",
            worktrees(checkpoints)
        ));
    } else if trees > 0 {
        summary.push("This preview found no recorded checkpoints for these worktrees.".into());
    }
    lines.splice(0..0, summary);
}

#[cfg(test)]
mod tests;

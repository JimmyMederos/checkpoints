//! One live recommendation for the terminal and API. Never execute here.
//! History comparison is additional context, not a source of permission.
use super::*;
use inventory::comparison::{self, Changes};
use view::number;
mod integration;

pub(super) fn exception(r: &Row) -> Option<&'static str> {
    if r.unknown() {
        return Some("incomplete inspection");
    }
    if r.verdict() == "in_progress" {
        return Some("check cleanup history");
    }
    if r.assessment() == "active" {
        return Some("in use or recently changed");
    }
    if r.signals.pulls.iter().any(|(_, state)| state == "OPEN") {
        return Some("open pull request");
    }
    let Some(f) = &r.facts else {
        return Some("inspection unavailable");
    };
    if f.staged || f.modified + f.ignored + f.untracked > 0 {
        return Some("local changes");
    }
    if !f.excluded.is_empty() {
        return Some("review exclusions separately");
    }
    if f.unpushed != Some(0) {
        return Some("check local commits");
    }
    if f.merged != Some(true) {
        return Some("merge into primary unconfirmed");
    }
    if r.selection.is_none()
        || r.held != 0
        || r.unreadable != Some(0)
        // Manual owner review can include byte-for-byte Git fixtures.
        // The automated release policy still excludes those layouts.
        || !(r.merged_handoff() || policy::clean(f))
        || f.changes.partial
        || !f.changes.paths.is_empty()
    {
        return Some("keep or inspect individually");
    }
    None
}

pub(super) fn indices(plan: &Plan) -> impl Iterator<Item = usize> + '_ {
    plan.rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| exception(r).is_none().then_some(i))
}

pub(super) fn proposal(plan: &Plan) -> Value {
    let mut ids = Vec::new();
    let mut handoffs = 0;
    let mut allocated = 0u64;
    let mut rescue = 0u64;
    for i in indices(plan) {
        let row = &plan.rows[i];
        ids.push(view::text(&row.selection));
        handoffs += u64::from(row.handoff());
        allocated = allocated.saturating_add(row.allocated());
        rescue = rescue.saturating_add(row.facts.as_ref().map_or(0, |f| f.rescue_bytes));
    }
    JsonObject::from([
        ("count", number(ids.len() as u64)),
        ("selections", Value::Array(ids)),
        ("handoffs", number(handoffs)),
        ("allocated_bytes", number(allocated)),
        ("rescue_logical_bytes", number(rescue)),
    ])
    .into()
}

fn paths(changes: &Changes, label: &str, lines: &mut Vec<String>) -> Value {
    let mut items = Vec::new();
    for (kind, path) in &changes.paths {
        lines.push(format!("    {label}  ·  {kind}  {path:?}"));
        items.push(
            JsonObject::from([("kind", (*kind).into()), ("path", path.as_str().into())]).into(),
        );
    }
    JsonObject::from([
        ("paths", Value::Array(items)),
        ("partial", changes.partial.into()),
    ])
    .into()
}

pub(super) fn review(
    p: &ParsedArgs,
    out: &mut impl Write,
    roots: &[String],
    opts: Options,
) -> Result<i32, CliError> {
    let plan = Plan::preview(p, roots, opts, false)?.with_context(p)?;
    let mut partial = plan.incomplete();
    let mut lines = vec![];
    let mut projects = vec![];
    let mut rows = vec![];
    let mut submitted = vec![];
    let mut grouped = std::collections::BTreeMap::new();
    let mut groups = integration::Groups::default();
    let mut divergence = vec![];
    let mut local_count = 0;
    let mut exclusive_count = 0;
    let mut limited = 0;
    for (name, why) in &plan.unavailable {
        lines.push(format!("Unavailable  {name:?}  {why:?}"));
        projects.push(
            JsonObject::from([
                ("project", name.as_str().into()),
                ("error", why.as_str().into()),
            ])
            .into(),
        );
    }
    for (n, repo) in plan.projects.iter().enumerate() {
        let root = &repo.project.dir;
        let heads = repo
            .listed
            .iter()
            .map(|t| t.head.as_deref())
            .collect::<Option<Vec<_>>>();
        let history = heads.and_then(|heads| comparison::compare(&repo.project, &heads));
        if history.is_none() && !repo.listed.is_empty() {
            lines.push(format!("Commit comparison unavailable for {root:?}"));
            partial = true;
        }
        let position = history.as_ref().and_then(|c| c.primary_vs_default).map_or(
            Value::Null,
            |(ahead, behind)| {
                if ahead != 0 || behind != 0 {
                    let name = history
                        .as_ref()
                        .and_then(|h| h.default_name.as_deref())
                        .unwrap_or("origin/HEAD");
                    divergence.push(format!(
                        "  {root:?}  ·  Primary is {ahead} ahead, {behind} behind local {name:?}"
                    ));
                }
                JsonObject::from([("ahead", number(ahead)), ("behind", number(behind))]).into()
            },
        );
        for why in &repo.errors {
            lines.push(format!("Check {root:?}  {why:?}"));
        }
        projects.push(
            JsonObject::from([
                ("project", root.to_string_lossy().as_ref().into()),
                (
                    "primary",
                    history
                        .as_ref()
                        .map_or(Value::Null, |c| c.primary.as_str().into()),
                ),
                (
                    "default_branch",
                    history
                        .as_ref()
                        .map_or(Value::Null, |c| view::text(&c.default_name)),
                ),
                ("primary_vs_default", position),
                (
                    "default_tip",
                    history
                        .as_ref()
                        .map_or(Value::Null, |c| view::text(&c.default)),
                ),
                (
                    "errors",
                    Value::Array(repo.errors.iter().cloned().map(Value::from).collect()),
                ),
            ])
            .into(),
        );
        for row in plan.rows.iter().filter(|r| r.project == n) {
            let why = exception(row);
            let mut item = JsonObject::from([
                ("project", root.to_string_lossy().as_ref().into()),
                ("path", row.path.as_str().into()),
                ("head", view::text(&row.head)),
                ("branch", view::text(&row.branch)),
                ("verdict", row.verdict().into()),
                ("in_batch", why.is_none().into()),
                ("exception", why.map_or(Value::Null, Value::from)),
                (
                    "blockers",
                    Value::Array(row.reasons.iter().map(|r| r.code.into()).collect()),
                ),
            ]);
            if let Some(why) = why {
                *grouped.entry(why).or_insert(0usize) += 1;
                lines.push(format!("  {why}  ·  {:?}", row.path));
            } else {
                let handoff = if row.handoff() {
                    "owner handoff"
                } else {
                    "released"
                };
                let fixtures = if row.facts.as_ref().is_some_and(|f| f.tracked_stores > 0) {
                    "  ·  includes verified Git fixtures"
                } else {
                    ""
                };
                submitted.push(format!("  {handoff}  ·  {:?}{fixtures}", row.path));
                lines.push(format!("  In batch  ·  {:?}", row.path));
                item.set("selection", view::text(&row.selection));
            }
            // Registry receipts can outlive the Git checkout. Do not compare
            // their old HEAD to a current peer or treat them as failed scans.
            if row.verdict() == "in_progress" {
                item.set("incomplete", false.into());
                rows.push(Value::Object(item));
                continue;
            }
            let diff = row
                .head
                .as_ref()
                .and_then(|h| history.as_ref()?.differences.get(h));
            let mut incomplete = row.unknown() || row.facts.is_none();
            if let Some(f) = &row.facts {
                local_count += usize::from(!f.changes.paths.is_empty());
                item.set("tracked_stores", number(f.tracked_stores));
                item.set("local", paths(&f.changes, "local", &mut lines));
                incomplete |= f.changes.partial || f.nested;
                let mut exclusions = vec![];
                for ex in &f.excluded {
                    lines.push(format!("    excluded root  {:?}", ex.path));
                    exclusions.push(ex.path.as_str().into());
                }
                item.set("excluded_roots", Value::Array(exclusions));
            }
            if let Some(diff) = diff {
                exclusive_count += usize::from(!diff.commits.is_empty());
                incomplete |= diff.truncated;
                item.set("exclusive_commits_partial", diff.truncated.into());
                item.set(
                    "exclusive_commits",
                    Value::Array(diff.commits.iter().map(|h| h.as_str().into()).collect()),
                );
                for id in &diff.commits {
                    lines.push(format!("    exclusive commit  {id}"));
                }
            }
            if let Some(changes) = diff.and_then(|d| d.branch_paths.as_ref()) {
                item.set("branch_changes", paths(changes, "branch", &mut lines));
                incomplete |= changes.partial
                    || (!changes.paths.is_empty()
                        && diff.and_then(|d| d.changed_paths_match_tip).is_none());
            } else {
                incomplete = true;
            }
            row.signals.json(&mut item);
            item.set(
                "integration",
                groups.add(row, history.as_ref(), diff, incomplete, &mut lines),
            );
            if incomplete {
                limited += 1;
                lines.push(format!("    Partial evidence for {:?}", row.path));
                partial = true;
            }
            item.set("incomplete", incomplete.into());
            rows.push(Value::Object(item));
        }
    }
    let count = submitted.len();
    let mut result = vec![
        format!("Review  ·  {count} clean, merged worktrees without exclusions  ·  {} exceptions",rows.len()-count),
        "Preview only. Quarantine saves files first. Space depends on rescue costs and a later purge.".into(),
    ];
    result.push(format!(
        "{local_count} worktrees with local paths  ·  {exclusive_count} with exclusive commits"
    ));
    if partial {
        result.push(format!("INCOMPLETE  ·  {limited} rows with missing or limited evidence. Check project errors and partial results in --json."));
        if !opts.sudo_scan
            && plan.rows.iter().any(|r| {
                r.reasons
                    .iter()
                    .any(|b| b.code == "stale/process-unreadable")
            })
        {
            result.push("Process visibility limited. See ckpt ws setup-holder-scan --help.".into());
        }
    }
    for (why, n) in grouped {
        result.push(format!("  {n:>5}  {why}"));
    }
    let integration_groups = groups.render(&mut result);
    result.extend(divergence.into_iter().take(3));
    result.extend(submitted.into_iter().take(8));
    if count > 8 {
        result.push(format!(
            "  … and {} more proposed trees. Review all paths before confirming.",
            count - 8
        ));
    }
    if count > 0 {
        result.push("Use ckpt cleanup -i with the same scope and options. Type batch to mark the fresh proposal, then a to review every path.".into());
    }
    result.push("Exclusive commits are relative to linked tips, primary and local origin/HEAD. Branch changes start at the fork from origin/HEAD or primary.".into());
    if lines.len() <= 32 {
        result.extend(lines);
    } else {
        result.push("Use --json for per-tree paths, commits and exceptions. Use ckpt cleanup plan to inspect blockers.".into());
    }
    plan.check_ownership_key()?;
    let doc = JsonObject::from([
        ("action", "review".into()),
        ("schema", 1.into()),
        ("incomplete", partial.into()),
        ("batch", proposal(&plan)),
        ("integration_groups", integration_groups),
        ("projects", Value::Array(projects)),
        ("worktrees", Value::Array(rows)),
    ]);
    emit(p, &doc.into(), &result, out)?;
    Ok(if partial { 3 } else { 0 })
}

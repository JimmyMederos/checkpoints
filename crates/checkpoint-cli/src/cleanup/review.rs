//! Advisory discovery on the live and cached reports. The UI may rank work,
//! but only a fresh plan, independently checked at apply time, can authorize it.
use super::*;
use crate::emit::bytes;
use report::{count, field};
use std::collections::BTreeMap;
use view::number;

fn rows<'a>(doc: &'a JsonObject, key: &str) -> impl Iterator<Item = &'a JsonObject> {
    doc.get(key)
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_object)
}

fn evidence(row: &JsonObject) -> &JsonObject {
    row.get("evidence")
        .and_then(Value::as_object)
        .unwrap_or(row)
}

/// Only called by live inventory. Never follow a project path from a report.
pub(super) fn enrich(doc: &mut JsonObject, plan: &Plan) {
    let Some(Value::Array(mut trees)) = doc.remove("worktrees") else {
        return;
    };
    let mut by_project: BTreeMap<String, Vec<&mut JsonObject>> = BTreeMap::new();
    for tree in &mut trees {
        if let Value::Object(row) = tree {
            row.remove("snapshot");
            by_project
                .entry(field(row, "project").to_owned())
                .or_default()
                .push(row);
        }
    }
    for repo in &plan.projects {
        let Some(list) = by_project.remove(repo.project.dir.to_string_lossy().as_ref()) else {
            continue;
        };
        let heads = list.iter().map(|r| field(r, "head")).collect::<Vec<_>>();
        let snapshots = inventory::discovery::Snapshots::read(&repo.project, &heads);
        for row in list {
            let head = field(row, "head");
            let Some((tree, other, main)) = snapshots.get(head) else {
                continue;
            };
            let default = snapshots.default_branch(head);
            let branch = default.as_ref().map_or(Value::Null, |d| {
                JsonObject::from([
                    ("name", d.name.into()),
                    ("tip", d.tip.into()),
                    ("ancestor_observed", d.ancestor.into()),
                    (
                        "matching_commit",
                        d.matching_commit.map_or(Value::Null, Value::from),
                    ),
                ])
                .into()
            });
            let possible = main.is_some_and(|commit| commit != head)
                && evidence(row).get("merged_into_main_checkout") == Some(&Value::Bool(false));
            let possible = possible
                || default
                    .is_some_and(|d| !d.ancestor && d.matching_commit.is_some_and(|c| c != head));
            row.set(
                "snapshot",
                JsonObject::from([
                    ("tree", tree.into()),
                    ("other_worktrees", number(other as u64)),
                    (
                        "matching_main_commit",
                        main.map_or(Value::Null, Value::from),
                    ),
                    ("possible_squash", possible.into()),
                    ("default_branch", branch),
                ])
                .into(),
            );
        }
    }
    doc.set("worktrees", Value::Array(trees));
}

fn matched_default(snapshot: &JsonObject) -> Option<(&str, bool)> {
    let d = snapshot.get("default_branch")?.as_object()?;
    let ancestor = d.get("ancestor_observed") == Some(&true.into());
    (ancestor || !field(d, "matching_commit").is_empty()).then(|| (field(d, "name"), ancestor))
}

fn local_changes(facts: &JsonObject) -> bool {
    facts.get("local_changes") == Some(&true.into())
        || facts.get("staged") == Some(&true.into())
        || ["modified", "untracked", "ignored"]
            .iter()
            .any(|key| count(facts, key) > 0)
}

fn triage(row: &JsonObject) -> (&'static str, &'static str) {
    let facts = evidence(row);
    let assessment = field(row, "assessment");
    let verdict = field(row, "verdict");
    if verdict == "in_progress" {
        return ("resume", "unfinished cleanup");
    }
    if assessment == "active" {
        return ("active", "recent activity or ownership");
    }
    if local_changes(facts) {
        return ("preserve", "local changes");
    }
    if count(facts, "unpushed") > 0 {
        return ("preserve", "unpushed commits");
    }
    if verdict == "cannot_tell" || assessment == "unavailable" {
        return ("unknown", "incomplete inspection");
    }
    if assessment == "review_work" {
        return ("preserve", "nested work or exclusions");
    }
    if rows(row, "pull_requests").any(|pr| field(pr, "state") == "OPEN") {
        return ("active", "open pull request");
    }
    if !matches!(verdict, "candidate" | "handoff_required") {
        return ("keep", "blocked");
    }
    if facts.get("unpushed").and_then(Value::as_int) != Some(0) {
        return ("unknown", "remote history unavailable");
    }
    if facts
        .get("has_exclusions")
        .and_then(Value::as_bool)
        .is_none()
        && facts.get("excluded").and_then(Value::as_array).is_none()
    {
        return ("unknown", "refresh exclusion evidence");
    }
    if facts.get("has_exclusions") == Some(&true.into()) || rows(facts, "excluded").next().is_some()
    {
        return ("inspect", "review excluded output");
    }
    if facts.get("merged_into_main_checkout") == Some(&true.into()) {
        return ("matched", "in primary history");
    }
    if let Some(snapshot) = row.get("snapshot").and_then(Value::as_object) {
        if let Some((_, ancestor)) = matched_default(snapshot) {
            return if ancestor {
                ("matched", "in local default history")
            } else {
                ("matched", "same tree in local default history")
            };
        }
        if !field(snapshot, "matching_main_commit").is_empty() {
            return ("matched", "same tree in primary history");
        }
        if count(snapshot, "other_worktrees") > 0 {
            return ("inspect", "shared tree only");
        }
    }
    if rows(row, "pull_requests").any(|pr| field(pr, "state") == "MERGED") {
        return ("inspect", "merged PR reported. Verify the target");
    }
    ("inspect", "check integration with ckpt cleanup review")
}

// Keep the original order and selection IDs. The review rank is advisory,
// including for externally created checkouts with no rescue yet.
fn proposal(doc: &mut JsonObject, review: &mut JsonObject, lines: &mut Vec<String>) {
    let Some(Value::Array(mut worktrees)) = doc.remove("worktrees") else {
        return;
    };
    let mut groups = BTreeMap::new();
    let mut ranked = Vec::new();
    for value in &mut worktrees {
        let Value::Object(row) = value else {
            continue;
        };
        let (group, why) = triage(row);
        let n = count(row, "allocated_bytes").max(count(evidence(row), "allocated_bytes"));
        let totals = groups.entry(group).or_insert((0u64, 0u64));
        totals.0 += 1;
        totals.1 = totals.1.saturating_add(n);
        let order = match group {
            "resume" => 0,
            "matched" => 1,
            "inspect" => 2,
            "preserve" => 3,
            "unknown" => 4,
            "keep" => 5,
            _ => 6,
        };
        ranked.push((
            (order, std::cmp::Reverse(n), field(row, "path").to_owned()),
            group,
            why,
            row,
        ));
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0));
    for (i, ((_, _, path), group, why, row)) in ranked.into_iter().enumerate() {
        if i < 3 && matches!(group, "resume" | "matched" | "inspect" | "preserve") {
            lines.push(format!("  {group}  ·  {why}  ·  {path:?}"));
        }
        row.set(
            "triage",
            JsonObject::from([
                ("group", group.into()),
                ("reason", why.into()),
                ("rank", number(i as u64 + 1)),
            ])
            .into(),
        );
    }
    let mut summary = JsonObject::new();
    for (group, (n, size)) in groups {
        summary.set(
            group,
            JsonObject::from([("worktrees", number(n)), ("allocated_bytes", number(size))]).into(),
        );
    }
    review.set("groups", summary.into());
    doc.set("worktrees", Value::Array(worktrees));
}

fn long_running(start: &str) -> bool {
    checkpoint_format::parse_iso_ms_utc(start)
        .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms.try_into().ok()?)))
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age.as_secs() >= 86400)
}

// Evaluate both formats here so scan, status and cleanup agree. Counts can
// overlap, e.g. a checkout can contain edits and share a committed tree.
pub(super) fn summarize(doc: &mut JsonObject) -> Vec<String> {
    let mut review = JsonObject::new();
    let mut lines = Vec::new();
    if doc.get("ownership_changed") == Some(&Value::Bool(true)) {
        lines.push("Ownership changed. Some rows are hidden until ckpt cleanup scan.".into());
    }
    let mut same = 0;
    let mut squash = 0;
    let mut edits = 0;
    let mut unpushed = 0;
    let mut unfinished = 0;
    let mut operations = 0;
    let mut example = None;
    let mut matching = 0;
    let mut defaults = BTreeMap::new();
    let mut peers = BTreeMap::new();
    let mut storage = BTreeMap::new();
    for row in rows(doc, "worktrees") {
        if let Some(snapshot) = row.get("snapshot").and_then(Value::as_object) {
            matching += 1;
            if let Some((name, _)) = matched_default(snapshot) {
                *defaults.entry(name).or_insert(0u64) += 1;
            }
            if count(snapshot, "other_worktrees") > 0 {
                same += 1;
                let key = (field(row, "project"), field(snapshot, "tree"));
                let (paths, dirty) = peers.entry(key).or_insert((Vec::new(), 0u64));
                paths.push(Value::from(field(row, "path")));
                *dirty += u64::from(local_changes(evidence(row)));
            }
            if snapshot.get("possible_squash") == Some(&Value::Bool(true)) {
                squash += 1;
                example.get_or_insert(field(row, "path"));
            }
        }
        let facts = evidence(row);
        for item in rows(facts, "storage") {
            let size = storage
                .entry((field(item, "tool"), field(item, "kind")))
                .or_insert(0u64);
            *size = size.saturating_add(count(item, "allocated_bytes"));
        }
        edits += u64::from(local_changes(facts));
        unpushed += u64::from(count(facts, "unpushed") > 0);
        unfinished += u64::from(field(row, "verdict") == "in_progress");
        operations += u64::from(!field(facts, "operation").is_empty());
    }
    review.set(
        "shared_snapshots",
        Value::Array(
            peers
                .into_iter()
                .map(|((project, tree), (paths, dirty))| {
                    JsonObject::from([
                        ("project", project.into()),
                        ("tree", tree.into()),
                        ("worktrees", Value::Array(paths)),
                        ("local_changes", number(dirty)),
                    ])
                    .into()
                })
                .collect(),
        ),
    );
    let active = rows(doc, "sessions").count() as u64;
    let long = rows(doc, "sessions")
        .filter(|r| long_running(field(r, "started_at")))
        .count() as u64;
    let mut unclaimed = 0;
    let mut lost = 0;
    let mut outstanding = 0;
    if let Some(builds) = doc.get("builds").and_then(Value::as_object) {
        for t in rows(builds, "targets") {
            match field(t, "checkout_status") {
                "unclaimed" => unclaimed += 1,
                "unavailable" | "replaced" | "unverified" => lost += 1,
                _ => {}
            }
            if field(t, "released_at").is_empty() && long_running(field(t, "claimed_at")) {
                outstanding += 1;
            }
        }
    }
    for (key, n) in [
        ("snapshot_comparisons", matching),
        ("default_branch_matches", defaults.values().sum()),
        ("shared_snapshot_worktrees", same),
        ("possible_squashes", squash),
        ("local_changes", edits),
        ("unpushed", unpushed),
        ("git_operations", operations),
        ("unfinished_cleanup", unfinished),
        ("active_sessions", active),
        ("sessions_over_24h", long),
        ("claims_over_24h", outstanding),
        ("unclaimed_builds", unclaimed),
        ("unverified_checkouts", lost),
    ] {
        review.set(key, number(n));
    }
    if operations + unfinished > 0 {
        lines.push(format!("Check first  ·  Git operations {operations}  ·  Unfinished cleanups {unfinished}  ·  ckpt cleanup history"));
    }
    if active + outstanding > 0 {
        lines.push(format!("Active sessions {active}  ·  Open over 24h  ·  Sessions {long}  ·  Build claims {outstanding}"));
        lines.push(
            "  Check ckpt agent list and ckpt builds list. Age never releases ownership.".into(),
        );
    }
    if unclaimed + lost > 0 {
        lines.push(format!(
            "Build ownership  ·  Unclaimed {unclaimed}  ·  Missing or unverified checkouts {lost}"
        ));
    }
    for (branch, n) in defaults.into_iter().take(3) {
        lines.push(format!(
            "Local {branch:?}  ·  {n} history or tree matches  ·  remote may have changed"
        ));
    }
    let mut storage = storage.into_iter().collect::<Vec<_>>();
    storage.sort_by_key(|(_, size)| std::cmp::Reverse(*size));
    if !storage.is_empty() {
        let top = storage
            .iter()
            .take(4)
            .map(|((tool, kind), size)| {
                format!(
                    "{} {} {}",
                    tool.escape_debug(),
                    kind.escape_debug(),
                    bytes(*size as f64)
                )
            })
            .collect::<Vec<_>>();
        lines.push(format!(
            "Tool layouts (allocated, may contain work)  ·  {}",
            top.join("  ·  ")
        ));
    }
    review.set(
        "storage",
        Value::Array(
            storage
                .into_iter()
                .map(|((tool, kind), size)| {
                    JsonObject::from([
                        ("tool", tool.into()),
                        ("kind", kind.into()),
                        ("allocated_bytes", number(size)),
                    ])
                    .into()
                })
                .collect(),
        ),
    );
    if same + squash > 0 {
        lines.push(format!(
            "Worktrees sharing a committed snapshot {same}  ·  Possible squash merges {squash}"
        ));
        if let Some(path) = example {
            lines.push(format!("  Example {path:?}"));
        }
        lines.push(
            "  A matching snapshot says nothing about local edits or permission to remove.".into(),
        );
    }
    proposal(doc, &mut review, &mut lines);
    doc.set("review", review.into());
    lines
}

pub(super) fn order(plan: &Plan, opts: Options) -> Vec<(u64, String)> {
    let (Value::Object(mut doc), _, _) = view::report(plan, opts, false) else {
        return vec![];
    };
    enrich(&mut doc, plan);
    proposal(&mut doc, &mut JsonObject::new(), &mut Vec::new());
    rows(&doc, "worktrees")
        .filter_map(|row| {
            let item = row.get("triage")?.as_object()?;
            Some((
                count(item, "rank"),
                format!("{}  ·  {}", field(item, "group"), field(item, "reason")),
            ))
        })
        .collect()
}

pub(super) fn screen(doc: &JsonObject, summary: Vec<String>) -> Vec<String> {
    let metric = |group: &str, k: &str| {
        doc.get(group)
            .and_then(Value::as_object)
            .map_or(0, |o| count(o, k))
    };
    let mut lines = vec![
        format!(
            "Worktree cleanup  ·  preview  ·  Projects {}  ·  Worktrees {}  ·  {} allocated",
            rows(doc, "projects").count(),
            rows(doc, "worktrees").count(),
            bytes(metric("totals", "allocated_bytes") as f64)
        ),
        format!(
            "Released {}  ·  Needs handoff {}  ·  Keep {}  ·  Unknown {}  ·  In progress {}",
            metric("counts", "candidate"),
            metric("counts", "handoff_required"),
            metric("counts", "keep"),
            metric("counts", "cannot_tell"),
            metric("counts", "in_progress")
        ),
        format!(
            "{} with local changes  ·  {} with unpushed commits  ·  {} detected output",
            metric("review", "local_changes"),
            metric("review", "unpushed"),
            bytes(metric("totals", "detected_output_bytes") as f64)
        ),
    ];
    if doc.get("incomplete") == Some(&Value::Bool(true)) {
        lines.push(
            "INCOMPLETE  ·  unknown entries are excluded. Inspect with ckpt cleanup plan.".into(),
        );
        if rows(doc, "blockers").any(|r| field(r, "code") == "stale/process-unreadable") {
            lines.push("Process inspection incomplete. See ckpt ws setup-holder-scan --help and --sudo-scan.".into());
        }
        for p in rows(doc, "projects")
            .filter(|p| {
                p.get("errors")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
            })
            .take(3)
        {
            lines.push(format!("  Check project {:?}", field(p, "project")));
        }
    }
    lines.extend(summary);
    let mut ranked: Vec<_> = rows(doc, "worktrees")
        .filter(|r| count(r, "input_bytes") > 0)
        .collect();
    ranked.sort_by_key(|r| std::cmp::Reverse(count(r, "input_bytes")));
    if !ranked.is_empty() {
        lines.push(format!(
            "\nLargest review options  ·  showing {} of {}  ·  gross input, savings vary",
            ranked.len().min(5),
            ranked.len()
        ));
        for row in ranked.into_iter().take(5) {
            let label = if field(row, "verdict") == "handoff_required" {
                "handoff"
            } else {
                "released"
            };
            lines.push(format!(
                "  {:>10}  {:<10}  {label:<8}  {:?}",
                bytes(count(row, "input_bytes") as f64),
                field(row, "recommendation"),
                field(row, "path")
            ));
        }
    } else {
        lines.push("No ranked worktree savings right now.".into());
    }
    if let Some(builds) = doc.get("builds").and_then(Value::as_object) {
        lines.push(String::new());
        builds::dashboard(builds, &mut lines, false);
    }
    if metric("totals", "custom_excluded_bytes") > 0 {
        lines.push("Check individual artifacts with ckpt cleanup --archive-output.".into());
    }
    lines.push(format!(
        "\n{} clean, merged trees for batch review  ·  ckpt cleanup review  ·  ckpt cleanup space",
        metric("batch", "count")
    ));
    lines.push("Review  ·  ckpt cleanup -i   ·   Full details  ·  ckpt cleanup plan".into());
    lines.push("Recovery  ·  ckpt cleanup history   ·   Preview only. No files removed.".into());
    lines
}

//! Reuse only complete external observations. The public report carries
//! original observation times. A cache hit never renews one.
use super::*;
use std::collections::HashMap;

#[derive(Default)]
pub(in crate::cleanup) struct Refresh {
    ownership_key: String,
    previous: HashMap<String, JsonObject>,
    refs: HashMap<String, Option<String>>,
    reused: Vec<JsonObject>,
}

impl Refresh {
    pub(super) fn new(previous: Option<JsonObject>, opts: Options) -> Self {
        let mut this = Self::default();
        if let Some(old) = previous.filter(|doc| {
            doc.get("idle_seconds") == Some(&view::number(opts.idle.as_secs()))
                && doc.get("sudo_scan") == Some(&opts.sudo_scan.into())
        }) {
            this.ownership_key = field(&old, "ownership_key").to_owned();
            for item in old
                .get("worktrees")
                .and_then(Value::as_array)
                .unwrap_or_default()
            {
                if let Some(row) = item.as_object() {
                    this.previous.insert(field(row, "path").into(), row.clone());
                }
            }
        }
        this
    }

    pub(in crate::cleanup) fn check_ownership(&mut self, key: &str) {
        // A claim may have started and ended without writing to its checkout.
        if self.ownership_key != key {
            self.previous.clear();
        }
    }

    pub(in crate::cleanup) fn begin_project(&mut self, project: &Project) {
        self.refs.insert(
            project.dir.to_string_lossy().into_owned(),
            inventory::reference_key(project),
        );
    }

    pub(in crate::cleanup) fn reuse(
        &mut self,
        project: &Project,
        at: &protect::Listed,
        tree: &Path,
    ) -> bool {
        let Some(mut row) = tree.to_str().and_then(|s| self.previous.remove(s)) else {
            return false;
        };
        let name = project.dir.to_string_lossy();
        let Some(Some(key)) = self.refs.get(name.as_ref()) else {
            return false;
        };
        let Some(since) = observed(&row) else {
            return false;
        };
        if at.locked.is_some()
            || at.prunable.is_some()
            || at.head.is_none()
            || field(&row, "project") != name
            || !projects::identity(tree).is_ok_and(|id| id == field(&row, "checkout_id"))
            || field(&row, "references") != key
            || row.get("head") != Some(&view::text(&at.head))
            || row.get("branch") != Some(&view::text(&at.branch))
            || field(&row, "ownership") != "external"
            || field(&row, "verdict") != "handoff_required"
            || row.get("storage").and_then(Value::as_array).is_none()
            || !since.elapsed().is_ok_and(|age| age < MAX_REUSE)
            || !inventory::quiet_since(project, tree, since)
        {
            return false;
        }
        row.set("reused", true.into());
        self.reused.push(row);
        true
    }

    pub(super) fn finish(self, plan: &Plan, started: SystemTime, opts: Options) -> JsonObject {
        let mut rows = self.reused;
        let reused = rows.len();
        let start = stamp(started);
        let mut projects = Vec::new();
        for (path, why) in &plan.unavailable {
            projects.push(Value::from(JsonObject::from([
                ("path", path.as_str().into()),
                ("errors", Value::Array(vec![why.as_str().into()])),
            ])));
        }
        for repo in &plan.projects {
            let archives = archive::directory(&repo.project).and_then(|folder| {
                if !folder.try_exists().ok()? {
                    return Some(0);
                }
                let (items, partial) = recover::history(&folder, None, &mut Vec::new()).ok()?;
                if partial {
                    return None;
                }
                Some(items.as_array()?.len() as u64)
            });
            projects.push(Value::from(JsonObject::from([
                ("path", repo.project.dir.to_string_lossy().as_ref().into()),
                (
                    "history_records",
                    if repo.errors.is_empty() {
                        view::number(repo.history_count() as u64)
                    } else {
                        Value::Null
                    },
                ),
                (
                    "archive_receipts",
                    archives.map_or(Value::Null, view::number),
                ),
                (
                    "errors",
                    Value::Array(repo.errors.iter().cloned().map(Value::from).collect()),
                ),
            ])));
        }
        for row in &plan.rows {
            let project = plan.projects[row.project].project.dir.to_string_lossy();
            let (action, amount) = recommendation(row);
            let reasons = row.reasons.iter().map(|r| Value::from(r.code)).collect();
            let facts = row.facts.as_ref();
            rows.push(JsonObject::from([
                ("project", project.as_ref().into()),
                ("path", row.path.as_str().into()),
                (
                    "checkout_id",
                    view::text(&projects::identity(Path::new(&row.path)).ok()),
                ),
                ("head", view::text(&row.head)),
                (
                    "operation",
                    facts.map_or(Value::Null, |f| view::text(&f.in_progress)),
                ),
                ("branch", view::text(&row.branch)),
                ("ownership", row.ownership.into()),
                ("verdict", row.verdict().into()),
                ("assessment", row.assessment().into()),
                (
                    "has_exclusions",
                    facts.is_some_and(|f| !f.excluded.is_empty()).into(),
                ),
                ("storage", facts.map_or(Value::Null, view::storage)),
                (
                    "merged_into_main_checkout",
                    facts
                        .and_then(|f| f.merged)
                        .map_or(Value::Null, Value::Bool),
                ),
                ("reasons", Value::Array(reasons)),
                (
                    "allocated_bytes",
                    facts.map_or(Value::Null, |f| view::number(f.allocated_bytes)),
                ),
                ("recommendation", action.into()),
                ("input_bytes", view::number(amount)),
                (
                    "local_changes",
                    facts
                        .is_some_and(|f| {
                            f.staged || f.modified > 0 || f.untracked > 0 || f.ignored > 0
                        })
                        .into(),
                ),
                (
                    "unpushed",
                    facts
                        .and_then(|f| f.unpushed)
                        .map_or(Value::Null, view::number),
                ),
                ("observed_at", start.as_str().into()),
                ("reused", false.into()),
                (
                    "references",
                    self.refs
                        .get(project.as_ref())
                        .map_or(Value::Null, view::text),
                ),
            ]));
        }
        // One primary action per tree. Do not count potential savings
        // twice by adding its output and then the entire worktree.
        rows.sort_by(|a, b| {
            let rank = |r: &JsonObject| {
                (
                    field(r, "recommendation") == "keep",
                    std::cmp::Reverse(count(r, "input_bytes")),
                )
            };
            rank(a)
                .cmp(&rank(b))
                .then_with(|| field(a, "path").cmp(field(b, "path")))
        });
        JsonObject::from([
            ("schema", 1.into()),
            ("ownership_key", plan.ownership_key.as_str().into()),
            ("incomplete", plan.incomplete().into()),
            ("inspected_at", start.into()),
            ("finished_at", stamp(SystemTime::now()).into()),
            ("idle_seconds", view::number(opts.idle.as_secs())),
            ("sudo_scan", opts.sudo_scan.into()),
            ("reused", view::number(reused as u64)),
            ("inspected", view::number(plan.rows.len() as u64)),
            ("projects", Value::Array(projects)),
            (
                "worktrees",
                Value::Array(rows.into_iter().map(Value::from).collect()),
            ),
        ])
    }
}

pub(in crate::cleanup) fn recommendation(row: &Row) -> (&'static str, u64) {
    if row.selection.is_none() {
        ("keep", 0)
    } else if row.archive_bytes() > 0 {
        ("archive", row.archive_bytes())
    } else if row.output_bytes() > 0 {
        ("output", row.output_bytes())
    } else if row.assessment() == "likely_finished" {
        ("quarantine", row.allocated())
    } else {
        ("review", 0)
    }
}

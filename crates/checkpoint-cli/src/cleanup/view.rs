//! One report for terminal users and tools. Keep paths as argv in JSON.
use super::*;
use crate::emit::bytes;
use crate::ws_sudo_scan::shell_word;
use std::collections::BTreeMap;

pub(super) fn text(value: &Option<String>) -> Value {
    value.as_deref().map_or(Value::Null, Value::from)
}

pub(super) fn number(n: u64) -> Value {
    Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

pub(super) fn storage(f: &inventory::Facts) -> Value {
    Value::Array(
        f.storage
            .iter()
            .map(|(&(tool, kind), &size)| {
                JsonObject::from([
                    ("tool", tool.into()),
                    ("kind", kind.into()),
                    ("allocated_bytes", number(size)),
                ])
                .into()
            })
            .collect(),
    )
}

pub(super) fn command(o: &mut JsonObject, lines: &mut Vec<String>, key: &str, args: &[&str]) {
    if !args
        .iter()
        .any(|s| s.chars().any(crate::render::is_hidden_or_control))
    {
        lines.push(format!(
            "    {}",
            args.iter()
                .map(|s| shell_word(s))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    } else {
        lines.push(
            "    A path contains control characters. Use the argument array in --json.".into(),
        );
    }
    o.set(
        key,
        Value::Array(args.iter().map(|s| Value::from(*s)).collect()),
    );
}

pub(super) fn recovery(
    o: &mut JsonObject,
    lines: &mut Vec<String>,
    project: &Project,
    r: &Record,
    checkpoint: Option<&str>,
) {
    let store = project.dir.join(DEFAULT_STORE_DIR);
    let store = store.to_string_lossy();
    let id = &r.workspace_id;
    o.set("workspace_id", id.as_str().into());
    o.set("state", r.state.as_str().into());
    o.set("checkpoint", checkpoint.map_or(Value::Null, Value::from));
    if let Some(q) = &r.reclaim {
        o.set("started_at", q.started_at.as_str().into());
        o.set("due_at", text(&q.due_at));
        o.set("note", text(&q.note));
        o.set("bytes_freed", q.bytes_freed.map_or(Value::Null, number));
        o.set("saved_bytes", number(q.saved_bytes));
        o.set("excluded_bytes", number(q.ignored_bytes));
        if let Some(due) = &q.due_at {
            if matches!(
                r.state.as_str(),
                registry::STATE_QUARANTINED | registry::STATE_HELD
            ) {
                lines.push(format!("    Earliest purge {due:?}"));
            }
        }
        if let Some(note) = &q.note {
            lines.push(format!("    {note:?}"));
        }
    }
    match r.state.as_str() {
        registry::STATE_HELD | registry::STATE_QUARANTINED => command(
            o,
            lines,
            "move_back_argv",
            &[
                "ckpt",
                "ws",
                "reclaim",
                id,
                "--move-back",
                "--store",
                &store,
            ],
        ),
        registry::STATE_RECLAIMED => command(
            o,
            lines,
            "restore_preview_argv",
            &["ckpt", "ws", "restore", id, "--dry-run", "--store", &store],
        ),
        _ => {}
    }
    if registry::split_rescue(r).is_some() {
        lines.push(
            "    Split rescue. Check all parts with ckpt ws list before recovering files.".into(),
        );
        o.set("split_rescue", true.into());
    } else if let Some(save) = checkpoint {
        let out = project.dir.with_file_name(format!("{id}-recovered"));
        command(
            o,
            lines,
            "recovery_argv",
            &[
                "checkpoint-recover",
                "--store",
                &store,
                "--ref",
                save,
                "--out",
                &out.to_string_lossy(),
            ],
        );
    }
}

#[derive(Default)]
pub(super) struct Totals {
    pub(super) measured: u64,
    pub(super) allocated: u64,
    pub(super) output: u64,
    pub(super) custom: u64,
    pub(super) archive: u64,
    shared: u64,
    pub(super) eligible: u64,
    pub(super) handoff: u64,
    pub(super) later: u64,
    pub(super) rescue: u64,
}

impl Totals {
    pub(super) fn add(&mut self, r: &Row, f: &inventory::Facts) {
        self.measured += 1;
        self.allocated = self.allocated.saturating_add(f.allocated_bytes);
        self.output = self.output.saturating_add(f.output_bytes);
        if f.custom {
            for root in &f.excluded {
                self.custom = self.custom.saturating_add(root.allocated_bytes);
            }
        }
        self.shared = self.shared.saturating_add(f.shared_bytes);
        if r.selection.is_some() {
            if !f.binaries.is_empty() {
                self.archive += r.archive_bytes();
                return;
            }
            let sum = if r.handoff() {
                &mut self.handoff
            } else {
                &mut self.eligible
            };
            *sum = sum.saturating_add(f.output_bytes);
            self.later = self
                .later
                .saturating_add(f.allocated_bytes.saturating_sub(f.output_bytes));
            self.rescue = self.rescue.saturating_add(f.rescue_bytes);
        }
    }
    fn json(&self) -> JsonObject {
        JsonObject::from([
            ("measured", number(self.measured)),
            ("allocated_bytes", number(self.allocated)),
            ("shared_bytes_excluded", number(self.shared)),
            ("detected_output_bytes", number(self.output)),
            ("custom_excluded_bytes", number(self.custom)),
            ("selectable_archive_input_bytes", number(self.archive)),
            ("candidate_output_bytes", number(self.eligible)),
            ("handoff_output_bytes", number(self.handoff)),
            ("selectable_after_purge_bytes", number(self.later)),
            ("selectable_rescue_logical_bytes", number(self.rescue)),
        ])
    }
}

fn summary(plan: &Plan, totals: &Totals, opts: Options) -> (JsonObject, String) {
    let count = |state| plan.rows.iter().filter(|r| r.verdict() == state).count();
    let ready = count("candidate");
    let handoff = count("handoff_required");
    let keep = count("keep");
    let unknown = count("cannot_tell");
    let pending = count("in_progress");
    let counts = JsonObject::from([
        ("candidate", number(ready as u64)),
        ("handoff_required", number(handoff as u64)),
        ("keep", number(keep as u64)),
        ("cannot_tell", number(unknown as u64)),
        ("in_progress", number(pending as u64)),
    ]);
    let mut title = if opts.archive_output {
        format!("Archive build artifacts  ·  preview  ·  minimum idle {}\nMeasured {}  ·  {} detected output  ·  {} in custom exclusions\nReleased {ready}  ·  Needs handoff {handoff}  ·  Keep {keep}  ·  Unknown {unknown}  ·  In progress {pending}",
            checkpoint_workspace::activity::age(opts.idle), totals.measured, bytes(totals.output as f64), bytes(totals.custom as f64))
    } else {
        format!(
        "Worktree cleanup  ·  preview  ·  minimum idle {}\nMeasured {}  ·  {} allocated  ·  {} detected output\nReleased {} ({} output)  ·  Needs handoff {} ({} output)  ·  Keep {}  ·  Unknown {}  ·  In progress {}",
        checkpoint_workspace::activity::age(opts.idle), totals.measured, bytes(totals.allocated as f64),
        bytes(totals.output as f64),ready,bytes(totals.eligible as f64),handoff,
        bytes(totals.handoff as f64),keep,unknown,pending)
    };
    let merged = plan.rows.iter().filter(|r| r.merged_handoff()).count();
    if merged > 0 {
        title.push_str(&format!(
            "\n{merged} clean handoffs with commits in the main checkout's history. Type merged in -i to review them first."
        ));
    }
    if opts.archive_output {
        title.push_str(&format!("\nArchive only  ·  {} before compression across selectable trees. Verify gzip copies before removing originals. Worktrees stay in place.",bytes(totals.archive as f64)));
    } else if totals.custom > 0 {
        title.push_str(&format!(
            "\n{} in custom exclusions kept. Preview eligible artifacts with --archive-output.",
            bytes(totals.custom as f64)
        ));
    }
    if opts.output_only {
        title.push_str("\nOutput only. Worktrees stay in place. Excluded output has no rescue.");
    } else if !opts.archive_output && ready + handoff > 0 {
        title.push_str(&format!(
            "\nSelected together, {} to save and up to {} more space after a separate purge.",
            bytes(totals.rescue as f64),
            bytes(totals.later as f64)
        ));
    }
    if plan.incomplete() {
        title.push_str("\nIncomplete scan. Check the reasons below.");
    }
    (counts, title)
}

pub(super) fn report(plan: &Plan, opts: Options, history: bool) -> (Value, Vec<String>, bool) {
    let mut incomplete = plan.incomplete();
    let mut lines = Vec::new();
    let mut projects = Vec::new();
    for repo in &plan.projects {
        let dir = &repo.project.dir;
        let archive_dir = archive::directory(&repo.project)
            .filter(|p| if history {
                !matches!(std::fs::symlink_metadata(p), Err(e) if e.kind()==std::io::ErrorKind::NotFound)
            } else {opts.archive_output})
            .map(|p| p.to_string_lossy().into_owned());
        let mut project = JsonObject::from([
            ("project", dir.to_string_lossy().as_ref().into()),
            ("store_exists", repo.store_exists.into()),
            ("archive_directory", text(&archive_dir)),
            (
                "errors",
                Value::Array(repo.errors.iter().cloned().map(Value::from).collect()),
            ),
        ]);
        if let Some(folder) = &archive_dir {
            lines.push(format!("  Output archives for {dir:?}  ·  {folder:?}"));
            if history {
                match recover::history(Path::new(folder), plan.history_find.as_deref(), &mut lines)
                {
                    Ok((rows, partial)) => {
                        incomplete |= partial;
                        project.set("archives", rows);
                    }
                    Err(_) => {
                        incomplete = true;
                        project.set("archives", Value::Null);
                        lines.push(
                            "  Could not list output archives. Inspect the directory directly."
                                .into(),
                        );
                    }
                }
            }
        }
        projects.push(Value::Object(project));
        for why in &repo.errors {
            lines.push(format!("Check {dir:?}  {why:?}"));
        }
        if !history && repo.errors.is_empty() {
            let status = if repo.listed.is_empty() {
                "no linked worktrees"
            } else if opts.archive_output {
                "private gzip copies, no checkpoint store changes"
            } else if opts.output_only {
                "output only. No store or backup will be created"
            } else if repo.store_exists {
                "existing store"
            } else {
                "no store yet. First apply also saves the main project"
            };
            lines.push(format!("  {dir:?}  ·  {status}"));
        }
    }
    for (path, why) in &plan.unavailable {
        lines.push(format!("Unavailable {path:?}  {why:?}"));
        projects.push(Value::Object(JsonObject::from([
            ("project", path.as_str().into()),
            ("store_exists", Value::Null),
            ("errors", Value::Array(vec![why.as_str().into()])),
        ])));
    }
    let mut rows = Vec::new();
    let mut totals = Totals::default();
    let mut devices = BTreeMap::<u64, Totals>::new();
    for row in &plan.rows {
        let project = &plan.projects[row.project].project;
        let mut o = JsonObject::from([
            ("project", project.dir.to_string_lossy().as_ref().into()),
            ("path", row.path.as_str().into()),
            ("branch", text(&row.branch)),
            ("head", text(&row.head)),
            (
                "reasons",
                Value::Array(
                    row.reasons
                        .iter()
                        .map(|r| {
                            Value::Object(JsonObject::from([
                                ("code", r.code.into()),
                                ("message", r.message.as_str().into()),
                                ("unknown", r.unknown.into()),
                            ]))
                        })
                        .collect(),
                ),
            ),
        ]);
        if let Some(r) = &row.record {
            if history || r.state != registry::STATE_READY {
                lines.push(format!(
                    "\n{}  {:?}  {}  {:?}",
                    r.state,
                    row.path,
                    r.workspace_id,
                    row.saved_at()
                ));
                o.set("workspace_id", r.workspace_id.as_str().into());
                o.set("state", r.state.as_str().into());
                o.set("verification", "not_checked".into());
                if row.ownership != "unknown" && !row.unknown() {
                    recovery(&mut o, &mut lines, project, r, row.checkpoint.as_deref());
                    if history {
                        let store = project.dir.join(DEFAULT_STORE_DIR);
                        if let Some(id) = stale::due_selection(&store, r) {
                            lines.push("  Due for review. Preview this quarantine only".into());
                            command(
                                &mut o,
                                &mut lines,
                                "purge_preview_argv",
                                &[
                                    "ckpt",
                                    "ws",
                                    "reclaim",
                                    "--stale",
                                    "--purge-only",
                                    "--dry-run",
                                    "--pick",
                                    &id,
                                    "--store",
                                    &store.to_string_lossy(),
                                ],
                            );
                        }
                    }
                }
            } else if row.ownership != "unknown" {
                recovery(
                    &mut o,
                    &mut Vec::new(),
                    project,
                    r,
                    row.checkpoint.as_deref(),
                );
            }
        }
        if !history {
            if let Some(f) = &row.facts {
                totals.add(row, f);
                devices.entry(f.device).or_default().add(row, f);
            }
            describe(
                &mut o,
                &mut lines,
                row,
                project,
                opts,
                plan.context.as_ref(),
            );
        }
        for r in &row.reasons {
            if r.code == "cleanup/handoff-required" && row.selection.is_some() {
                continue;
            }
            lines.push(format!("    [{}] {}", r.code, r.message.escape_debug()));
        }
        rows.push(Value::Object(o));
    }
    let mut doc = JsonObject::from([
        ("schema", Value::Int(1)),
        ("action", if history { "history" } else { "plan" }.into()),
        ("inspected_at", stamp(SystemTime::now()).into()),
        ("incomplete", incomplete.into()),
        ("projects", Value::Array(projects)),
        (
            if history { "receipts" } else { "worktrees" },
            Value::Array(rows),
        ),
    ]);
    if history {
        lines.insert(
            0,
            format!("{} workspace records with cleanup history", plan.rows.len()),
        );
    } else {
        doc.set("idle_seconds", number(opts.idle.as_secs()));
        doc.set("output_only", opts.output_only.into());
        doc.set("archive_output", opts.archive_output.into());
        doc.set("sudo_scan", opts.sudo_scan.into());
        doc.set(
            "recommended_count",
            number(plan.rows.iter().filter(|r| r.recommended()).count() as u64),
        );
        doc.set("totals", Value::Object(totals.json()));
        doc.set(
            "filesystems",
            Value::Array(
                devices
                    .into_iter()
                    .map(|(dev, t)| {
                        let mut o = t.json();
                        o.set("device", number(dev));
                        Value::Object(o)
                    })
                    .collect(),
            ),
        );
        let groups = plan.blockers();
        doc.set(
            "blockers",
            Value::Array(
                groups
                    .iter()
                    .map(|(code, count)| {
                        Value::Object(JsonObject::from([
                            ("code", Value::from(*code)),
                            ("trees", number(*count as u64)),
                        ]))
                    })
                    .collect(),
            ),
        );
        let (counts, title) = summary(plan, &totals, opts);
        doc.set("counts", Value::Object(counts));
        lines.insert(0, title);
        if !opts.sudo_scan
            && plan.rows.iter().any(|r| {
                r.reasons
                    .iter()
                    .any(|e| e.code == "stale/process-unreadable")
            })
        {
            lines.push("\nProcess inspection incomplete. See ckpt ws setup-holder-scan --help and --sudo-scan.".into());
        }
        if opts.archive_output {
            lines.push("\nPreview only. Input sizes do not predict savings. Stop writers before archiving. Original paths and modes are recorded in manifest.json.".into());
        } else {
            lines.push("\nPreview only. Estimates exclude hard links and do not deduct new saves. Stop writers and review excluded output before applying.".into());
        }
    }
    (Value::Object(doc), lines, incomplete)
}

fn describe(
    o: &mut JsonObject,
    lines: &mut Vec<String>,
    row: &Row,
    project: &Project,
    opts: Options,
    context: Option<&context::Source>,
) {
    row.signals.json(o);
    let state = row.verdict();
    o.set("verdict", state.into());
    o.set("assessment", row.assessment().into());
    let (kind, input) = report::recommendation(row);
    o.set("recommendation", kind.into());
    o.set("input_bytes", number(input));
    o.set("recommended", row.recommended().into());
    o.set("merged_handoff", row.merged_handoff().into());
    o.set("ownership", row.ownership.into());
    o.set("released", row.released.map_or(Value::Null, Value::from));
    o.set("selection", text(&row.selection));
    o.set(
        "idle_seconds",
        row.idle.map_or(Value::Null, |d| number(d.as_secs())),
    );
    o.set(
        "holders",
        if row.facts.is_some() {
            number(row.held as u64)
        } else {
            Value::Null
        },
    );
    o.set(
        "unreadable_processes",
        row.unreadable.map_or(Value::Null, |n| number(n as u64)),
    );
    if state == "in_progress" {
        return;
    }
    o.set("checkpoint", text(&row.checkpoint));
    o.set("verification", "not_checked".into());
    details(row, lines, opts.output_only || opts.archive_output);
    let Some(f) = &row.facts else {
        o.set("evidence", Value::Null);
        return;
    };
    let mut excluded = Vec::new();
    for ex in &f.excluded {
        excluded.push(Value::Object(JsonObject::from([
            ("path", ex.path.as_str().into()),
            ("source", ex.source.as_str().into()),
            ("files", number(ex.files)),
            ("logical_bytes", number(ex.logical_bytes)),
            ("allocated_bytes", number(ex.allocated_bytes)),
        ])));
    }
    o.set(
        "evidence",
        Value::Object(JsonObject::from([
            ("device", number(f.device)),
            ("allocated_bytes", number(f.allocated_bytes)),
            ("logical_bytes", number(f.logical_bytes)),
            ("shared_bytes_excluded", number(f.shared_bytes)),
            ("output_bytes", number(f.output_bytes)),
            ("storage", storage(f)),
            ("archive_input_bytes", number(row.archive_bytes())),
            (
                "archive_files",
                Value::Array(
                    f.binaries
                        .iter()
                        .map(|b| Value::from(b.path.as_str()))
                        .collect(),
                ),
            ),
            ("rescue_files", number(f.rescue_files)),
            ("rescue_bytes", number(f.rescue_bytes)),
            ("untracked_excluded", number(f.untracked_excluded)),
            ("modified", number(f.modified)),
            ("untracked", number(f.untracked)),
            ("ignored", number(f.ignored)),
            ("staged", f.staged.into()),
            ("operation", text(&f.in_progress)),
            ("nested", f.nested.into()),
            ("tracked_stores", number(f.tracked_stores)),
            ("nested_path", text(&f.nested_path)),
            (
                "merged_into_main_checkout",
                f.merged.map_or(Value::Null, Value::Bool),
            ),
            ("unpushed", f.unpushed.map_or(Value::Null, number)),
            ("has_remote_refs", f.has_remote_refs.into()),
            ("upstream_gone", f.upstream_gone.into()),
            ("excluded", Value::Array(excluded)),
        ])),
    );
    if let Some(id) = &row.selection {
        let dir = project.dir.to_string_lossy();
        let idle = format!("{}s", opts.idle.as_secs());
        let mut args = vec!["ckpt", "cleanup", "apply", id, "--root", &dir, "--yes"];
        if opts.idle != stale::DEFAULT_IDLE {
            args.extend(["--idle", &idle]);
        }
        if row.handoff() {
            args.push("--handoff");
        }
        if let Some(source) = context {
            args.extend(["--context", &source.path]);
        }
        if opts.output_only {
            args.push("--output-only");
        } else if opts.archive_output {
            args.push("--archive-output");
        }
        if opts.sudo_scan {
            args.push("--sudo-scan");
        }
        command(o, lines, "apply_argv", &args);
    }
}

/// The terminal reviewer shows the same evidence as a printed plan, without
/// printing a second, independently actionable apply command.
pub(super) fn details(row: &Row, lines: &mut Vec<String>, output_only: bool) {
    let state = row.verdict();
    let assessment = row.assessment();
    let branch = row
        .branch
        .as_deref()
        .or_else(|| row.head.as_deref().and_then(|id| id.get(..12)))
        .unwrap_or("unknown HEAD");
    lines.push(format!(
        "\n{}  {:?}  {:?}  ·  {}",
        state.replace('_', " "),
        row.path,
        branch,
        assessment.replace('_', " ")
    ));
    row.signals.describe(lines);
    if let Some(saved) = row.checkpoint.as_deref().and_then(|id| id.get(..12)) {
        lines.push(format!(
            "    Last checkpoint {saved}  ·  contents not verified by preview"
        ));
    }
    let Some(f) = &row.facts else {
        return;
    };
    let mut signals = Vec::new();
    if f.merged == Some(true) {
        signals.push("merged into main checkout");
    }
    if f.upstream_gone {
        signals.push("upstream gone");
    }
    if f.staged {
        signals.push("staged changes");
    }
    if let Some(release) = row.released {
        signals.push(release);
    }
    lines.push(format!(
        "    {} allocated  ·  {} output  ·  {} {}  ·  {} holders  ·  {} idle",
        bytes(f.allocated_bytes as f64),
        bytes(f.output_bytes as f64),
        bytes(f.rescue_bytes as f64),
        if output_only { "kept" } else { "to save" },
        row.held,
        row.idle.map_or_else(
            || "unknown".to_string(),
            checkpoint_workspace::activity::age
        )
    ));
    lines.push(format!(
        "    {} edited  ·  {} untracked  ·  {} ignored by Git  ·  {} unpushed{}",
        f.modified,
        f.untracked,
        f.ignored,
        f.unpushed
            .map_or_else(|| "?".to_string(), |n| n.to_string()),
        if signals.is_empty() {
            String::new()
        } else {
            format!("  ·  {}", signals.join(", "))
        }
    ));
    for b in &f.binaries {
        lines.push(format!(
            "    Archive and remove {:?}  ·  {} before compression",
            b.path,
            bytes(b.allocated as f64)
        ));
    }
    if f.tracked_stores > 0 {
        lines.push(format!(
            "    Store layouts matching Git and included as project files  ·  {}",
            f.tracked_stores
        ));
    }
    for ex in &f.excluded {
        lines.push(format!(
            "    Excluded {:?}  {}  ({})",
            ex.path,
            bytes(ex.allocated_bytes as f64),
            ex.source.escape_debug()
        ));
    }
}

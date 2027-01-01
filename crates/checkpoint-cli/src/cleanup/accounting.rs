//! Account storage once per device. The hypothetical batch is deliberately
//! separate from selection and approval. No paths from cached reports are used.
pub(super) mod dedup;
mod retention;

use super::*;
use crate::{emit::bytes, projects};
use checkpoint_fs::{ntfs::same_path, ByteBudget, HandleIdentity, PlatformRootedDir};
use checkpoint_workspace::reclaim;
use std::time::Instant;
use std::{collections::BTreeMap, fs, os::unix::fs::MetadataExt, path::PathBuf};
use view::number;

fn in_quarantine(record: &Record) -> bool {
    matches!(
        record.state.as_str(),
        registry::STATE_QUARANTINED | registry::STATE_HELD
    )
}

fn changed() -> CliError {
    error(
        "cleanup/changed",
        "storage could not be measured consistently",
    )
}

// Stores, quarantine directories and archives aren't live worktree inventories.
// No link traversal or nested mounts. Discard a failed root.
pub(super) fn walk(
    dir: &PlatformRootedDir,
    path: &Path,
    left: &mut u64,
    depth: usize,
) -> Result<u64, CliError> {
    walk_root(dir, path, left, depth, None)
}

fn walk_root(
    dir: &PlatformRootedDir,
    path: &Path,
    left: &mut u64,
    depth: usize,
    mut history: Option<retention::Observer<'_>>,
) -> Result<u64, CliError> {
    if depth > 128 || *left == 0 {
        return Err(changed());
    }
    dir.assert_path_binding(path)?;
    let stamp = || {
        let m = fs::symlink_metadata(path)?;
        Ok::<_, CliError>((m.ctime(), m.ctime_nsec()))
    };
    let before = stamp()?;
    let entries = dir.walk_list(
        &dir.walk_root()?,
        "",
        ByteBudget::custom("storage entries", *left),
    )?;
    *left = left.checked_sub(entries.len() as u64).ok_or_else(changed)?;
    if let Some(observer) = &mut history {
        observer.entries(entries.len() as u64);
    }
    let mut total = 0u64;
    for entry in entries {
        let name = entry.name.to_str().ok_or_else(changed)?;
        let child = path.join(name);
        let m = fs::symlink_metadata(&child)?;
        if m.dev() != dir.identity().device {
            return Err(changed());
        }
        let size = if m.is_dir() {
            let mut held = dir.open_child_root_no_xdev(name)?;
            if let Some(observer) = &mut history {
                observer.receipt(&mut held, name);
            }
            walk(&held, &child, left, depth + 1)?
        } else if m.is_file() && m.nlink() == 1 {
            m.blocks().checked_mul(512).ok_or_else(changed)?
        } else {
            0
        };
        total = total.checked_add(size).ok_or_else(changed)?;
    }
    dir.assert_path_binding(path)?;
    if stamp()? != before {
        return Err(changed());
    }
    Ok(total)
}

#[derive(Default)]
struct Volume {
    path: PathBuf,
    categories: BTreeMap<&'static str, u64>,
    rescue_logical: u64,
    selectable: Estimate,
    batch: Estimate,
}

#[derive(Default)]
struct Estimate {
    output: u64,
    later: u64,
    cost: u64,
    first_save: bool,
}

impl Volume {
    fn estimates(&mut self, proposed: bool) -> impl Iterator<Item = &mut Estimate> {
        std::iter::once(&mut self.selectable).chain(proposed.then_some(&mut self.batch))
    }

    fn render(
        self,
        device: u64,
        lines: &mut Vec<String>,
        dedup: Option<dedup::Payload>,
        budget: Option<u64>,
        incomplete: bool,
    ) -> Value {
        let mut totals = JsonObject::new();
        let mut measured = 0u64;
        let available = fs::symlink_metadata(&self.path)
            .ok()
            .filter(|m| m.is_dir() && m.dev() == device)
            .and_then(|_| checkpoint_fs::available_space(&self.path).ok());
        let free = available.map_or_else(|| "unknown".into(), |n| bytes(n as f64));
        lines.push(format!(
            "Device {device}  ·  {:?}  ·  {free} available",
            self.path
        ));
        for (key, n) in self.categories {
            measured = measured.saturating_add(n);
            totals.set(key, number(n));
            lines.push(format!(
                "  {:>12}  {}",
                bytes(n as f64),
                key.replace('_', " ")
            ));
        }
        lines.push(format!("  Measured {}", bytes(measured as f64)));
        if self.rescue_logical > 0 {
            lines.push(format!(
                "  Recorded rescues {} logical. Shared checkpoint storage counted once.",
                bytes(self.rescue_logical as f64)
            ));
        }
        let mut result = self.selectable.render("All selectable", lines);
        result.set("device", number(device));
        result.set("available_bytes", available.map_or(Value::Null, number));
        result.set("example_path", self.path.to_string_lossy().as_ref().into());
        result.set("allocated_bytes", number(measured));
        result.set("categories", totals.into());
        if let Some(limit) = budget {
            // Partial counts can prove an overage, never that usage is within budget.
            let over = measured.saturating_sub(limit);
            let status = if over > 0 {
                "over"
            } else if incomplete {
                "unknown"
            } else {
                "within"
            };
            lines.push(format!(
                "  {} budget  ·  {status}  ·  {} measured above budget",
                bytes(limit as f64),
                bytes(over as f64)
            ));
            result.set(
                "budget",
                JsonObject::from([
                    ("limit_bytes", number(limit)),
                    ("status", status.into()),
                    ("measured_over_bytes", number(over)),
                ])
                .into(),
            );
        }
        result.set("recorded_rescue_logical_bytes", number(self.rescue_logical));
        let mut batch = self.batch.render("Proposed batch", lines);
        batch.set("dedup", self.batch.payload(dedup, lines).into());
        result.set("batch", batch.into());
        result.into()
    }
}

pub(super) fn signed(n: Option<i64>) -> String {
    n.map_or_else(
        || "unknown".to_owned(),
        |n| {
            format!(
                "{}{}",
                if n < 0 { "-" } else { "+" },
                bytes(n.unsigned_abs() as f64)
            )
        },
    )
}

impl Estimate {
    fn net(&self, cost: u64) -> (Option<i64>, Option<i64>) {
        let net = |gross: u64| i64::try_from(i128::from(gross) - i128::from(cost)).ok();
        (
            net(self.output),
            net(self.output.saturating_add(self.later)),
        )
    }

    fn payload(&self, dedup: Option<dedup::Payload>, lines: &mut Vec<String>) -> JsonObject {
        let Some(payload) = dedup else {
            return JsonObject::from([("status", "unavailable".into())]);
        };
        let repeated = self.cost - payload.distinct;
        let added = payload.distinct - payload.existing;
        let (now, later) = self.net(added);
        if self.cost != 0 || self.later != 0 {
            lines.push(format!(
                "    After deduplication  ·  new content {}  ·  repeated {}  ·  already stored {}",
                bytes(added as f64),
                bytes(repeated as f64),
                bytes(payload.existing as f64)
            ));
            lines.push(format!(
                "    Net now {}  ·  net after purge {} (payload only)",
                signed(now),
                signed(later)
            ));
        }
        JsonObject::from([
            ("status", "complete".into()),
            ("distinct_payload_bytes", number(payload.distinct)),
            ("reused_in_batch_bytes", number(repeated)),
            ("reused_from_store_bytes", number(payload.existing)),
            ("incremental_payload_bytes", number(added)),
            (
                "estimated_net_now_bytes",
                now.map_or(Value::Null, Value::Int),
            ),
            (
                "estimated_net_after_purge_bytes",
                later.map_or(Value::Null, Value::Int),
            ),
        ])
    }

    fn render(&self, label: &str, lines: &mut Vec<String>) -> JsonObject {
        // A full logical copy is a transparent planning assumption. Physical
        // costs depend on deduplication, compression, metadata and sparse files.
        let (now, later) = self.net(self.cost);
        if self.output != 0 || self.later != 0 || self.cost != 0 || self.first_save {
            lines.push(format!(
                "  {label}  ·  rescue {}  ·  net now {}  ·  net after purge {}",
                bytes(self.cost as f64),
                signed(now),
                signed(later)
            ));
            if self.first_save {
                lines.push(
                    "  First project save required. Its extra cost is unknown and excluded.".into(),
                );
            }
        }
        JsonObject::from([
            ("output_bytes", number(self.output)),
            ("after_purge_additional_bytes", number(self.later)),
            ("rescue_cost_logical_bytes", number(self.cost)),
            ("initial_save_unpriced", self.first_save.into()),
            (
                "estimated_net_now_bytes",
                now.map_or(Value::Null, Value::Int),
            ),
            (
                "estimated_net_after_purge_bytes",
                later.map_or(Value::Null, Value::Int),
            ),
        ])
    }
}

#[derive(Default)]
struct Report {
    volumes: BTreeMap<u64, Volume>,
    roots: BTreeSet<(u64, u128)>,
    ancestors: BTreeSet<(u64, u128)>,
    issues: BTreeSet<&'static str>,
    remaining: u64,
    retention: retention::Totals,
    receipt_budget: u64,
    selectable: u64,
    handoffs: u64,
    proposed: u64,
    proposed_handoffs: u64,
}

impl Report {
    fn volume(&mut self, device: u64, path: &Path) -> &mut Volume {
        self.volumes.entry(device).or_insert_with(|| Volume {
            path: path.to_owned(),
            ..Default::default()
        })
    }

    // Count one root once, even if registrations use aliases or an account
    // state directory was put inside a worktree. Withhold ambiguous sums.
    fn add(
        &mut self,
        path: &Path,
        dir: &PlatformRootedDir,
        category: &'static str,
        measured: Option<u64>,
    ) -> Result<(), CliError> {
        dir.assert_path_binding(path)?;
        let id = |d: HandleIdentity| (d.device, d.inode);
        let root = id(dir.identity());
        let parents = dir.ancestor_identities()?.ok_or_else(changed)?;
        if self.roots.contains(&root)
            || self.ancestors.contains(&root)
            || parents.iter().any(|&p| self.roots.contains(&id(p)))
        {
            self.issues.insert("overlapping_roots");
            return Err(changed());
        }
        // Worktree inventory already checked the mount table. Check the
        // remaining roots too, including same-device file bind mounts.
        if category != "worktrees"
            && !checkpoint_fs::mounts::nested_mounts(path)
                .map_err(|_| changed())?
                .is_empty()
        {
            return Err(changed());
        }
        // Commit counts only if the entire root was measured. An invalid
        // receipt still consumes space, even when history cannot list it.
        let mut retention = self.retention;
        let size = match measured {
            Some(n) => n,
            None => walk_root(
                dir,
                path,
                &mut self.remaining,
                0,
                retention.observer(category, &mut self.receipt_budget),
            )?,
        };
        self.roots.insert(root);
        self.ancestors.extend(parents.into_iter().map(id));
        let total = self
            .volume(root.0, path)
            .categories
            .entry(category)
            .or_default();
        *total = total.checked_add(size).ok_or_else(changed)?;
        self.retention = retention;
        Ok(())
    }

    fn private(
        &mut self,
        base: &PlatformRootedDir,
        path: &Path,
        category: &'static str,
    ) -> Result<(), CliError> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(changed)?;
        if base.metadata(name)?.is_some() {
            self.add(
                path,
                &base.open_private_child_root_no_xdev(name)?,
                category,
                None,
            )?;
        }
        Ok(())
    }

    fn store(&mut self, repo: &plan::Repo) -> Result<(HandleIdentity, bool), CliError> {
        let root = &repo.project.dir;
        let main = PlatformRootedDir::open(root)?;
        let path = root.join(DEFAULT_STORE_DIR);
        if !repo.store_exists {
            return Ok((main.identity(), true));
        }
        let dir = main.open_child_root(DEFAULT_STORE_DIR)?;
        self.add(&path, &dir, "checkpoints", None)?;
        let device = dir.identity().device;
        let volume = self.volume(device, &path);
        for q in repo
            .records
            .iter()
            .filter_map(|r| r.reclaim.as_ref())
            .filter(|q| q.rescue_checkpoint.is_some())
        {
            // Rescue objects share checkpoint storage. Logical history is
            // useful context, never another contributor to the total.
            volume.rescue_logical = volume.rescue_logical.saturating_add(q.saved_bytes);
        }
        let first_save = match reclaim::require_project_head(&path) {
            Ok(()) => false,
            Err(err) if err.code == "ws/no-project-head" => true,
            Err(err) => return Err(err.into()),
        };
        Ok((dir.identity(), first_save))
    }

    fn quarantine(&mut self, repo: &plan::Repo, r: &Record) -> Result<(), CliError> {
        Registry::open(repo.project.dir.join(DEFAULT_STORE_DIR)).refuse_unless_ours(r)?;
        let q = r.reclaim.as_ref().ok_or_else(changed)?;
        let parent = Path::new(&r.path)
            .parent()
            .filter(|p| p.is_absolute())
            .ok_or_else(changed)?;
        let path = parent.join(reclaim::TRASH_DIR).join(&q.op);
        if !same_path(&path, Path::new(&q.trash_path)) {
            return Err(changed());
        }
        let dir = PlatformRootedDir::open(parent)?
            .open_private_child_root_no_xdev(reclaim::TRASH_DIR)?
            .open_child_root_no_xdev(&q.op)?;
        let id = dir.identity();
        if q.dir_identity.as_deref() != Some(&format!("{}:{}", id.device, id.inode)) {
            return Err(changed());
        }
        self.add(&path, &dir, "quarantines", None)
    }

    fn tree(
        &mut self,
        r: &Row,
        repo: &plan::Repo,
        store: Option<(HandleIdentity, bool)>,
        proposed: bool,
    ) -> Result<(), CliError> {
        let Some(f) = &r.facts else {
            // Only stable quarantines are counted separately. During an
            // interrupted move we cannot infer where the bytes remain.
            if r.record.as_ref().is_some_and(in_quarantine) {
                return Ok(());
            }
            return Err(changed());
        };
        let path = Path::new(&r.path);
        let dir = PlatformRootedDir::open(path)?;
        let id = dir.identity();
        if id.device != f.device || id.inode != u128::from(f.inode) {
            return Err(changed());
        }
        self.add(path, &dir, "worktrees", Some(f.allocated_bytes))?;
        if f.nested {
            self.issues.insert("nested_content");
        }
        if r.selection.is_some() {
            let (dest, first) = store.ok_or_else(changed)?;
            let src = self.volume(f.device, path);
            for estimate in src.estimates(proposed) {
                estimate.output = estimate.output.saturating_add(f.output_bytes);
                estimate.later = estimate
                    .later
                    .saturating_add(f.allocated_bytes.saturating_sub(f.output_bytes));
            }
            let sink = self.volume(dest.device, &repo.project.dir);
            for estimate in sink.estimates(proposed) {
                estimate.cost = estimate.cost.saturating_add(f.rescue_bytes);
                estimate.first_save |= first;
            }
            self.proposed += u64::from(proposed);
            self.proposed_handoffs += u64::from(proposed && r.handoff());
            self.selectable += 1;
            self.handoffs += u64::from(r.handoff());
        }
        Ok(())
    }
}

pub(super) fn run(p: &ParsedArgs, out: &mut impl Write) -> Result<i32, CliError> {
    let budget = p
        .flag("budget")
        .map(|raw| {
            raw.parse::<u64>()
                .ok()
                .filter(|&n| {
                    (1..=i64::MAX as u64).contains(&n) && raw.bytes().all(|b| b.is_ascii_digit())
                })
                .ok_or_else(|| {
                    error(
                        "cli/usage",
                        "--budget needs a positive number of bytes per device",
                    )
                })
        })
        .transpose()?;
    let opts = Options {
        idle: stale::parse_age(p.flag("idle").unwrap_or("24h"))
            .ok_or_else(|| error("cli/usage", "use --idle with a duration such as 24h"))?,
        sudo_scan: crate::ws_sudo_scan::sudo_scan_requested(p.flag_bool("sudo-scan"))?,
        handoff: false,
        output_only: false,
        archive_output: false,
        recommend: false,
    };
    let missing = || {
        error(
            "cleanup/no-projects",
            "first register a project with ckpt projects add <path>",
        )
    };
    let start = Instant::now();
    let mut progress = Plan::preview_progress(p);
    let stage = |description: &str| {
        if Plan::terminal_preview(p) {
            let _ = writeln!(std::io::stderr(), "{description}...");
        }
    };
    let state = projects::state_dir()
        .filter(|dir| dir.is_dir())
        .ok_or_else(missing)?;
    let base = projects::open(&state)?;
    let key = projects::catalog_key(&base)?;
    let roots = projects::registered_roots()?;
    if roots.is_empty() {
        return Err(missing());
    }
    let mut discovered = start;
    let plan = Plan::scan_roots(roots, opts, false, None, |done, total| {
        if done == 0 {
            discovered = Instant::now();
        }
        progress(done, total)
    })?;
    let inspected = Instant::now();
    stage("Measuring storage and retained history");
    let mut report = Report {
        remaining: 2_000_000,
        receipt_budget: retention::RECEIPT_BUDGET,
        ..Default::default()
    };
    if plan.incomplete() {
        report.issues.insert("cleanup_plan");
    }
    if !plan.unavailable.is_empty() {
        report.issues.insert("archives");
    }
    let mut stores = Vec::new();
    for repo in &plan.projects {
        let store = report.store(repo).ok();
        if store.is_none() {
            report.issues.insert("checkpoints");
        }
        stores.push(store);
        for record in &repo.records {
            if in_quarantine(record) && report.quarantine(repo, record).is_err() {
                report.issues.insert("quarantines");
            }
        }
        if archive::directory(&repo.project)
            .is_none_or(|path| report.private(&base, &path, "archives").is_err())
        {
            report.issues.insert("archives");
        }
    }
    if report
        .private(&base, &state.join("actions"), "action_history")
        .is_err()
    {
        report.issues.insert("action_history");
    }
    let batch = batch::indices(&plan).collect::<BTreeSet<_>>();
    for (i, r) in plan.rows.iter().enumerate() {
        if report
            .tree(
                r,
                &plan.projects[r.project],
                stores[r.project],
                batch.contains(&i),
            )
            .is_err()
        {
            report.issues.insert("worktrees");
        }
    }
    let measured = Instant::now();
    stage("Checking shared rescue payloads");
    let mut payloads = if report.proposed == batch.len() as u64 {
        dedup::measure(&plan, &batch, &stores).ok()
    } else {
        None
    };
    if payloads.is_none() {
        report.issues.insert("batch_dedup");
    }
    let priced = Instant::now();
    stage("Inspecting registered build targets");
    let builds = builds::live(opts)?;
    if builds.get("incomplete") == Some(&true.into()) {
        report.issues.insert("build_scan");
    }
    if let Some(targets) = builds.get("targets").and_then(Value::as_array) {
        for item in targets.iter().filter_map(Value::as_object) {
            let path = Path::new(report::field(item, "path"));
            let mut add = || {
                report.add(
                    path,
                    &PlatformRootedDir::open(path)?,
                    "external_builds",
                    Some(report::count(item, "allocated_bytes")),
                )
            };
            if add().is_err() {
                report.issues.insert("external_builds");
            }
        }
    }
    let built = Instant::now();
    plan.check_ownership_key()?;
    base.assert_path_binding(&state)?;
    if projects::catalog_key(&base)? != key {
        return Err(changed());
    }
    let finished = Instant::now();
    let mut lines = vec![format!(
        "Storage across registered projects and account history  ·  {} selectable worktrees, {} require handoff",
        report.selectable,report.handoffs
    )];
    lines.push(format!(
        "Proposed batch of {} worktrees  ·  {} require handoff",
        report.proposed, report.proposed_handoffs
    ));
    let retention = report
        .retention
        .render(&report.volumes, &mut report.issues, &mut lines);
    let incomplete = !report.issues.is_empty();
    if incomplete {
        lines.push(format!(
            "INCOMPLETE  ·  measured sources only  ·  {:?}",
            report.issues
        ));
    }
    let volumes = report
        .volumes
        .into_iter()
        .map(|(dev, v)| {
            let payload = payloads
                .as_mut()
                .map(|m| m.remove(&dev).unwrap_or_default());
            v.render(dev, &mut lines, payload, budget, incomplete)
        })
        .collect();
    lines.push("The batch is a subset of all selectable trees. No deletion approved.".into());
    if payloads.is_none() {
        lines.push("Batch deduplication unavailable. Use the full-copy estimates.".into());
    }
    lines.push("Plan for full rescue copies. Deduplicated estimates count payload only. Metadata, compression and other writes can change savings.".into());
    let mut timings = JsonObject::new();
    let mut times = Vec::new();
    for (key, from, to) in [
        ("discovery", start, discovered),
        ("worktrees", discovered, inspected),
        ("storage", inspected, measured),
        ("batch_dedup", measured, priced),
        ("external_builds", priced, built),
        ("recheck", built, finished),
        ("total", start, finished),
    ] {
        let ms = (to - from).as_millis();
        timings.set(key, number(ms as u64));
        times.push(format!("{} {ms} ms", key.replace('_', " ")));
    }
    lines.push(format!("Scan timings  ·  {}", times.join("  ·  ")));
    let doc = JsonObject::from([
        ("schema", 1.into()),
        ("action", "space".into()),
        ("idle_seconds", number(opts.idle.as_secs())),
        ("selectable", number(report.selectable)),
        ("handoff_required", number(report.handoffs)),
        (
            "batch",
            JsonObject::from([
                ("count", number(report.proposed)),
                ("handoff_required", number(report.proposed_handoffs)),
            ])
            .into(),
        ),
        ("filesystems", Value::Array(volumes)),
        ("retention", retention),
        ("timings_ms", timings.into()),
        ("incomplete", incomplete.into()),
        (
            "issues",
            Value::Array(report.issues.into_iter().map(Value::from).collect()),
        ),
    ]);
    emit(p, &doc.into(), &lines, out)?;
    Ok(if incomplete { 3 } else { 0 })
}

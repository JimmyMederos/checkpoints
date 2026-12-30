//! A private, disposable summary for an account's registered projects.
//! The interactive reviewer, policy command and executor never read it.
use super::*;
use crate::projects;
use checkpoint_format::{canonical_bytes, parse_iso_ms_utc, parse_json_bytes, sha256_hex};
use checkpoint_fs::{ByteBudget, PlatformRootedDir, PublishOptions};

mod refresh;
pub(super) use refresh::{recommendation, Refresh};

const FILE: &str = "cleanup.json";
const MAX: ByteBudget = ByteBudget::custom("cleanup report", 16 << 20);
const MAX_REUSE: Duration = Duration::from_secs(2 * 3600);
const STALE: Duration = Duration::from_secs(75 * 60);

pub(super) fn field<'a>(obj: &'a JsonObject, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or_default()
}
pub(super) fn count(obj: &JsonObject, key: &str) -> u64 {
    obj.get(key)
        .and_then(Value::as_int)
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default()
}
fn observed(row: &JsonObject) -> Option<SystemTime> {
    let ms = parse_iso_ms_utc(field(row, "observed_at"))?;
    UNIX_EPOCH.checked_add(Duration::from_millis(ms.try_into().ok()?))
}

fn missing() -> CliError {
    error("cleanup/no-report", "no matching cleanup report. Register projects with ckpt projects add <path>, then run ckpt cleanup scan")
}

fn load(root: &PlatformRootedDir, catalog: &str) -> Result<Option<JsonObject>, CliError> {
    let Some(bytes) = root.read_file_bounded(FILE, MAX)? else {
        return Ok(None);
    };
    let valid = || {
        let mut saved = parse_json_bytes(&bytes).ok()?.into_object()?;
        let expected = saved.remove("checksum")?;
        let computed = sha256_hex(&canonical_bytes(&saved.clone().into()).ok()?);
        if expected.as_str()? != computed
            || saved.remove("catalog")?.as_str()? != catalog
            || saved.get("schema")?.as_int()? != 1
        {
            return None;
        }
        Some(saved)
    };
    Ok(valid())
}

pub(super) fn run(parsed: &ParsedArgs, out: &mut impl Write, scan: bool) -> Result<i32, CliError> {
    let opts = Options {
        idle: stale::parse_age(parsed.flag("idle").unwrap_or("24h"))
            .ok_or_else(|| error("cli/usage", "use --idle with a duration such as 24h"))?,
        sudo_scan: scan && crate::ws_sudo_scan::sudo_scan_requested(parsed.flag_bool("sudo-scan"))?,
        handoff: false,
        output_only: false,
        archive_output: false,
        recommend: false,
    };
    let path = projects::state_dir()
        .filter(|p| p.is_dir())
        .ok_or_else(missing)?;
    let root = projects::open(&path)?;
    let catalog = projects::catalog_key(&root)?;
    if !scan {
        let report = load(&root, &catalog)?.ok_or_else(missing)?;
        return render(parsed, out, report, "status");
    }
    if root
        .metadata(FILE)?
        .is_some_and(|m| m.kind != checkpoint_fs::EntryKind::File)
    {
        return Err(error(
            "cleanup/report-path",
            "expected a regular file for the cleanup report",
        ));
    }
    // waits: scheduled and manual scans share a nonblocking Linux lock.
    // The catalog is atomically replaced, so verify it again at publication.
    let lock = root
        .open_regular_file(projects::FILE)?
        .ok_or_else(missing)?;
    lock.try_lock()
        .map_err(|_| error("cleanup/busy", "a cleanup scan is already running"))?;
    let started = SystemTime::now();
    let previous = if parsed.flag_bool("fresh") {
        None
    } else {
        load(&root, &catalog)?
    };
    let roots = projects::registered_roots()?;
    if roots.is_empty() {
        return Err(missing());
    }
    let mut refresh = Refresh::new(previous, opts);
    let plan = Plan::scan_roots(roots, opts, false, Some(&mut refresh), |_, _| Ok(()))?;
    // A custom XDG base must not turn even a report refresh into a
    // worktree write. Git already resolved the checkout names for us.
    let state = checkpoint_fs::ntfs::real_path(&path)?;
    if plan.projects.iter().any(|repo| {
        checkpoint_fs::ntfs::path_within(&state, &repo.project.dir)
            || repo
                .listed
                .iter()
                .filter_map(|t| t.path.as_deref())
                .any(|p| checkpoint_fs::ntfs::path_within(&state, p))
    }) {
        return Err(error(
            "cleanup/report-path",
            "choose an XDG_STATE_HOME outside registered projects and worktrees",
        ));
    }
    let mut report = refresh.finish(&plan, started, opts);
    builds::snapshot(&mut report, opts)?;
    review::enrich(&mut report, &plan);
    plan.check_ownership_key()?;
    report.set("finished_at", stamp(SystemTime::now()).into());
    let mut saved = report.clone();
    saved.set("catalog", catalog.as_str().into());
    let digest = sha256_hex(&canonical_bytes(&saved.clone().into())?);
    saved.set("checksum", digest.into());
    let bytes = canonical_bytes(&saved.into())?;
    if bytes.len() as u64 > MAX.bytes {
        return Err(error(
            "cleanup/too-large",
            "report exceeds 16 MiB. Previous report retained",
        ));
    }
    root.assert_path_binding(&path)?;
    if projects::catalog_key(&root)? != catalog {
        return Err(error(
            "cleanup/changed",
            "registered projects changed. Run ckpt cleanup scan again",
        ));
    }
    root.durable_write_with_mode(FILE, &bytes, 0o600, PublishOptions::DURABLE)?;
    render(parsed, out, report, "scan")
}

fn render(
    parsed: &ParsedArgs,
    out: &mut impl Write,
    mut doc: JsonObject,
    action: &str,
) -> Result<i32, CliError> {
    use crate::emit::bytes;
    use checkpoint_workspace::activity::age;
    builds::validate_snapshot(&mut doc)?;
    let summary = review::summarize(&mut doc);
    let rows = doc
        .get("worktrees")
        .and_then(Value::as_array)
        .ok_or_else(missing)?;
    let projects = doc
        .get("projects")
        .and_then(Value::as_array)
        .ok_or_else(missing)?;
    let finished = field(&doc, "finished_at");
    let now = SystemTime::now();
    let elapsed = parse_iso_ms_utc(finished)
        .and_then(|t| UNIX_EPOCH.checked_add(Duration::from_millis(t.try_into().ok()?)))
        .and_then(|at| now.duration_since(at).ok());
    let installed = timer::installed();
    let mut stale = elapsed.is_none_or(|d| d >= STALE);
    let incomplete = doc
        .get("incomplete")
        .and_then(Value::as_bool)
        .ok_or_else(missing)?;
    let mut totals = JsonObject::new();
    let when = elapsed.map_or_else(|| "check clock".to_string(), |d| format!("{} ago", age(d)));
    let timer = if installed {
        "installed"
    } else {
        "absent or edited"
    };
    let mut lines = vec![
        format!("Cleanup inventory  ·  updated {when}  ·  timer files {timer}"),
        format!(
            "{} project{}  ·  {} worktrees  ·  minimum idle {}",
            projects.len(),
            if projects.len() == 1 { "" } else { "s" },
            rows.len(),
            age(Duration::from_secs(count(&doc, "idle_seconds")))
        ),
    ];
    let mut items = Vec::new();
    for item in rows {
        let row = item.as_object().ok_or_else(missing)?;
        if observed(row)
            .and_then(|at| now.duration_since(at).ok())
            .is_none_or(|d| d >= MAX_REUSE)
        {
            stale = true;
        }
        items.push(row);
    }
    let measured = items
        .iter()
        .filter_map(|r| r.get("allocated_bytes")?.as_int())
        .count();
    let allocated = items.iter().fold(0u64, |n, row| {
        n.saturating_add(count(row, "allocated_bytes"))
    });
    totals.set("allocated_bytes", view::number(allocated));
    totals.set("measured", view::number(measured as u64));
    lines.push(format!(
        "{} allocated across {measured} measured  ·  {} inspected  ·  {} reused",
        bytes(allocated as f64),
        count(&doc, "inspected"),
        count(&doc, "reused")
    ));
    if stale {
        lines.push("STALE  ·  run ckpt cleanup scan --fresh before relying on estimates.".into());
    }
    if incomplete {
        lines.push("INCOMPLETE  ·  unresolved entries are excluded from recommendations.".into());
    }
    for project in projects {
        let p = project.as_object().ok_or_else(missing)?;
        for why in p
            .get("errors")
            .and_then(Value::as_array)
            .ok_or_else(missing)?
        {
            lines.push(format!(
                "  {:?}  {:?}",
                field(p, "path"),
                why.as_str().unwrap_or_default()
            ));
        }
    }
    lines.push(String::new());
    for (value, label, key) in [
        ("output", "Detected output", "output_bytes"),
        ("archive", "Archive input", "archive_input_bytes"),
        (
            "quarantine",
            "After quarantine and purge",
            "after_purge_bytes",
        ),
    ] {
        let (n, total) = items
            .iter()
            .filter(|r| field(r, "recommendation") == value)
            .fold((0u64, 0u64), |(n, sum), r| {
                (n + 1, sum.saturating_add(count(r, "input_bytes")))
            });
        totals.set(key, view::number(total));
        totals.set(format!("{value}_count"), view::number(n));
        lines.push(format!(
            "{label:<28} {:>10}   {n:>4} trees",
            bytes(total as f64)
        ));
    }
    lines.push("Gross estimates only. Compression and rescue storage affect net savings.".into());
    lines.push(String::new());
    let mut groups = Vec::new();
    for (key, label) in [
        ("handoff_required", "need handoff"),
        ("candidate", "released"),
        ("active", "active"),
        ("local_changes", "with local work"),
        ("unpushed", "unpushed"),
        ("cannot_tell", "unknown"),
        ("keep", "blocked"),
    ] {
        let n = items
            .iter()
            .filter(|r| match key {
                "active" => field(r, "assessment") == "active",
                "local_changes" => r.get(key) == Some(&Value::Bool(true)),
                "unpushed" => count(r, key) > 0,
                _ => field(r, "verdict") == key,
            })
            .count();
        totals.set(key, view::number(n as u64));
        if n > 0 {
            groups.push(format!("{n} {label}"));
        }
    }
    for group in groups.chunks(3) {
        lines.push(group.join("  ·  "));
    }
    lines.extend(summary);
    if let Some(section) = doc.get("builds").and_then(Value::as_object) {
        if !groups.is_empty() {
            lines.push(String::new());
        }
        builds::dashboard(section, &mut lines, false);
    }
    let ranked = items.iter().filter(|r| count(r, "input_bytes") > 0).count();
    if ranked > 0 {
        lines.push(format!(
            "\nLargest review options by input size  ·  showing {} of {ranked}",
            ranked.min(10)
        ));
    }
    for r in items
        .iter()
        .filter(|r| count(r, "input_bytes") > 0)
        .take(10)
    {
        let suffix = if field(r, "verdict") == "handoff_required" {
            "handoff"
        } else {
            "released"
        };
        let kind = match field(r, "recommendation") {
            "output" => "output",
            "archive" => "archive",
            "quarantine" => "quarantine",
            _ => return Err(missing()),
        };
        lines.push(format!(
            "  {:>10}  {kind:<10}  {suffix:<8}  {:?}",
            bytes(count(r, "input_bytes") as f64),
            field(r, "path")
        ));
    }
    let sum = |key: &str| {
        projects.iter().try_fold(0i64, |n, p| {
            n.checked_add(p.as_object()?.get(key)?.as_int()?)
        })
    };
    match (sum("history_records"), sum("archive_receipts")) {
        (Some(records), Some(archives)) => {
            lines.push(format!("\nRecovery  ·  {records} history records  ·  {archives} archive receipts  ·  ckpt cleanup history"));
        }
        _ => lines.push("\nRecovery counts unavailable. Inspect with ckpt cleanup history.".into()),
    }
    lines.push("Review live with ckpt cleanup -i. To keep the worktree, add".into());
    lines.push("--archive-output for a verified copy or --output-only for deletion.".into());
    doc.set("action", action.into());
    doc.set(
        "age_seconds",
        elapsed.map_or(Value::Null, |d| view::number(d.as_secs())),
    );
    doc.set("stale", stale.into());
    doc.set("timer_installed", installed.into());
    doc.set("totals", totals.into());
    emit(parsed, &doc.into(), &lines, out)?;
    Ok(if incomplete || stale { 3 } else { 0 })
}

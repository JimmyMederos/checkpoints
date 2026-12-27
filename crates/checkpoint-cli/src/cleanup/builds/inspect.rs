//! Ownership, Cargo evidence and live activity are independent. No row
//! carries a selection id, an apply command or an estimate of free space.
use super::*;
use crate::emit::bytes;
use checkpoint_fs::EntryKind;
use checkpoint_workspace::activity;
use std::collections::BTreeMap;

struct Target<'a> {
    project: &'a str,
    path: String,
    claim: Option<&'a Claim>,
    cargo: bool,
    size: measure::Size,
    identity: String,
}

fn message(e: CliError) -> String {
    e.checkpoint()
        .map(|c| c.message.clone())
        .unwrap_or_else(|| format!("{e:?}"))
}

fn problem(errors: &mut Vec<Value>, path: &str, reason: &str) {
    errors.push(JsonObject::from([("path", path.into()), ("reason", reason.into())]).into());
}

fn collect<'a>(
    root: &'a Root,
    state: &'a Catalog,
    targets: &mut Vec<Target<'a>>,
    errors: &mut Vec<Value>,
) -> Result<(), CliError> {
    let dir = root.open()?;
    let parent = Path::new(&root.path);
    let mut claims: BTreeMap<_, _> = state
        .claims
        .iter()
        .filter(|c| Path::new(&c.path).parent() == Some(parent))
        .map(|c| (c.path.as_str(), c))
        .collect();
    let entries = dir.walk_list(
        &dir.walk_root()?,
        "",
        checkpoint_fs::ByteBudget::custom("build parent entries", 65536),
    )?;
    for entry in entries {
        let Some(name) = entry.name.to_str() else {
            problem(errors, &root.path, "non-UTF-8 child");
            continue;
        };
        if entry.kind != EntryKind::Dir
            && !(entry.kind == EntryKind::Unknown
                && dir
                    .metadata(name)?
                    .is_some_and(|m| m.kind == EntryKind::Dir))
        {
            continue;
        }
        let path = parent.join(name);
        let text = path.to_str().expect("UTF-8 parent and name");
        let claim = claims.remove(text);
        let inspect = || -> Result<Option<Target<'a>>, CliError> {
            let child = dir.open_child_root_no_xdev(name)?;
            let cargo = measure::cargo(&child)?;
            if !cargo && claim.is_none() {
                return Ok(None);
            }
            if projects::state_dir().is_some_and(|d| d.starts_with(&path)) {
                return Err(error(
                    "builds/state",
                    "private account state is inside this directory",
                ));
            }
            let identity = identity(text)?;
            if claim.is_some_and(|c| c.identity != identity) {
                return Err(error(
                    "builds/changed",
                    "target was replaced after the claim",
                ));
            }
            let mut size = measure::Size::default();
            size.walk(&child, &path, 0)?;
            Ok(Some(Target {
                path: text.into(),
                project: &root.project,
                claim,
                cargo,
                size,
                identity,
            }))
        };
        match inspect() {
            Ok(Some(t)) => targets.push(t),
            Ok(None) => {}
            Err(e) => problem(errors, text, &message(e)),
        }
    }
    for (path, c) in claims {
        if c.released.is_none()
            || !matches!(fs::symlink_metadata(path),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
        {
            problem(
                errors,
                path,
                "claimed target is missing or no longer a directory",
            );
        }
    }
    dir.assert_path_binding(parent)?;
    Ok(())
}

fn elapsed(ns: i128, now: SystemTime) -> Option<Duration> {
    now.duration_since(UNIX_EPOCH.checked_add(Duration::from_nanos(ns.try_into().ok()?))?)
        .ok()
}

fn classify(
    t: &Target<'_>,
    idle: Duration,
    holders: usize,
    known: bool,
    now: SystemTime,
) -> (&'static str, &'static str) {
    if holders > 0 {
        return ("in_use", "open by a process");
    }
    if t.claim.is_some_and(|c| c.released.is_none()) {
        return ("in_use", "agent claim is active");
    }
    let Some(age) = elapsed(t.size.latest_ns, now) else {
        return ("unknown", "clock or file time is inconsistent");
    };
    if age < idle {
        return ("recent", "recent filesystem changes");
    }
    if !known {
        return ("unknown", "incomplete process inspection");
    }
    if !t.cargo {
        return ("preserve", "Cargo signature missing");
    }
    if t.size.mixed {
        return ("preserve", "unexpected top-level contents");
    }
    let Some(release) = t.claim.and_then(|c| c.released) else {
        return ("needs_owner", "no recorded handoff");
    };
    if t.claim.is_some_and(|c| c.review_only) {
        return (
            "needs_owner",
            "automatic reservation covered pre-existing output without a handoff",
        );
    }
    let ns = i128::from(release);
    if t.size.latest_ns > ns {
        return ("preserve", "changed since agent release");
    }
    match elapsed(ns, now) {
        Some(age) if age >= idle => (
            "review_released",
            "idle after release, verify contents and rebuild cost",
        ),
        Some(_) => ("recent", "recent agent release"),
        None => ("unknown", "release is in the future"),
    }
}

fn row(
    state: &Catalog,
    t: &Target<'_>,
    idle: Duration,
    mut held: usize,
    pending: &activity::Activity,
    sudo: bool,
) -> JsonObject {
    let path = Path::new(&t.path);
    let now = SystemTime::now();
    let mut known = pending.process_scan && pending.unreadable_processes.is_empty();
    if sudo && !known && classify(t, idle, held, false, now).0 == "unknown" {
        let mut retry = pending.clone();
        let result = activity::rescan_with_sudo(path, &mut retry);
        held += retry.holders.len();
        known = result.is_ok() && retry.process_scan && retry.unreadable_processes.is_empty();
    }
    let owner = match t.claim {
        None => "unclaimed",
        Some(c) => match (c.checkout_id.as_deref(), identity(&c.checkout)) {
            (Some(expected), Ok(current)) if current == expected => "verified",
            (Some(_), Ok(_)) => "replaced",
            (_, Err(_)) => "unavailable",
            (None, Ok(_)) => "unverified",
        },
    };
    let (verdict, reason) = if identity(&t.path).is_ok_and(|id| id == t.identity) {
        let check = classify(t, idle, held, known, now);
        if t.claim.is_some_and(|c| state.active_for(c)) {
            ("in_use", "build or checkout has an active owner")
        } else if check.0 == "review_released" && owner != "verified" {
            ("needs_owner", "original checkout unavailable or changed")
        } else {
            check
        }
    } else {
        ("unknown", "target changed during inspection")
    };
    JsonObject::from([
        ("path", t.path.as_str().into()),
        ("project", t.project.into()),
        (
            "agent",
            t.claim.map_or(Value::Null, |c| c.agent.as_str().into()),
        ),
        (
            "checkout",
            t.claim.map_or(Value::Null, |c| c.checkout.as_str().into()),
        ),
        (
            "claimed_at",
            t.claim.map_or(Value::Null, |c| c.started.as_str().into()),
        ),
        (
            "released_at",
            t.claim.map_or(Value::Null, Claim::released_at),
        ),
        ("cargo_marker", t.cargo.into()),
        ("checkout_status", owner.into()),
        (
            "target_source",
            t.claim.map_or(Value::Null, |c| c.source.as_str().into()),
        ),
        ("review_only", t.claim.is_some_and(|c| c.review_only).into()),
        ("allocated_bytes", view::number(t.size.allocated)),
        ("hardlinked_bytes", view::number(t.size.linked)),
        (
            "idle_seconds",
            elapsed(t.size.latest_ns, now).map_or(Value::Null, |d| view::number(d.as_secs())),
        ),
        ("holders", view::number(held as u64)),
        ("process_scan_complete", known.into()),
        ("verdict", verdict.into()),
        ("reason", reason.into()),
    ])
}

pub(super) fn scan(state: &Catalog, idle: Duration, sudo: bool) -> Result<JsonObject, CliError> {
    let mut errors = Vec::new();
    let mut targets = Vec::new();
    let started = stamp(SystemTime::now());
    for r in &state.roots {
        let base = targets.len();
        if let Err(e) = collect(r, state, &mut targets, &mut errors) {
            targets.truncate(base);
            problem(&mut errors, &r.path, &message(e));
        }
    }
    targets.sort_by_key(|t| std::cmp::Reverse(t.size.allocated));
    let (counts, pending) =
        activity::inventory_processes(targets.iter().map(|t| Path::new(&t.path)));
    let mut rows = Vec::new();
    let mut incomplete = !errors.is_empty();
    let mut allocated = 0u64;
    let mut review = 0u64;
    let mut verdicts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for t in &targets {
        let item = row(state, t, idle, counts[Path::new(&t.path)], &pending, sudo);
        let verdict = item
            .get("verdict")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        incomplete |= verdict == "unknown";
        if verdict == "review_released" {
            review = review.saturating_add(t.size.allocated)
        }
        let group = verdicts.entry(verdict.to_owned()).or_default();
        group.0 += 1;
        group.1 = group.1.saturating_add(t.size.allocated);
        allocated = allocated.saturating_add(t.size.allocated);
        rows.push(item.into());
    }
    if state.key()? != Catalog::read()?.key()? {
        return Ok(changed());
    }
    let mut groups = JsonObject::new();
    for (name, (n, allocated)) in verdicts {
        groups.set(
            name,
            JsonObject::from([
                ("count", view::number(n)),
                ("allocated_bytes", view::number(allocated)),
            ])
            .into(),
        );
    }
    Ok(JsonObject::from([
        ("schema", 1.into()),
        ("groups", groups.into()),
        ("inspected_at", started.into()),
        ("idle_seconds", view::number(idle.as_secs())),
        ("incomplete", incomplete.into()),
        ("parents", view::number(state.roots.len() as u64)),
        ("allocated_bytes", view::number(allocated)),
        ("review_bytes", view::number(review)),
        ("targets", Value::Array(rows)),
        ("errors", Value::Array(errors)),
    ]))
}

fn changed() -> JsonObject {
    JsonObject::from([
        ("schema", 1.into()),
        ("incomplete", true.into()),
        ("stale", true.into()),
        ("targets", Value::Array(Vec::new())),
        (
            "errors",
            Value::Array(vec![JsonObject::from([
                ("path", "builds".into()),
                (
                    "reason",
                    "registrations or claims changed, run ckpt cleanup scan".into(),
                ),
            ])
            .into()]),
        ),
    ])
}

pub(super) fn incomplete(doc: &JsonObject) -> bool {
    doc.get("incomplete") == Some(&Value::Bool(true))
}

pub(in crate::cleanup) fn snapshot(doc: &mut JsonObject, opts: Options) -> Result<(), CliError> {
    let state = Catalog::read()?;
    if !state.roots.is_empty() {
        let section = scan(&state, opts.idle, opts.sudo_scan)?;
        doc.set("build_key", state.key()?.into());
        doc.set("builds", section.into());
    }
    Ok(())
}

// A claim can change while the worktree report remains useful. Withhold
// stale build observations without discarding unrelated worktrees.
pub(in crate::cleanup) fn validate_snapshot(doc: &mut JsonObject) -> Result<(), CliError> {
    let state = Catalog::read()?;
    let (owners, generation) = state.ownership()?;
    let old = doc.remove("ownership_key");
    if old.as_ref().and_then(Value::as_str).unwrap_or_default() != generation {
        doc.set("ownership_changed", true.into());
        doc.set("incomplete", true.into());
        // Status must not touch the checkouts. A matching identity also
        // withdraws an old path after git worktree move. A release without
        // a current holder can't reconstruct which rows have changed.
        if let Some(Value::Array(mut rows)) = doc.remove("worktrees") {
            rows.retain(|value| {
                let Some(row) = value.as_object() else {
                    return false;
                };
                let path = row.get("path").and_then(Value::as_str);
                let id = row.get("checkout_id").and_then(Value::as_str);
                !owners.is_empty()
                    && id.is_some()
                    && !owners.iter().any(|o| {
                        path == Some(&o.checkout)
                            || o.identity.as_deref() == id
                            || o.legacy_project.as_deref().is_some_and(|p| {
                                Some(p) == row.get("project").and_then(Value::as_str)
                            })
                    })
            });
            doc.set("worktrees", Value::Array(rows));
        }
    }
    // Always read active sessions from the account record. Task text,
    // session IDs and claim IDs never go in saved reports.
    let sessions = state
        .sessions
        .iter()
        .filter(|s| s.is_active())
        .map(|s| s.summary())
        .collect();
    doc.set("sessions", Value::Array(sessions));
    let key = doc.remove("build_key");
    if (!state.roots.is_empty() || key.is_some())
        && key.as_ref().and_then(Value::as_str) != Some(state.key()?.as_str())
    {
        doc.set("builds", changed().into());
    }
    if doc
        .get("builds")
        .and_then(Value::as_object)
        .is_some_and(incomplete)
    {
        doc.set("incomplete", true.into());
    }
    Ok(())
}

pub(in crate::cleanup) fn dashboard(doc: &JsonObject, lines: &mut Vec<String>, all: bool) {
    let rows = doc
        .get("targets")
        .and_then(Value::as_array)
        .unwrap_or_default();
    let number = |o: &JsonObject, k: &str| {
        o.get(k)
            .and_then(Value::as_int)
            .map(|v| bytes(v as f64))
            .unwrap_or_else(|| "unknown".to_string())
    };
    if incomplete(doc) {
        lines.push("External build scan incomplete. Unknown targets need inspection.".into());
    }
    let unit = if rows.len() == 1 {
        "directory"
    } else {
        "directories"
    };
    lines.push(format!(
        "External builds  ·  {} {unit}  ·  {} allocated  ·  {} released for review",
        rows.len(),
        number(doc, "allocated_bytes"),
        number(doc, "review_bytes")
    ));
    let limit = if all { rows.len() } else { rows.len().min(5) };
    for t in rows.iter().take(limit).filter_map(Value::as_object) {
        let text = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or("-");
        let label = match text("verdict") {
            "review_released" => "review",
            "needs_owner" => "check owner",
            "preserve" => "keep",
            "recent" => "recent",
            "in_use" => "in use",
            _ => "unknown",
        };
        let agent = t
            .get("agent")
            .and_then(Value::as_str)
            .map_or_else(|| "unclaimed".to_string(), |name| format!("{name:?}"));
        lines.push(format!(
            "  {:>10}  {label:<11}  {agent}  {:?}",
            number(t, "allocated_bytes"),
            text("path")
        ));
        if all {
            lines.push(format!(
                "              {:?}  ·  {}",
                text("project"),
                text("reason")
            ));
        }
    }
    if rows.len() > limit {
        lines.push(format!("  Showing the {limit} largest external builds."));
    }
    for e in doc
        .get("errors")
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_object)
    {
        lines.push(format!(
            "  Unknown  {:?}  {:?}",
            e.get("path").and_then(Value::as_str).unwrap_or("-"),
            e.get("reason").and_then(Value::as_str).unwrap_or("-")
        ));
    }
    if rows.is_empty() && !incomplete(doc) {
        lines.push(
            "  No Cargo targets found. Approve a parent with ckpt builds add <project> <parent>."
                .into(),
        );
    }
    if !all {
        lines.push("  Inspect with ckpt builds scan. Preview released output with ckpt builds plan <target>.".into());
    }
}

//! An approval covers the operation in this store, never the next occupant
//! of a name or path. No per-workspace action begins until all IDs match.
use super::*;
use checkpoint_format::{hash_canonical, parse_iso_ms_utc, ContentHash};
use checkpoint_fs::PlatformRootedDir;
use std::collections::BTreeSet;

pub(super) struct Pick {
    pub id: String,
    pub argv: Vec<String>,
    retention: Option<Duration>,
}

fn changed() -> checkpoint_format::CheckpointError {
    refusal(
        "ws/stale-changed",
        "a selected quarantine changed, is unavailable or is not due. Review --stale --purge-only --dry-run again",
        JsonObject::new(),
    )
}

fn old_enough(r: &Record, now: SystemTime, age: Duration) -> bool {
    let Some(start) = r
        .reclaim
        .as_ref()
        .and_then(|q| parse_iso_ms_utc(&q.started_at))
    else {
        return false;
    };
    now.duration_since(UNIX_EPOCH)
        .is_ok_and(|t| t.as_millis() as i128 - i128::from(start) >= age.as_millis() as i128)
}

fn selection(store: &Path, r: &Record, retention: Option<Duration>) -> Option<String> {
    let q = r.reclaim.as_ref()?;
    if r.state != STATE_QUARANTINED || q.dir_identity.is_none() || q.rescue_checkpoint.is_none() {
        return None;
    }
    let root = PlatformRootedDir::open(store).ok()?;
    let id = root.identity();
    let value = JsonObject::from([
        ("action", JsonValue::from("purge_quarantine")),
        ("store", store.to_str()?.into()),
        ("identity", format!("{}:{}", id.device, id.inode).into()),
        ("record", r.to_json()),
        (
            "minimum_age_seconds",
            retention.map_or(JsonValue::Null, |d| d.as_secs().to_string().into()),
        ),
    ]);
    hash_canonical(&value.into()).ok()
}

/// The same due check and default selection as a plain purge preview.
pub(crate) fn due_selection(store: &Path, r: &Record) -> Option<String> {
    let q = r.reclaim.as_ref()?;
    if r.state != STATE_QUARANTINED || !due(q.due_at.as_deref()?, SystemTime::now()) {
        return None;
    }
    Registry::open(store).refuse_unless_ours(r).ok()?;
    selection(store, r, None)
}

pub(super) fn command(
    store: &Path,
    id: &str,
    retention: Option<Duration>,
    sudo: bool,
) -> Vec<String> {
    let mut args = [
        "ckpt",
        "ws",
        "reclaim",
        "--stale",
        "--purge-only",
        "--pick",
        id,
        "--store",
    ]
    .map(str::to_owned)
    .to_vec();
    args.push(store.to_string_lossy().into_owned());
    if let Some(age) = retention {
        args.extend(["--grace".into(), format!("{}s", age.as_secs())]);
    }
    if sudo {
        args.push("--sudo-scan".into());
    }
    args.push("--yes".into());
    args
}

pub(super) fn parse(
    parsed: &ParsedArgs,
    purge_only: bool,
) -> Result<Option<BTreeSet<&str>>, CliError> {
    let Some(list) = parsed.flag("pick") else {
        return Ok(None);
    };
    if !purge_only {
        return Err(usage(
            "--pick requires --stale --purge-only on Linux",
            "--pick".into(),
        ));
    }
    let mut ids = BTreeSet::new();
    for id in list.split(',') {
        if ContentHash::new(id).is_err() || !ids.insert(id) {
            return Err(usage(
                "--pick needs distinct, comma-separated purge selection IDs",
                id.into(),
            ));
        }
    }
    Ok(Some(ids))
}

pub(super) fn review(
    store: &Path,
    mut rows: Vec<Judged>,
    mut ids: Option<BTreeSet<&str>>,
    retention: Option<Duration>,
    now: SystemTime,
    sudo: bool,
    preview: bool,
) -> Result<Vec<Judged>, CliError> {
    for j in &mut rows {
        if !matches!(j.verdict(), "due" | "finish") {
            continue;
        }
        if let Some(age) = retention {
            if !old_enough(&j.record, now, age) {
                j.stage = Some("quarantined");
                j.reasons = vec![Reason::skip(
                    "ws/quarantined",
                    format!("minimum quarantine age of {}s not confirmed", age.as_secs()),
                )];
                continue;
            }
        }
        if !preview && ids.is_none() {
            continue; // Unscoped --yes still resumes interrupted purges.
        }
        if j.record.state == STATE_QUARANTINED {
            let id = selection(store, &j.record, retention).ok_or_else(changed)?;
            let argv = command(store, &id, retention, sudo);
            j.pick = Some(Pick {
                id,
                argv,
                retention,
            });
        }
    }
    if let Some(request) = ids.as_mut() {
        rows.retain(|j| {
            j.pick
                .as_ref()
                .is_some_and(|key| request.remove(key.id.as_str()))
        });
        if !request.is_empty() || rows.is_empty() {
            return Err(changed().into());
        }
    }
    Ok(rows)
}

/// Recheck the *whole* selection under the existing reclaim lock. The
/// purge engine itself still checks due_at, activity, tree and rescue.
pub(super) fn recheck(
    registry: &Registry,
    row: &Judged,
) -> Result<(), checkpoint_format::CheckpointError> {
    let Some(pick) = &row.pick else { return Ok(()) };
    let current = registry.resolve(&row.record.workspace_id)?;
    registry.refuse_unless_ours(&current)?;
    if !current
        .reclaim
        .as_ref()
        .and_then(|q| q.due_at.as_deref())
        .is_some_and(|at| due(at, SystemTime::now()))
        || pick
            .retention
            .is_some_and(|age| !old_enough(&current, SystemTime::now(), age))
        || selection(registry.store(), &current, pick.retention).as_deref() != Some(&pick.id)
    {
        return Err(changed());
    }
    Ok(())
}

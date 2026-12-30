//! A scheduler may invoke one narrow rule for one registered project.
//! A scan receipt, handoff, or inferred session end cannot authorize it.
use super::*;
use checkpoint_fs::ntfs::{real_path, same_path};

const RULE: &str = "Quarantine clean merged worktrees with a recorded release (ws release or a completed ws run). Both release and last change must meet the idle threshold. No excluded output, handoffs or purges.";

pub(super) fn clean(f: &inventory::Facts) -> bool {
    f.merged == Some(true)
        && f.has_remote_refs
        && f.unpushed == Some(0)
        && !f.staged
        && f.in_progress.is_none()
        && f.modified == 0
        && f.untracked == 0
        && f.ignored == 0
        && f.untracked_excluded == 0
        && f.excluded.is_empty()
        && !f.nested
        && f.tracked_stores == 0
        && f.unknown.is_empty()
}

fn released_for(timestamp: &str, idle: Duration) -> bool {
    checkpoint_format::parse_iso_ms_utc(timestamp)
        .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms.try_into().ok()?)))
        .and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age >= idle)
}

fn eligible(row: &Row, idle: Duration) -> bool {
    row.verdict() == "candidate"
        && row.released == Some("explicit")
        && row.record.as_ref().is_some_and(|record| {
            record.session.is_none()
                && record
                    .released_at
                    .as_deref()
                    .is_some_and(|s| released_for(s, idle))
        })
        && row.held == 0
        && row.unreadable == Some(0)
        && row.idle.is_some_and(|elapsed| elapsed >= idle)
        && row.facts.as_ref().is_some_and(clean)
}

pub(super) fn run(
    parsed: &ParsedArgs,
    out: &mut impl Write,
    args: &[String],
) -> Result<i32, CliError> {
    let usage = || {
        error(
            "cli/usage",
            "cleanup policy requires one registered main checkout and --idle of at least 24h",
        )
    };
    let [path] = args else { return Err(usage()) };
    let idle = parsed
        .flag("idle")
        .and_then(stale::parse_age)
        .filter(|age| *age >= stale::DEFAULT_IDLE)
        .ok_or_else(usage)?;
    let opts = Options {
        idle,
        sudo_scan: crate::ws_sudo_scan::sudo_scan_requested(parsed.flag_bool("sudo-scan"))?,
        handoff: false,
        output_only: false,
        archive_output: false,
        recommend: false,
    };
    let main = real_path(Path::new(path))?;
    if !same_path(&main, &checkpoint_fs::lexical_resolve(Path::new(path))) {
        return Err(error(
            "cleanup/not-registered",
            "name the registered main checkout directly, without symlinks",
        ));
    }
    let project = crate::projects::registered_project(&main)?;
    let root = (main.to_string_lossy().into_owned(), Ok(project));
    let plan = Plan::scan_roots(vec![root], opts, false, None, |_, _| Ok(()))?;
    let incomplete = plan.incomplete();
    let mut lines = vec![RULE.into()];
    let mut matches = Vec::new();
    let mut ids = Vec::new();
    if !incomplete {
        for row in plan.rows.iter().filter(|r| eligible(r, idle)) {
            let Some(id) = &row.selection else { continue };
            ids.push(id.clone());
            matches.push(Value::from(row.path.as_str()));
            lines.push(format!("  {:?}", row.path));
        }
    }
    if parsed.flag_bool("yes") && !ids.is_empty() {
        return execute(parsed, out, &plan, &ids, opts, Approval::Policy);
    }
    if incomplete {
        lines.push(
            "Incomplete inspection. No worktree selected. Check ckpt cleanup plan for details."
                .into(),
        );
    } else {
        lines.push(format!(
            "{} of {} worktrees match. No changes made.",
            ids.len(),
            plan.rows.len()
        ));
    }
    let doc = JsonObject::from([
        ("schema", 1.into()),
        ("action", "policy".into()),
        ("rule", RULE.into()),
        ("project", main.to_string_lossy().as_ref().into()),
        ("idle_seconds", view::number(idle.as_secs())),
        ("incomplete", incomplete.into()),
        ("inspected", view::number(plan.rows.len() as u64)),
        ("matches", Value::Array(matches)),
    ]);
    emit(parsed, &doc.into(), &lines, out)?;
    Ok(if incomplete { 3 } else { 0 })
}

#[test]
fn a_recorded_release_still_requires_a_clean_merged_tree() {
    let mut facts = inventory::Facts {
        merged: Some(true),
        has_remote_refs: true,
        unpushed: Some(0),
        ..Default::default()
    };
    assert!(clean(&facts));
    facts.merged = Some(false);
    assert!(!clean(&facts));
    facts.merged = Some(true);
    facts.modified = 1;
    assert!(!clean(&facts));
    facts.modified = 0;
    facts.ignored = 1;
    assert!(!clean(&facts));
    facts.ignored = 0;
    facts.untracked = 1;
    assert!(!clean(&facts));
    facts.untracked = 0;
    facts.excluded.push(inventory::Excluded::default());
    assert!(!clean(&facts));
}

#[test]
fn policy_requires_an_old_recorded_release_even_for_an_idle_tree() {
    let idle = Duration::from_secs(86_400);
    let now = SystemTime::now();
    assert!(!released_for("invalid", idle));
    assert!(!released_for(&stamp(now + idle), idle));
    assert!(!released_for(&stamp(now), idle));
    assert!(released_for(&stamp(now - idle * 2), idle));
}

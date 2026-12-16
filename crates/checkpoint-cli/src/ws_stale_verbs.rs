//! `ckpt ws reclaim --stale` (docs/HAZARDS.md,
//! "Agent-box reclaim").
//!
//! ```text
//! ckpt ws reclaim --stale (--dry-run | --yes) [--idle <age>] [--grace <age>]
//!                 [--released-only] [--sudo-scan] [--purge-only]
//!                 [--store <dir>] [--json]
//! ckpt ws reclaim <name|id|path> --move-back [--store <dir>] [--json]
//! ```
//!
//! `ws reclaim --stale --dry-run` looks at every registered workspace and
//! says which ones a stale reclaim would take, which quarantined ones are
//! due, and why each other one is left alone. It writes nothing.
//!
//! `--yes` acts on that report: each candidate is rescued, moved into
//! quarantine, looked at again (moved back if anything uses it) and has its
//! ignored output freed; each quarantined workspace whose `--grace` has
//! passed is purged, which compares every file's content with the rescue and
//! deletes only a tree that matches (anything else is held). Without either
//! flag it prints the report and refuses. Exit 0, or 3 when any workspace
//! could not be judged.
//!
//! `--move-back` returns a quarantined or held tree to its path as a ready
//! workspace (without the ignored output its quarantine freed).

use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_workspace::activity::{self, age, Activity};
use checkpoint_workspace::reclaim::{
    self, public_record, Plan, ReclaimOptions, StaleOptions, VcsReclaim,
};
use checkpoint_workspace::registry::{
    liveness, Record, Registry, STATE_HELD, STATE_QUARANTINED, STATE_READY, STATE_RECLAIMED,
};
use checkpoint_workspace::session::{self, ScopeState};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store, CliError};

mod on_windows;
mod run;
pub(crate) use run::cmd_ws_run;

const SCHEMA: i64 = 1;

/// `--idle` when not given.
const DEFAULT_IDLE: Duration = Duration::from_secs(24 * 60 * 60);
/// How a stale run plans: it may continue a stale reclaim interrupted
/// before its move (an ordinary reclaim refuses one).
const STALE_PLAN: ReclaimOptions = ReclaimOptions {
    keep_branch: false,
    stale: true,
};

/// `--grace` when not given.
const DEFAULT_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

fn usage(message: &str, got: String) -> CliError {
    refusal(
        "cli/usage",
        message,
        JsonObject::from([("got", JsonValue::from(got))]),
    )
    .into()
}

fn count(value: u64) -> JsonValue {
    JsonValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

fn iso(at: SystemTime) -> String {
    let ms = at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    checkpoint_store::iso_ms_utc(ms)
}

/// `30s`, `90m`, `24h`, `7d`: a whole number and a unit. Anything else is a
/// usage error, never a guess at the unit.
pub(crate) fn parse_age(text: &str) -> Option<Duration> {
    let split = text.find(|c: char| !c.is_ascii_digit())?;
    let (digits, unit) = text.split_at(split);
    let n: u64 = digits.parse().ok()?;
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return None,
    };
    n.checked_mul(seconds).map(Duration::from_secs)
}

// ---------------------------------------------------------------------
// ws reclaim --stale
// ---------------------------------------------------------------------

/// Why a workspace is left alone. `cannot_tell` reasons make the run exit 3.
struct Reason {
    code: &'static str,
    message: String,
    cannot_tell: bool,
}

impl Reason {
    fn skip(code: &'static str, message: String) -> Reason {
        Reason {
            code,
            message,
            cannot_tell: false,
        }
    }

    fn unknown(code: &'static str, message: String) -> Reason {
        Reason {
            code,
            message,
            cannot_tell: true,
        }
    }
}

/// One workspace, judged.
struct Judged {
    record: Record,
    activity: Option<Activity>,
    idle_for: Option<Duration>,
    reasons: Vec<Reason>,
    /// `(saved files, saved bytes, freed files, freed bytes)` from the
    /// reclaim plan, when one was made.
    sizes: Option<(u64, u64, u64, u64)>,
    plan_verdict: Option<&'static str>,
    /// A workspace a stale reclaim already took: `quarantined` (waiting),
    /// `due` (its purge may run) or `held`; or `approve`: everything but a
    /// release says it may be taken.
    stage: Option<&'static str>,
    /// Its `ws run` session's scope, which systemd shows has ended: the
    /// workspace counts as released, and an acting run records that.
    ended_session: Option<String>,
    /// Who was seen using it (Windows).
    in_use: Option<Box<reclaim::InUse>>,
}

impl Judged {
    fn verdict(&self) -> &'static str {
        if let Some(stage) = self.stage {
            stage
        } else if self.reasons.iter().any(|r| r.cannot_tell) {
            "cannot_tell"
        } else if self.reasons.is_empty() {
            "candidate"
        } else {
            "skip"
        }
    }
}

pub(crate) fn cmd_ws_reclaim_stale(
    parsed: &ParsedArgs,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    if parsed.positional.len() > 1 {
        return Err(usage(
            "ws reclaim --stale looks at every workspace and takes no name",
            parsed.positional[1..].join(" "),
        ));
    }
    // A stale reclaim never keeps a branch: a linked worktree with unpushed
    // commits is left alone. The flag is refused, never ignored.
    if parsed.flag_bool("keep-branch") {
        return Err(usage(
            "--keep-branch is not taken with --stale: a stale reclaim leaves a worktree with \
             unpushed commits alone. Push them, or reclaim it by hand with \
             `ckpt ws reclaim <name> --keep-branch`",
            "--keep-branch".to_string(),
        ));
    }
    let dry_run = parsed.flag_bool("dry-run");
    let yes = parsed.flag_bool("yes");
    let purge_only = parsed.flag_bool("purge-only");
    if purge_only && !yes {
        return Err(usage(
            "--purge-only goes with --stale --yes",
            "--purge-only".to_string(),
        ));
    }
    let age_flag = |flag: &str, default: Duration| -> Result<Duration, CliError> {
        match parsed.flag(flag) {
            None => Ok(default),
            Some(text) => parse_age(text).ok_or_else(|| {
                usage(
                    &format!(
                        "--{flag} takes an age: a whole number and s, m, h or d (for example 24h)"
                    ),
                    text.to_string(),
                )
            }),
        }
    };
    let idle = age_flag("idle", DEFAULT_IDLE)?;
    let grace = age_flag("grace", DEFAULT_GRACE)?;
    let released_only = parsed.flag_bool("released-only");
    let sudo_scan = crate::ws_sudo_scan::sudo_scan_requested(parsed.flag_bool("sudo-scan"))?;
    // Only finish quarantines that exist (a timer's run): no new tree is taken.
    let opened = resolve_store(parsed)?;
    // As for `ws reclaim --yes`: a restore cannot begin in a workspace while
    // this run may be moving it, and the record is read through the hold
    // (docs/HAZARDS.md R13, R19).
    let registry = crate::ws_reclaim_verbs::reclaim_registry(&opened.root, yes)?;
    // One acting run per store at a time (a timer overlapping a person).
    let _run_lock = if yes {
        Some(registry.stale_run_lock()?)
    } else {
        None
    };
    let listing = registry.list()?;
    let now = SystemTime::now();
    let judged: Vec<Judged> = listing
        .records
        .iter()
        .map(|record| judge(&registry, record, idle, released_only, sudo_scan, now))
        .collect();
    let cannot_tell =
        !listing.damaged.is_empty() || judged.iter().any(|j| j.verdict() == "cannot_tell");
    let mut doc = stale_json(&judged, idle, released_only, listing.damaged.len());
    let mut lines = stale_lines(&judged, idle, listing.damaged.len(), !yes);
    let mut uninspected = judged.iter().any(|j| {
        j.activity
            .as_ref()
            .is_some_and(|a| !a.unreadable_processes.is_empty())
    });
    on_windows::note_sudo_scan(parsed, &mut doc, &mut lines);
    if !yes {
        add_next(parsed, &mut doc, &mut lines, uninspected, sudo_scan);
        emit(parsed, &doc, &lines, stdout)?;
        if !dry_run {
            return Err(refusal(
                "ws/reclaim-needs-yes",
                "ws reclaim --stale printed what it would do and did nothing: run it again with --yes to go ahead, or --dry-run to only look",
                JsonObject::new(),
            )
            .into());
        }
        return Ok(if cannot_tell { 3 } else { 0 });
    }
    // --yes: act on the report.
    on_windows::note_journals(&registry, &judged);
    let stale = StaleOptions {
        grace,
        sudo_scan,
        released_only,
        idle,
    };
    let ident = reclaim::identity_from(opened.config.project_id(), opened.config.root_id());
    let mut actions = Vec::new();
    let mut any_unknown = cannot_tell;
    for j in &judged {
        let name = j.record.name.clone();
        let action = match j.verdict() {
            "candidate" | "interrupted" if purge_only => continue,
            "candidate" | "interrupted" => "quarantine",
            "due" | "finish" => "purge",
            _ => continue,
        };
        // One run per workspace: its reclaim lock is taken before anything
        // is written to it, and held until this action returns; under it the
        // record must still be the one judged (HAZARDS H170).
        let held = match reclaim::no_wait_left() {
            Some(blocker) => Err(blocker.refuse("It was left as it is")),
            None => crate::ws_reclaim_lock::hold_judged(&registry, &j.record),
        };
        let result = match held {
            Err(err) => Err(err),
            Ok(_lock) => {
                // A session systemd shows ended is recorded as the release it
                // is, before the workspace is taken.
                // The reclaim compares the record with what was judged when it
                // writes its intent (finding 4): judged, with the ended session
                // recorded as the release it is.
                let mut judged_record = j.record.clone();
                if let (Some(unit), "candidate") = (&j.ended_session, j.verdict()) {
                    match registry.end_session(&j.record.workspace_id, unit) {
                        Ok(true) => judged_record.session = None,
                        // Someone else changed the session since: not taken,
                        // and said so.
                        _ => {
                            lines.push(format!(
                                "  {:<11} {}: ws/stale-changed: its session changed after it was judged",
                                "REFUSED", j.record.name
                            ));
                            actions.push(JsonValue::Object(JsonObject::from([
                                ("workspace", JsonValue::from(j.record.name.as_str())),
                                ("action", JsonValue::from("quarantine")),
                                ("result", JsonValue::from("refused")),
                                ("code", JsonValue::from("ws/stale-changed")),
                            ])));
                            continue;
                        }
                    }
                }
                match j.verdict() {
                    "candidate" => reclaim::plan(&registry, judged_record, &STALE_PLAN)
                        .and_then(|plan| reclaim::quarantine(&registry, &ident, plan, &stale)),
                    "due" => reclaim::purge(&registry, &ident, j.record.clone(), &stale),
                    "finish" => {
                        reclaim::plan(&registry, j.record.clone(), &ReclaimOptions::default())
                            .and_then(|plan| reclaim::finish_purge(&registry, &ident, plan))
                    }
                    // "interrupted"
                    _ => reclaim::plan(&registry, j.record.clone(), &STALE_PLAN)
                        .and_then(|plan| reclaim::quarantine(&registry, &ident, plan, &stale)),
                }
            }
        };
        let (row, line, unknown) = record_action_outcome(&name, action, result);
        any_unknown |= unknown;
        uninspected |= row.contains_key(activity::UNINSPECTABLE);
        lines.push(line);
        actions.push(JsonValue::Object(row));
    }
    if actions.is_empty() {
        lines.push("Nothing to do.".to_string());
    }
    if let JsonValue::Object(o) = &mut doc {
        o.set("dry_run", JsonValue::Bool(false));
        o.set("grace_seconds", count(grace.as_secs()));
        o.set("actions", JsonValue::Array(actions));
    }
    // Last, after every action: a quarantine or purge can meet the processes
    // too (issue #104 review).
    add_next(parsed, &mut doc, &mut lines, uninspected, sudo_scan);
    emit(parsed, &doc, &lines, stdout)?;
    Ok(if any_unknown { 3 } else { 0 })
}

/// The commands that would settle verdicts uninspectable processes left
/// open (`uninspected`), as the document's `next` and the closing lines.
fn add_next(
    parsed: &ParsedArgs,
    doc: &mut JsonValue,
    lines: &mut Vec<String>,
    uninspected: bool,
    sudo_scan: bool,
) {
    let need = crate::ws_sudo_scan::Need::of(uninspected, sudo_scan);
    let next = crate::ws_sudo_scan::next_steps(&parsed.argv, need, None);
    if let JsonValue::Object(o) = doc {
        o.set("next", crate::ws_sudo_scan::strings_json(&next));
    }
    lines.extend(next.iter().map(|command| {
        format!("To inspect the processes that kept a verdict open, run: {command}")
    }));
}

/// Record one stale-sweep action's JSON row and single human line. Returns
/// `(row, line, is_unknown)` where `is_unknown` makes the sweep exit 3.
fn record_action_outcome(
    name: &str,
    action: &str,
    result: Result<reclaim::ReclaimReport, checkpoint_format::CheckpointError>,
) -> (JsonObject, String, bool) {
    let mut row = JsonObject::new();
    row.set("workspace", JsonValue::from(name));
    row.set("action", JsonValue::from(action));
    match result {
        Ok(report) => {
            // What the record now says, never what was intended.
            let due = report
                .record
                .reclaim
                .as_ref()
                .and_then(|i| i.due_at.as_deref())
                .unwrap_or_default();
            let (done, line, unknown) = match report.record.state.as_str() {
                STATE_QUARANTINED => (
                    "quarantined",
                    format!(
                        "  QUARANTINED {name}: {} of build output freed; the rest waits until {due}",
                        bytes(report.bytes_freed as f64)
                    ),
                    false,
                ),
                STATE_RECLAIMED if action == "purge" => (
                    "purged",
                    format!(
                        "  PURGED      {name}: matched its rescue and was deleted ({} freed)",
                        bytes(report.bytes_freed as f64)
                    ),
                    false,
                ),
                other => (
                    "unexpected",
                    format!(
                        "  UNEXPECTED  {name}: the {action} ended with the workspace {other}"
                    ),
                    true,
                ),
            };
            row.set("result", JsonValue::from(done));
            row.set("bytes_freed", count(report.bytes_freed));
            let line = line + &on_windows::streams_deleted(&report, &mut row);
            row.set(
                "rescue_checkpoint",
                report
                    .rescue_checkpoint
                    .as_deref()
                    .map_or(JsonValue::Null, JsonValue::from),
            );
            (row, line, unknown)
        }
        Err(err) => {
            let result = if err.code == "ws/stale-held" {
                "held"
            } else if reclaim::CANNOT_TELL_CODES.contains(&err.code)
                || crate::refusal::exit_code_for(err.code) == 3
            {
                "cannot_tell"
            } else {
                "refused"
            };
            // An interrupted restore in the tree needs a person: never exit 0 (R20).
            let unknown = result == "cannot_tell" || err.code == "ws/restore-interrupted-here";
            row.set("result", JsonValue::from(result));
            row.set("code", JsonValue::from(err.code));
            row.set("message", JsonValue::from(err.message.as_str()));
            if let Some(processes) = err.detail.get(activity::UNINSPECTABLE) {
                row.set(activity::UNINSPECTABLE, processes.clone());
            }
            let recover = on_windows::refused(&err, &mut row);
            let line = format!(
                "  {:<11} {name}: {}: {}{recover}",
                result.to_uppercase(),
                err.code,
                err.message
            );
            (row, line, unknown)
        }
    }
}

// ---------------------------------------------------------------------
// ws reclaim <ws> --move-back
// ---------------------------------------------------------------------

pub(crate) fn cmd_ws_move_back(
    parsed: &ParsedArgs,
    selector: &str,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let opened = resolve_store(parsed)?;
    let registry = crate::ws_reclaim_verbs::reclaim_registry(&opened.root, true)?;
    let _run_lock = registry.stale_run_lock()?;
    let record = registry.resolve(selector)?;
    let (_lock, record) = crate::ws_reclaim_lock::hold(&registry, &record.workspace_id)?;
    let reclaim::MovedBack { record, note } = reclaim::move_back(&registry, record)?;
    let mut doc = JsonObject::new();
    doc.set("schema", JsonValue::Int(SCHEMA));
    doc.set("action", JsonValue::from("moved-back"));
    doc.set("workspace", JsonValue::Object(public_record(&record)));
    let mut lines = vec![format!(
        "moved {} back to {}: it is a ready workspace again (its ignored output, freed in quarantine, is not restored)",
        record.name, record.path
    )];
    if let Some(note) = note {
        doc.set("note", JsonValue::from(note.as_str()));
        lines.push(note);
    }
    emit(parsed, &JsonValue::Object(doc), &lines, stdout)?;
    Ok(0)
}

fn judge(
    registry: &Registry,
    record: &Record,
    idle: Duration,
    released_only: bool,
    sudo_scan: bool,
    now: SystemTime,
) -> Judged {
    let mut judged = Judged {
        record: record.clone(),
        activity: None,
        idle_for: None,
        reasons: Vec::new(),
        sizes: None,
        plan_verdict: None,
        stage: None,
        ended_session: None,
        in_use: None,
    };
    if record.state == STATE_QUARANTINED || record.state == STATE_HELD {
        let info = record.reclaim.as_ref();
        let due_at = info.and_then(|i| i.due_at.clone()).unwrap_or_default();
        if record.state == STATE_HELD {
            judged.stage = Some("held");
            judged.reasons.push(Reason::skip(
                "ws/stale-held",
                format!(
                    "held in {}: {}; {} returns it",
                    info.map_or("", |i| i.trash_path.as_str()),
                    info.and_then(|i| i.note.as_deref())
                        .unwrap_or("no reason recorded"),
                    reclaim::move_back_command(registry.store(), reclaim::selector(record))
                ),
            ));
        } else {
            let due = checkpoint_format::parse_iso_ms_utc(&due_at).is_some_and(|due| {
                now.duration_since(UNIX_EPOCH)
                    .is_ok_and(|n| i64::try_from(n.as_millis()).unwrap_or(i64::MAX) >= due)
            });
            judged.stage = Some(if due { "due" } else { "quarantined" });
            judged.reasons.push(Reason::skip(
                "ws/quarantined",
                if due {
                    format!("quarantined, due since {due_at}: a purge compares it with its rescue and deletes it if unchanged")
                } else {
                    format!("quarantined until {due_at}")
                },
            ));
        }
        return judged;
    }
    let stale_info = record.reclaim.as_ref().filter(|i| i.due_at.is_some());
    let reclaiming = record.state == "reclaiming";
    // A purge whose content check passed and whose delete stopped part way:
    // finished as an ordinary reclaim finishes (the timer's job too).
    if reclaiming && stale_info.is_some_and(|i| i.phase == "deleting" && i.delete_started) {
        judged.stage = Some("finish");
        judged.reasons.push(Reason::skip(
            "ws/quarantined",
            "its purge matched the rescue and its delete stopped part way; this run finishes it"
                .to_string(),
        ));
        return judged;
    }
    // A purge that stopped part way: purged again, every check repeated.
    // An older binary recorded `deleting` before its last look; with no
    // delete begun, that is a purge that stopped too (H116).
    if reclaiming && stale_info.is_some_and(reclaim::purge_not_begun) {
        judged.stage = Some("due");
        judged.reasons.push(Reason::skip(
            "ws/quarantined",
            "a purge of it stopped part way; this run purges it again, every check repeated"
                .to_string(),
        ));
        return judged;
    }
    let interrupted = reclaiming && stale_info.is_some_and(|i| i.phase == "intent");
    if interrupted && stale_info.is_some_and(|i| Path::new(&i.trash_path).exists()) {
        // Stopped after its move, before its quarantine was recorded: the
        // quarantine is finished (it looks for activity again after the move).
        judged.stage = Some("interrupted");
        judged.reasons.push(Reason::skip(
            "ws/quarantined",
            "a stale reclaim of it stopped before its quarantine was recorded; this run finishes the quarantine".to_string(),
        ));
        return judged;
    }
    // Stopped before its move, the tree still at its path: judged like any
    // ready workspace (idle, holders, ownership, release, the plan).
    if record.state != STATE_READY && !interrupted {
        judged.reasons.push(Reason::skip(
            "stale/not-ready",
            format!("it is {}, not ready", record.state),
        ));
        return judged;
    }
    if !liveness(record).is_ok() {
        judged.reasons.push(Reason::skip(
            "stale/not-present",
            "its tree is missing or its marker does not agree (see `ckpt ws list`)".to_string(),
        ));
        return judged;
    }
    // A `ws run` session: in session is in use; ended is released.
    if let Some(current) = &record.session {
        match session::session_state(current) {
            // Ended: a release, unless `--undo` said to keep it.
            ScopeState::Ended if !current.keep => {
                judged.ended_session = Some(current.unit.clone());
            }
            ScopeState::Ended => {}
            ScopeState::Running { processes } => judged.reasons.push(Reason::skip(
                "stale/in-session",
                format!(
                    "its `ws run` session is running ({} process(es) in {})",
                    processes, current.unit
                ),
            )),
            ScopeState::CannotTell(why) => judged.reasons.push(Reason::unknown(
                "stale/session-unknown",
                format!("whether its `ws run` session ended cannot be told: {why}"),
            )),
        }
    }
    let released = record.released_at.is_some() || judged.ended_session.is_some();
    if released_only && !released {
        judged.reasons.push(Reason::skip(
            "stale/not-released",
            format!(
                "it has not been released: {} approves it",
                reclaim::release_command(registry.store(), reclaim::selector(record))
            ),
        ));
    }
    let mut seen = activity::observe(registry, Path::new(&record.path));
    let mut scan = activity::SudoScan::Off;
    if sudo_scan {
        scan = activity::SudoScan::Ran;
        if let Err(why) = activity::rescan_with_sudo(Path::new(&record.path), &mut seen) {
            scan = activity::SudoScan::Failed;
            judged
                .reasons
                .push(Reason::unknown("stale/sudo-scan-failed", why));
        }
    }
    let now = on_windows::after_the_look(now);
    judged.idle_for = seen.idle_for(now);
    activity_reasons(&seen, now, idle, scan, &mut judged.reasons);
    judged.activity = Some(seen);
    // The existing reclaim checks: uncommitted and unpushed work, stashes,
    // nested repositories, mounts, what is saved and what is freed. A plan
    // writes nothing.
    match reclaim::plan(registry, record.clone(), &STALE_PLAN) {
        Ok(Plan::Fresh(plan)) => {
            judged.plan_verdict = Some(plan.verdict());
            let (saved_files, saved_bytes) = plan.saved_totals();
            if let Some(status) = &plan.status {
                let ignored = &status.classification.ignored;
                judged.sizes = Some((saved_files, saved_bytes, ignored.files, ignored.bytes));
            }
            if let Some(b) = reclaim::undisclosed_streams(registry.store(), &plan) {
                judged.reasons.push(Reason::skip(b.code, b.message));
            }
            judged.in_use = plan.blockers.iter().find_map(|b| b.in_use.clone());
            for blocker in &plan.blockers {
                // The plan's own text offers --keep-branch, which a stale
                // run does not take.
                let message = match (&plan.vcs, blocker.code) {
                    (VcsReclaim::Git(git), "ws/unpushed-commits") => format!(
                        "{} commit(s) on {} are not on any remote, and a stale reclaim never \
                         keeps a branch: push them, or reclaim it by hand with {}",
                        git.unpushed_head,
                        git.branch
                            .as_deref()
                            .map_or("its detached HEAD".to_string(), |b| format!("branch {b}")),
                        reclaim::keep_branch_command(registry.store(), reclaim::selector(record))
                    ),
                    _ => blocker.message.clone(),
                };
                judged.reasons.push(Reason {
                    code: blocker.code,
                    message,
                    cannot_tell: blocker.cannot_tell,
                });
            }
        }
        Ok(_) => judged.reasons.push(Reason::skip(
            "stale/not-ready",
            "a reclaim of it has already begun".to_string(),
        )),
        Err(err) => judged.reasons.push(Reason::unknown(err.code, err.message)),
    }
    on_windows::look_for_programs(&mut judged);
    // (c): everything but a release says it may go. `ws release` approves.
    if judged.reasons.len() == 1 && judged.reasons[0].code == "stale/not-released" {
        judged.stage = Some("approve");
    }
    judged
}

fn activity_reasons(
    seen: &Activity,
    now: SystemTime,
    idle: Duration,
    scan: activity::SudoScan,
    reasons: &mut Vec<Reason>,
) {
    for holder in &seen.holders {
        let what = match holder.how {
            "cwd" => "works in",
            "root" => "has its root in",
            "fd" => "has open",
            _ => "has mapped",
        };
        reasons.push(Reason::skip(
            "stale/in-use",
            format!(
                "{} (pid {}) {what} {}",
                if holder.command.is_empty() {
                    "a process"
                } else {
                    &holder.command
                },
                holder.pid,
                holder.path
            ),
        ));
    }
    if !seen.process_scan && !cfg!(windows) {
        reasons.push(Reason::unknown(
            "stale/process-scan-unavailable",
            "the processes using it could not be listed (no /proc)".to_string(),
        ));
    }
    if !seen.unreadable_processes.is_empty() {
        reasons.push(Reason::unknown(
            "stale/process-unreadable",
            format!(
                "{} of your processes do not allow inspection, so whether they use this tree \
                 cannot be told ({}). {}",
                seen.unreadable_processes.len(),
                activity::name_processes(&seen.unreadable_processes),
                activity::uninspectable_advice(scan)
            ),
        ));
    }
    if seen.foreign_owned > 0 {
        let sample: Vec<String> = seen
            .foreign_sample
            .iter()
            .map(|(path, owner)| format!("{path} ({owner})"))
            .collect();
        reasons.push(Reason::skip(
            "stale/foreign-owned",
            format!(
                "{} entries are owned by another account: {}",
                seen.foreign_owned,
                sample.join(", ")
            ),
        ));
    }
    if seen.unreadable > 0 {
        reasons.push(Reason::unknown(
            "stale/unreadable",
            format!(
                "{} entries could not be looked at: {}",
                seen.unreadable,
                seen.unreadable_sample.join(", ")
            ),
        ));
    }
    if let Some(b) = activity::age_blocker(seen, idle, now) {
        reasons.push(Reason {
            code: b.code,
            message: b.message,
            cannot_tell: b.cannot_tell,
        });
    }
}

/// The `ws reclaim --stale --dry-run --json` document (schema 1):
///
/// ```text
/// { "schema": 1, "action": "stale", "dry_run": true,
///   "idle_seconds": n, "released_only": bool, "damaged_registry_files": n,
///   "workspaces": [ {
///       "workspace": { <registry record without marker_nonce> },
///       "verdict": "candidate" | "skip" | "cannot_tell"
///                | "quarantined" | "due" | "held" | "interrupted" | "finish"
///                | "approve",
///       "reasons": [ { "code", "message", "cannot_tell" } ],
///       "idle_seconds": n | null,
///       "newest_change": { "at", "path" } | null,
///       "holders": [ { "pid", "command", "how", "path" } ],
///       "uninspectable": [ { "pid", "command" } ],
///       "plan_verdict": "ok" | "refused" | "cannot_tell" | null,
///       "saves": { "files", "bytes" } | null,
///       "frees": { "files", "bytes" } | null } ],
///   "totals": { "candidates", "skipped", "cannot_tell", "saves_bytes", "frees_bytes" },
///   "next": [ command ] }
/// ```
///
/// `next` is empty unless a run without `--sudo-scan` met uninspectable
/// processes: then it names `ckpt ws setup-holder-scan` (when the helper is
/// not usable yet) and this command line with `--sudo-scan`.
///
/// With `--yes`, `dry_run` is false and the document adds `grace_seconds`
/// and `actions`: `[ { "workspace", "action": "quarantine" | "purge",
/// "result": "quarantined" | "purged" | "held" | "cannot_tell" | "refused",
/// "bytes_freed"?, "rescue_checkpoint"?, "code"?, "message"? } ]`.
///
/// On Windows a row has `holders` of another shape (the programs `ws reclaim
/// <name>` names, with `mine` and `entries`), `unanswered` and `quiet_since`;
/// an action has `named_streams_deleted` and `named_streams_deleted_at_least`.
/// Other platforms have none of these.
///
/// `saves` and `frees` are the reclaim plan's: what a rescue would hold and
/// what `.ckptignore` designates disposable. Totals count candidates only.
fn stale_json(judged: &[Judged], idle: Duration, released_only: bool, damaged: usize) -> JsonValue {
    let mut rows = Vec::new();
    let (mut candidates, mut skipped, mut unknown, mut saves, mut frees) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    for j in judged {
        match j.verdict() {
            "candidate" => {
                candidates += 1;
                if let Some((_, sb, _, fb)) = j.sizes {
                    saves += sb;
                    frees += fb;
                }
            }
            "skip" | "quarantined" | "due" | "held" | "interrupted" | "finish" | "approve" => {
                skipped += 1
            }
            _ => unknown += 1,
        }
        let mut o = JsonObject::new();
        o.set("workspace", JsonValue::Object(public_record(&j.record)));
        o.set("verdict", JsonValue::from(j.verdict()));
        o.set(
            "reasons",
            JsonValue::Array(
                j.reasons
                    .iter()
                    .map(|r| {
                        JsonValue::Object(JsonObject::from([
                            ("code", JsonValue::from(r.code)),
                            ("message", JsonValue::from(r.message.as_str())),
                            ("cannot_tell", JsonValue::Bool(r.cannot_tell)),
                        ]))
                    })
                    .collect(),
            ),
        );
        o.set(
            "idle_seconds",
            j.idle_for.map_or(JsonValue::Null, |d| count(d.as_secs())),
        );
        let newest = j.activity.as_ref().and_then(|a| a.newest_change.as_ref());
        o.set(
            "newest_change",
            newest.map_or(JsonValue::Null, |(at, path)| {
                JsonValue::Object(JsonObject::from([
                    ("at", JsonValue::from(iso(*at))),
                    ("path", JsonValue::from(path.as_str())),
                ]))
            }),
        );
        let holders = j.activity.as_ref().map_or(Vec::new(), |a| {
            a.holders
                .iter()
                .map(|h| {
                    JsonValue::Object(JsonObject::from([
                        ("pid", count(u64::from(h.pid))),
                        ("command", JsonValue::from(h.command.as_str())),
                        ("how", JsonValue::from(h.how)),
                        ("path", JsonValue::from(h.path.as_str())),
                    ]))
                })
                .collect()
        });
        o.set("holders", JsonValue::Array(holders));
        let uninspectable = j.activity.as_ref().map_or(Vec::new(), |a| {
            a.unreadable_processes
                .iter()
                .map(|(pid, command)| {
                    JsonValue::Object(JsonObject::from([
                        ("pid", count(u64::from(*pid))),
                        ("command", JsonValue::from(command.as_str())),
                    ]))
                })
                .collect()
        });
        o.set("uninspectable", JsonValue::Array(uninspectable));
        on_windows::describe(j, &mut o);
        o.set(
            "plan_verdict",
            j.plan_verdict.map_or(JsonValue::Null, JsonValue::from),
        );
        let pair = |files: u64, bytes: u64| {
            JsonValue::Object(JsonObject::from([
                ("files", count(files)),
                ("bytes", count(bytes)),
            ]))
        };
        o.set(
            "saves",
            j.sizes.map_or(JsonValue::Null, |(f, b, _, _)| pair(f, b)),
        );
        o.set(
            "frees",
            j.sizes.map_or(JsonValue::Null, |(_, _, f, b)| pair(f, b)),
        );
        rows.push(JsonValue::Object(o));
    }
    JsonValue::Object(JsonObject::from([
        ("schema", JsonValue::Int(SCHEMA)),
        ("action", JsonValue::from("stale")),
        ("dry_run", JsonValue::Bool(true)),
        ("idle_seconds", count(idle.as_secs())),
        ("released_only", JsonValue::Bool(released_only)),
        ("damaged_registry_files", count(damaged as u64)),
        ("workspaces", JsonValue::Array(rows)),
        (
            "totals",
            JsonValue::Object(JsonObject::from([
                ("candidates", count(candidates)),
                ("skipped", count(skipped)),
                ("cannot_tell", count(unknown)),
                ("saves_bytes", count(saves)),
                ("frees_bytes", count(frees)),
            ])),
        ),
    ]))
}

fn stale_lines(
    judged: &[Judged],
    idle: Duration,
    damaged: usize,
    only_looking: bool,
) -> Vec<String> {
    let mut lines = vec![format!(
        "ws reclaim --stale{}: {} workspaces, idle means no change for {}",
        if only_looking { " (dry run)" } else { "" },
        judged.len(),
        age(idle)
    )];
    let mut frees = 0u64;
    let mut candidates = 0u64;
    for j in judged {
        let r = &j.record;
        let released = if r.released_at.is_some() {
            ", released"
        } else {
            ""
        };
        let quiet = j
            .idle_for
            .map_or(String::new(), |d| format!(", idle {}", age(d)));
        match j.verdict() {
            "candidate" => {
                candidates += 1;
                let (sf, sb, ff, fb) = j.sizes.unwrap_or_default();
                frees += fb;
                lines.push(format!(
                    "  TAKE  {}{released}{quiet}: saves {} files ({}), frees {} files ({})",
                    r.name,
                    sf,
                    bytes(sb as f64),
                    ff,
                    bytes(fb as f64)
                ));
            }
            verdict => {
                let label = match verdict {
                    "skip" => "SKIP",
                    "quarantined" => "WAIT",
                    "due" => "DUE ",
                    "held" => "HELD",
                    "interrupted" => "REDO",
                    "finish" => "DUE ",
                    "approve" => "ASK ",
                    _ => "????",
                };
                lines.push(format!("  {label}  {}{released}{quiet}", r.name));
                for reason in &j.reasons {
                    lines.push(format!("          {}: {}", reason.code, reason.message));
                }
            }
        }
    }
    if damaged > 0 {
        lines.push(format!(
            "  {damaged} registry files could not be read (see `ckpt ws list`)"
        ));
    }
    let due = judged.iter().filter(|j| j.verdict() == "due").count();
    if only_looking {
        lines.push(format!(
            "{candidates} would be quarantined, freeing {} of build output now; {due} quarantined would be purged if they still match. Nothing was changed.",
            bytes(frees as f64)
        ));
    }
    lines
}

#[cfg(test)]
mod tests;

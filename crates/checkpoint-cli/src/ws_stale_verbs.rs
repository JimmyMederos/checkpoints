//! `ckpt ws release` and `ckpt ws reclaim --stale` (docs/HAZARDS.md,
//! "Agent-box reclaim").
//!
//! ```text
//! ckpt ws release <name|id|path> [--undo] [--store <dir>] [--json]
//! ckpt ws reclaim --stale --dry-run [--idle <age>] [--released-only]
//!                 [--sudo-scan] [--store <dir>] [--json]
//! ```
//!
//! `ws release` records that the agent or person that owns a workspace is
//! done with it, the strongest activity evidence the stale reclaim has;
//! `--undo` takes it back. It changes the registry record only.
//!
//! `ws reclaim --stale --dry-run` looks at every registered workspace and
//! says which ones a stale reclaim would take and why each other one is left
//! alone. It writes nothing. Running it without `--dry-run` refuses: this
//! step of the build only reports. Exit 0, or 3 when any workspace could not
//! be judged (an unreadable path or process, a plan that could not tell).

use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_workspace::activity::{self, Activity};
use checkpoint_workspace::reclaim::{self, public_record, Plan, ReclaimOptions};
use checkpoint_workspace::registry::{liveness, Record, Registry, STATE_READY};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store, CliError};

const SCHEMA: i64 = 1;

/// `--idle` when not given.
const DEFAULT_IDLE: Duration = Duration::from_secs(24 * 60 * 60);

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

/// `3d 4h`, `5h 12m`, `40s`: the two largest units, for people.
fn age(duration: Duration) -> String {
    let s = duration.as_secs();
    let (d, h, m) = (s / 86_400, s % 86_400 / 3_600, s % 3_600 / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {}s", s % 60)
    } else {
        format!("{s}s")
    }
}

// ---------------------------------------------------------------------
// ws release
// ---------------------------------------------------------------------

pub(crate) fn cmd_ws_release(
    parsed: &ParsedArgs,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let selector = match parsed.positional.len() {
        2 => parsed.positional[1].as_str(),
        n if n < 2 => {
            return Err(usage(
                "ws release takes the workspace to release: a name, an id or a path",
                String::new(),
            ))
        }
        _ => {
            return Err(usage(
                "ws release takes exactly one workspace",
                parsed.positional[2..].join(" "),
            ))
        }
    };
    let undo = parsed.flag_bool("undo");
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    let record = registry.resolve(selector)?;
    let record = registry.set_released(&record.workspace_id, !undo)?;
    let mut doc = JsonObject::new();
    doc.set("schema", JsonValue::Int(SCHEMA));
    doc.set(
        "action",
        JsonValue::from(if undo { "unreleased" } else { "released" }),
    );
    doc.set("workspace", JsonValue::Object(public_record(&record)));
    let line = match &record.released_at {
        Some(at) => format!(
            "released {} ({}) at {at}: a stale reclaim may take it once it is idle",
            record.name, record.workspace_id
        ),
        None => format!(
            "{} ({}) is in use again: not released",
            record.name, record.workspace_id
        ),
    };
    emit(parsed, &JsonValue::Object(doc), &[line], stdout)?;
    Ok(0)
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
}

impl Judged {
    fn verdict(&self) -> &'static str {
        if self.reasons.iter().any(|r| r.cannot_tell) {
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
    if !parsed.flag_bool("dry-run") {
        return Err(refusal(
            "ws/stale-dry-run-only",
            "ws reclaim --stale only reports for now: run it with --dry-run (docs/HAZARDS.md, Agent-box reclaim)",
            JsonObject::new(),
        )
        .into());
    }
    let idle = match parsed.flag("idle") {
        None => DEFAULT_IDLE,
        Some(text) => parse_age(text).ok_or_else(|| {
            usage(
                "--idle takes an age: a whole number and s, m, h or d (for example 24h)",
                text.to_string(),
            )
        })?,
    };
    let released_only = parsed.flag_bool("released-only");
    let sudo_scan = parsed.flag_bool("sudo-scan");
    let opened = resolve_store(parsed)?;
    checkpoint_verbs::restore_guard::RestoreGuard::probe(&opened.root)?;
    let registry = Registry::open(&opened.root);
    let listing = registry.list()?;
    let now = SystemTime::now();
    let judged: Vec<Judged> = listing
        .records
        .iter()
        .map(|record| judge(&registry, record, idle, released_only, sudo_scan, now))
        .collect();
    let cannot_tell =
        !listing.damaged.is_empty() || judged.iter().any(|j| j.verdict() == "cannot_tell");
    emit(
        parsed,
        &stale_json(&judged, idle, released_only, listing.damaged.len()),
        &stale_lines(&judged, idle, listing.damaged.len()),
        stdout,
    )?;
    Ok(if cannot_tell { 3 } else { 0 })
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
    };
    if record.state != STATE_READY {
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
    if released_only && record.released_at.is_none() {
        judged.reasons.push(Reason::skip(
            "stale/not-released",
            "it has not been released (`ckpt ws release`)".to_string(),
        ));
    }
    let mut seen = activity::observe(Path::new(&record.path));
    if sudo_scan {
        if let Err(why) = activity::rescan_with_sudo(Path::new(&record.path), &mut seen) {
            judged
                .reasons
                .push(Reason::unknown("stale/sudo-scan-failed", why));
        }
    }
    judged.idle_for = seen.idle_for(now);
    activity_reasons(&seen, judged.idle_for, idle, &mut judged.reasons);
    judged.activity = Some(seen);
    // The existing reclaim checks: uncommitted and unpushed work, stashes,
    // nested repositories, mounts, what is saved and what is freed. A plan
    // writes nothing.
    match reclaim::plan(registry, record.clone(), &ReclaimOptions::default()) {
        Ok(Plan::Fresh(plan)) => {
            judged.plan_verdict = Some(plan.verdict());
            let (saved_files, saved_bytes) = plan.saved_totals();
            if let Some(status) = &plan.status {
                let ignored = &status.classification.ignored;
                judged.sizes = Some((saved_files, saved_bytes, ignored.files, ignored.bytes));
            }
            for blocker in &plan.blockers {
                judged.reasons.push(Reason {
                    code: blocker.code,
                    message: blocker.message.clone(),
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
    judged
}

fn activity_reasons(
    seen: &Activity,
    idle_for: Option<Duration>,
    idle: Duration,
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
    if !seen.process_scan {
        reasons.push(Reason::unknown(
            "stale/process-scan-unavailable",
            "the processes using it could not be listed (no /proc)".to_string(),
        ));
    }
    if !seen.unreadable_processes.is_empty() {
        let shown: Vec<String> = seen
            .unreadable_processes
            .iter()
            .take(6)
            .map(|(pid, command)| format!("{command} {pid}"))
            .collect();
        reasons.push(Reason::unknown(
            "stale/process-unreadable",
            format!(
                "{} of your processes do not allow inspection, so whether they use this tree cannot be told ({}); --sudo-scan reads them through sudo -n",
                seen.unreadable_processes.len(),
                shown.join(", ")
            ),
        ));
    }
    if seen.foreign_owned > 0 {
        let sample: Vec<String> = seen
            .foreign_sample
            .iter()
            .map(|(path, uid)| format!("{path} (uid {uid})"))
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
    match (idle_for, &seen.newest_change) {
        (Some(quiet), Some((_, path))) if quiet < idle => reasons.push(Reason::skip(
            "stale/recent-change",
            format!(
                "changed {} ago ({path}); idle needs {}",
                age(quiet),
                age(idle)
            ),
        )),
        (None, Some((_, path))) => reasons.push(Reason::skip(
            "stale/recent-change",
            format!("{path} has a change time in the future"),
        )),
        _ => {}
    }
}

/// The `ws reclaim --stale --dry-run --json` document (schema 1):
///
/// ```text
/// { "schema": 1, "action": "stale", "dry_run": true,
///   "idle_seconds": n, "released_only": bool, "damaged_registry_files": n,
///   "workspaces": [ {
///       "workspace": { <registry record without marker_nonce> },
///       "verdict": "candidate" | "skip" | "cannot_tell",
///       "reasons": [ { "code", "message", "cannot_tell" } ],
///       "idle_seconds": n | null,
///       "newest_change": { "at", "path" } | null,
///       "holders": [ { "pid", "command", "how", "path" } ],
///       "uninspectable": [ { "pid", "command" } ],
///       "plan_verdict": "ok" | "refused" | "cannot_tell" | null,
///       "saves": { "files", "bytes" } | null,
///       "frees": { "files", "bytes" } | null } ],
///   "totals": { "candidates", "skipped", "cannot_tell", "saves_bytes", "frees_bytes" } }
/// ```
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
            "skip" => skipped += 1,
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

fn stale_lines(judged: &[Judged], idle: Duration, damaged: usize) -> Vec<String> {
    let mut lines = vec![format!(
        "ws reclaim --stale (dry run): {} workspaces, idle means no change for {}",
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
                let label = if verdict == "skip" { "SKIP" } else { "????" };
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
    lines.push(format!(
        "{candidates} would be taken, freeing {} of build output now; their saved files would wait in quarantine first. Nothing was changed.",
        bytes(frees as f64)
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_need_a_number_and_a_unit() {
        assert_eq!(parse_age("24h"), Some(Duration::from_secs(86_400)));
        assert_eq!(parse_age("0s"), Some(Duration::ZERO));
        assert_eq!(parse_age("90m"), Some(Duration::from_secs(5_400)));
        assert_eq!(parse_age("7d"), Some(Duration::from_secs(604_800)));
        for bad in ["", "24", "h", "1.5h", "-1h", "24hours", "2w", " 1h"] {
            assert_eq!(parse_age(bad), None, "{bad}");
        }
        assert_eq!(parse_age("99999999999999999999d"), None);
    }

    #[test]
    fn ages_read_as_the_two_largest_units() {
        assert_eq!(age(Duration::from_secs(40)), "40s");
        assert_eq!(age(Duration::from_secs(5 * 60 + 3)), "5m 3s");
        assert_eq!(age(Duration::from_secs(5 * 3600 + 12 * 60)), "5h 12m");
        assert_eq!(age(Duration::from_secs(3 * 86_400 + 4 * 3600)), "3d 4h");
    }
}

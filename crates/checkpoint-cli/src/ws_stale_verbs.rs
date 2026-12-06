//! `ckpt ws release` and `ckpt ws reclaim --stale` (docs/HAZARDS.md,
//! "Agent-box reclaim").
//!
//! ```text
//! ckpt ws release <name|id|path> [--undo] [--store <dir>] [--json]
//! ckpt ws reclaim --stale (--dry-run | --yes) [--idle <age>] [--grace <age>]
//!                 [--released-only] [--sudo-scan] [--purge-only]
//!                 [--store <dir>] [--json]
//! ckpt ws reclaim <name|id|path> --move-back [--store <dir>] [--json]
//! ```
//!
//! `ws release` records that the agent or person that owns a workspace is
//! done with it, the strongest activity evidence the stale reclaim has;
//! `--undo` takes it back. It changes the registry record only.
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

use checkpoint_format::error::{refusal, CheckpointError};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_workspace::activity::{self, Activity};
use checkpoint_workspace::reclaim::{
    self, public_record, Plan, ReclaimOptions, StaleOptions, VcsReclaim,
};
use checkpoint_workspace::registry::{
    liveness, Record, Registry, STATE_HELD, STATE_QUARANTINED, STATE_READY,
};
use checkpoint_workspace::session::{self, ScopeState};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store, CliError};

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
    // Taking a release back also takes back the release an ended session
    // implies (PR #37 review, finding 2).
    if undo {
        if let Some(current) = &record.session {
            if session::session_state(current) == ScopeState::Ended {
                registry.clear_ended_session(&record.workspace_id, &current.unit)?;
            }
        }
    }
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
    /// A workspace a stale reclaim already took: `quarantined` (waiting),
    /// `due` (its purge may run) or `held`; or `approve`: everything but a
    /// release says it may be taken.
    stage: Option<&'static str>,
    /// Its `ws run` session's scope, which systemd shows has ended: the
    /// workspace counts as released, and an acting run records that.
    ended_session: Option<String>,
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
    if dry_run && yes {
        return Err(usage(
            "--dry-run and --yes contradict each other: --dry-run changes nothing",
            "--dry-run --yes".to_string(),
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
    let sudo_scan = parsed.flag_bool("sudo-scan");
    // Only finish quarantines that exist (a timer's run): no new tree is taken.
    let purge_only = parsed.flag_bool("purge-only");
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
    if !yes {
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
    let stale = StaleOptions {
        grace,
        sudo_scan,
        released_only,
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
        let held = registry
            .reclaim_lock(&j.record.workspace_id)
            .and_then(|lock| unchanged_since_judged(&registry, &j.record).map(|()| lock));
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
                            .and_then(|plan| reclaim::execute(&registry, &ident, plan))
                    }
                    // "interrupted"
                    _ => reclaim::plan(&registry, j.record.clone(), &STALE_PLAN)
                        .and_then(|plan| reclaim::quarantine(&registry, &ident, plan, &stale)),
                }
            }
        };
        let mut row = JsonObject::new();
        row.set("workspace", JsonValue::from(name.as_str()));
        row.set("action", JsonValue::from(action));
        match result {
            Ok(report) => {
                // What the record now says, never what was intended.
                let done = match report.record.state.as_str() {
                    "quarantined" => "quarantined",
                    "reclaimed" if action == "purge" => "purged",
                    other => {
                        any_unknown = true;
                        lines.push(format!(
                            "  UNEXPECTED  {name}: the {action} ended with the workspace {other}"
                        ));
                        "unexpected"
                    }
                };
                row.set("result", JsonValue::from(done));
                row.set("bytes_freed", count(report.bytes_freed));
                row.set(
                    "rescue_checkpoint",
                    report
                        .rescue_checkpoint
                        .as_deref()
                        .map_or(JsonValue::Null, JsonValue::from),
                );
                let due = report
                    .record
                    .reclaim
                    .as_ref()
                    .and_then(|i| i.due_at.clone())
                    .unwrap_or_default();
                lines.push(if done == "purged" {
                    format!(
                        "  PURGED      {name}: matched its rescue and was deleted ({} freed)",
                        bytes(report.bytes_freed as f64)
                    )
                } else {
                    format!(
                        "  QUARANTINED {name}: {} of build output freed; the rest waits until {due}",
                        bytes(report.bytes_freed as f64)
                    )
                });
            }
            Err(err) => {
                let result = match err.code {
                    "ws/stale-held" => "held",
                    "ws/cannot-tell" => "cannot_tell",
                    _ => "refused",
                };
                // An interrupted restore in the tree needs a person: never exit 0 (R20).
                any_unknown |= result == "cannot_tell" || err.code == "ws/restore-interrupted-here";
                row.set("result", JsonValue::from(result));
                row.set("code", JsonValue::from(err.code));
                row.set("message", JsonValue::from(err.message.as_str()));
                lines.push(format!(
                    "  {:<11} {name}: {}: {}",
                    result.to_uppercase(),
                    err.code,
                    err.message
                ));
            }
        }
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
    emit(parsed, &doc, &lines, stdout)?;
    Ok(if any_unknown { 3 } else { 0 })
}

// ---------------------------------------------------------------------
// ws run <ws> -- <command...>
// ---------------------------------------------------------------------

/// Start `command` in the workspace's tree inside a systemd user scope of
/// its own (docs/HAZARDS.md, Agent sessions). The command owns stdin,
/// stdout and stderr; ckpt's own lines go to stderr. Exits with the
/// command's exit code (1 when it was killed by a signal).
pub(crate) fn cmd_ws_run(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let _ = stdout;
    let selector = match parsed.positional.len() {
        2 => parsed.positional[1].as_str(),
        n if n < 2 => {
            return Err(usage(
                "ws run takes the workspace and then, after --, the command to run in it",
                String::new(),
            ))
        }
        _ => {
            return Err(usage(
                "ws run takes one workspace; put the command after --",
                parsed.positional[2..].join(" "),
            ))
        }
    };
    if parsed.rest.is_empty() {
        return Err(usage(
            "ws run needs the command to run after -- (for example: ckpt ws run agent-2 -- codex)",
            String::new(),
        ));
    }
    let opened = resolve_store(parsed)?;
    let registry = Registry::open(&opened.root);
    let record = registry.resolve(selector)?;
    // The tree must still be this workspace's (PR #37 review, finding 6).
    // (A workspace that is not ready is refused below, naming its way out.)
    if record.state == STATE_READY && !liveness(&record).is_ok() {
        return Err(refusal(
            "ws/marker-mismatch",
            format!(
                "{} is not the tree registered as {} (missing, moved or its marker does not agree); see `ckpt ws list`",
                record.path, record.name
            ),
            JsonObject::new(),
        )
        .into());
    }
    session::user_systemd().map_err(|why| {
        refusal(
            "ws/run-unsupported",
            format!("ws run needs a user systemd to keep the session's processes together: {why}"),
            JsonObject::new(),
        )
    })?;
    // The command's arguments, the start marker's path included, must reach
    // it as given: a systemd-run that expands `$NAME` is told not to.
    let verbatim = session::systemd_run_verbatim_args().map_err(|why| {
        refusal(
            "ws/run-unsupported",
            format!("whether systemd-run passes the command's arguments on as given cannot be told: {why}"),
            JsonObject::new(),
        )
    })?;
    // An earlier session must be shown to have ended before a new one.
    let ended = match &record.session {
        None => None,
        Some(earlier) => match session::session_state(earlier) {
            ScopeState::Ended => Some(earlier.unit.clone()),
            ScopeState::Running { .. } => {
                return Err(refusal(
                    "ws/session-active",
                    format!(
                        "{} already has a session running ({}); one at a time",
                        record.name, earlier.unit
                    ),
                    JsonObject::new(),
                )
                .into())
            }
            ScopeState::CannotTell(why) => {
                return Err(refusal(
                    "ws/cannot-tell",
                    format!(
                        "whether {}'s earlier session ended cannot be told: {why}",
                        record.name
                    ),
                    JsonObject::new(),
                )
                .into())
            }
        },
    };
    let released_before = record.released_at.clone();
    let unit = session::new_unit(&record.workspace_id)?;
    // The runner (this process) keeps the session live from now until its
    // command returns, before systemd has created the scope (finding 1).
    let record = registry.begin_session(
        &record.workspace_id,
        &unit,
        session::own_identity(),
        ended.as_deref(),
    )?;
    // Proof that the scope ran the command: written inside the scope, just
    // before the command is exec'd, only once it is found (finding 3).
    let started = opened
        .root
        .join(checkpoint_workspace::registry::REGISTRY_DIR)
        .join(format!(".{unit}.started"));
    let _ = std::fs::remove_file(&started);
    sweep_start_markers(&opened.root);
    let child = std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect"])
        .args(&verbatim)
        .arg(format!("--unit={unit}"))
        .args(["--", "/bin/sh", "-c", START_WRAPPER])
        .arg(&started)
        .args(&parsed.rest)
        .current_dir(&record.path)
        .spawn();
    // The marker is looked for WHILE the command runs and removed the moment
    // it is seen, so only a marker whose ckpt died ever grows old enough to
    // be swept (PR #37 re-review: a swept live marker read as "never
    // started").
    let mut began = false;
    let status = child.and_then(|mut child| loop {
        if !began && std::fs::symlink_metadata(&started).is_ok() {
            began = true;
            let _ = std::fs::remove_file(&started);
        }
        if let Some(status) = child.try_wait()? {
            if !began && std::fs::symlink_metadata(&started).is_ok() {
                began = true;
                let _ = std::fs::remove_file(&started);
            }
            break Ok(status);
        }
        std::thread::sleep(Duration::from_millis(if began { 200 } else { 20 }));
    });
    // Never abandon a session whose scope still holds processes, whatever
    // the marker says. A marker seen is a command started, whatever its
    // exit status: a shell whose last command was not found exits 127 too.
    // The wrapper refuses what it can tell would not run (not found, not an
    // executable file, a missing interpreter) before writing the marker.
    let scope_after = session::settled_scope_state(&unit);
    let not_started = scope_after == ScopeState::Ended && !began;
    let status = match status {
        Ok(status) if !not_started => status,
        // Waiting on the command failed while its scope still runs: the
        // session goes on, and is never abandoned (re-review residual).
        Err(err) if scope_after != ScopeState::Ended => {
            return Err(refusal(
                "ws/run-failed",
                format!(
                    "waiting on the command failed ({err}); its session goes on in {unit} and is released when it ends"
                ),
                JsonObject::new(),
            )
            .into());
        }
        other => {
            // The command never ran: nothing is recorded, and the release
            // the session replaced is put back.
            let _ = registry.abandon_session(&record.workspace_id, &unit, released_before);
            return match other {
                Ok(status) => {
                    eprintln!(
                        "ckpt: {}: the command did not start; nothing was recorded",
                        record.name
                    );
                    Ok(status.code().unwrap_or(1))
                }
                Err(err) => Err(refusal(
                    "ws/run-failed",
                    format!("systemd-run could not be started: {err}; nothing was recorded"),
                    JsonObject::new(),
                )
                .into()),
            };
        }
    };
    match scope_after {
        ScopeState::Ended => {
            let _ = registry.end_session(&record.workspace_id, &unit);
            eprintln!("ckpt: {} released: its session ended", record.name);
        }
        ScopeState::Running { processes } => eprintln!(
            "ckpt: {}'s session goes on: {processes} process(es) still in {unit}; it is released when they end",
            record.name
        ),
        ScopeState::CannotTell(why) => eprintln!(
            "ckpt: whether {}'s session ended cannot be told ({why}); a later stale reclaim looks again",
            record.name
        ),
    }
    Ok(status.code().unwrap_or(1))
}

/// What the scope runs: `/bin/sh -c START_WRAPPER <marker> <command...>`.
/// It writes the marker just before it execs the command, and only once it
/// has found the command and, for a file, seen that it is executable and
/// that a `#!` interpreter it names is too. A failed `exec` cannot be told
/// from the command's own exit status (both are 126 or 127), so what the
/// shell can tell will not run is refused before the marker, and a marker
/// seen means the command started.
///
/// systemd-run is told not to expand `$NAME` in its arguments where it would
/// (see `session::systemd_run_verbatim_args`); the script uses positional
/// parameters only (`$0`, `$1`.., `$@`) all the same.
const START_WRAPPER: &str = r##"set -- "$(command -v "$1")" "$@"
[ -n "$1" ] || { echo "ckpt ws run: $2: command not found" >&2; exit 127; }
case $1 in
*/*)
  [ -f "$1" ] && [ -x "$1" ] || { echo "ckpt ws run: $2: not an executable file" >&2; exit 126; }
  if [ "$(dd if="$1" bs=2 count=1 2>/dev/null)" = "#!" ]; then
    set -- "$(sed -n '1s/^#![[:blank:]]*\([^[:blank:]]*\).*/\1/p' "$1")" "$@"
    [ -f "$1" ] && [ -x "$1" ] || { echo "ckpt ws run: $3: its interpreter $1 cannot be run" >&2; exit 126; }
    shift
  fi
  ;;
esac
shift
: > "$0" && exec "$@""##;

/// Start markers left by a `ws run` that was killed are older than any
/// start-up: remove those over an hour old (clutter; the registry ignores
/// them).
fn sweep_start_markers(store: &Path) {
    let dir = store.join(checkpoint_workspace::registry::REGISTRY_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !(name.starts_with(".ckpt-ws-") && name.ends_with(".scope.started")) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(60 * 60));
        if old {
            let _ = std::fs::remove_file(entry.path());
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
    // Not while any reclaim of the workspace runs (HAZARDS H170); the record
    // read again under the lock.
    let _lock = registry.reclaim_lock(&record.workspace_id)?;
    let record = registry.resolve(&record.workspace_id)?;
    let record = reclaim::move_back(&registry, record)?;
    let mut doc = JsonObject::new();
    doc.set("schema", JsonValue::Int(SCHEMA));
    doc.set("action", JsonValue::from("moved-back"));
    doc.set("workspace", JsonValue::Object(public_record(&record)));
    emit(
        parsed,
        &JsonValue::Object(doc),
        &[format!(
            "moved {} back to {}: it is a ready workspace again (its ignored output, freed in quarantine, is not restored)",
            record.name, record.path
        )],
        stdout,
    )?;
    Ok(0)
}

/// Refuse `ws/stale-changed` when the record of `judged` is no longer the one
/// that was judged (another run acted on it between the report and the lock).
fn unchanged_since_judged(registry: &Registry, judged: &Record) -> Result<(), CheckpointError> {
    let now = registry.resolve(&judged.workspace_id)?;
    let key = |r: &Record| {
        (
            r.state.clone(),
            r.marker_nonce.clone(),
            r.reclaim
                .as_ref()
                .map(|i| (i.op.clone(), i.phase.clone(), i.delete_started)),
        )
    };
    if key(&now) == key(judged) {
        return Ok(());
    }
    Err(refusal(
        "ws/stale-changed",
        format!(
            "{} changed after it was judged (it is {} now: another run acted on it); nothing \
             was written",
            judged.name, now.state
        ),
        JsonObject::new(),
    ))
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
    };
    if record.state == STATE_QUARANTINED || record.state == STATE_HELD {
        let info = record.reclaim.as_ref();
        let due_at = info.and_then(|i| i.due_at.clone()).unwrap_or_default();
        if record.state == STATE_HELD {
            judged.stage = Some("held");
            judged.reasons.push(Reason::skip(
                "ws/stale-held",
                format!(
                    "held in {}: {}; `ckpt ws reclaim {} --move-back` returns it",
                    info.map_or("", |i| i.trash_path.as_str()),
                    info.and_then(|i| i.note.as_deref())
                        .unwrap_or("no reason recorded"),
                    record.name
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
                "it has not been released: `ckpt ws release {}` approves it",
                record.name
            ),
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
    match reclaim::plan(registry, record.clone(), &STALE_PLAN) {
        Ok(Plan::Fresh(plan)) => {
            judged.plan_verdict = Some(plan.verdict());
            let (saved_files, saved_bytes) = plan.saved_totals();
            if let Some(status) = &plan.status {
                let ignored = &status.classification.ignored;
                judged.sizes = Some((saved_files, saved_bytes, ignored.files, ignored.bytes));
            }
            for blocker in &plan.blockers {
                // The plan's own text offers --keep-branch, which a stale
                // run does not take.
                let message = match (&plan.vcs, blocker.code) {
                    (VcsReclaim::Git(git), "ws/unpushed-commits") => format!(
                        "{} commit(s) on {} are not on any remote, and a stale reclaim never \
                         keeps a branch: push them, or reclaim it by hand with \
                         `ckpt ws reclaim {} --keep-branch`",
                        git.unpushed_head,
                        git.branch
                            .as_deref()
                            .map_or("its detached HEAD".to_string(), |b| format!("branch {b}")),
                        record.name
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
    // (c): everything but a release says it may go. `ws release` approves.
    if judged.reasons.len() == 1 && judged.reasons[0].code == "stale/not-released" {
        judged.stage = Some("approve");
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
///   "totals": { "candidates", "skipped", "cannot_tell", "saves_bytes", "frees_bytes" } }
/// ```
///
/// With `--yes`, `dry_run` is false and the document adds `grace_seconds`
/// and `actions`: `[ { "workspace", "action": "quarantine" | "purge",
/// "result": "quarantined" | "purged" | "held" | "cannot_tell" | "refused",
/// "bytes_freed"?, "rescue_checkpoint"?, "code"?, "message"? } ]`.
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

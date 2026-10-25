//! Rescue-head retention: GC closes (deletes the NAME of) the oldest rescue
//! heads beyond a bound.
//!
//! Every overwrite/rewind/restore/load mints a rescue head and every head is
//! a permanent GC root, so without a bound an always-on agent fleet grows a
//! store forever. The bound is deliberately narrow:
//!
//! * only heads that carry the persisted `rescue: true` stamp are ever
//!   closed — a legacy `pre-*` head without the stamp is REPORTED as outside
//!   the bound and never touched (a name that merely looks like a rescue
//!   head is not evidence that it is one);
//! * a promoted head is a user's durable pin, the current head is where the
//!   user stands, and a head named by an in-flight restore intent is that
//!   restore's only way back: none of them is closed, and none of them
//!   counts against the limit;
//! * closing deletes the head FILE only. Every checkpoint it reached stays
//!   until no root (heads, journal snapshots inside the horizon, …) reaches
//!   it, and only then does the ordinary sweep take the bytes.
//!
//! ORDER OF EFFECTS (the reason closing runs BEFORE the mark): the overflow
//! set is planned first, each decision is made durable in the run's
//! `heads.jsonl` BEFORE any head is touched, then each head is re-checked
//! under the held authority and removed through the witnessed
//! stage-then-finish transition, with a progress row after each. Only then
//! is the reachability mark taken — from the heads that actually exist. A
//! mark taken from a hypothetical "these heads are closed" would let the
//! sweep delete bytes of a head whose close was skipped (tip moved, promoted
//! since plan), which is exactly the data-loss shape GC exists to refuse.
//! The read-only dry run does simulate the closing (see
//! `StoreReader::roots_closing`) so its "would free" numbers are honest.
//!
//! WORKSPACE RESCUES ARE A SEPARATE CLASS. `ckpt ws reclaim` stamps the head
//! that holds a reclaimed workspace's last state with `rescue: true` AND a
//! string `workspace` field (the workspace id), plus `reclaimed_at`. Those
//! heads never count against the store-wide bound above: reclaiming hundreds
//! of workspaces must not push an unexpired rescue out. Each is kept until
//! it is older than `retention.workspace_rescue_days` (default 30; age runs
//! from `reclaimed_at`, falling back to `updated_at`), then closed by the
//! same decision-first, witnessed removal as any other rescue head. A
//! workspace head without the `rescue` stamp is a live workspace's save line
//! and is never touched. Promotion, the current head and an in-flight
//! restore exempt a workspace rescue exactly as they do any other.

use checkpoint_format::error::refusal;
use checkpoint_format::heads::head_filename;
use checkpoint_format::{
    iso_ms_utc, js_truthy, parse_iso_ms_utc, parse_json, parse_plain_json, CheckpointError,
    JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, PlatformRootedDir};
use checkpoint_history::heads::CurrentHead;
use checkpoint_history::StoreReader;

use super::receipts::{append_row, write_rows, PendingRun, RECEIPT_BUDGET};

/// Where one run's head-closing receipts live: decision rows first, then
/// one progress row per head. Append-only within the run.
const HEADS_FILE: &str = "heads.jsonl";

/// Staged (witnessed) head removals live beside, never inside, the object
/// `removals/` directory: pending-run recovery treats every entry of
/// `removals/` as a canonical-object transition and refuses on a stranger.
const HEAD_REMOVALS_DIR: &str = "head-removals";

const INTENT_FILE: &str = "restore/restore-intent.json";

/// Why a head is planned for closing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseKind {
    /// Beyond the store-wide count bound.
    Count,
    /// A workspace rescue older than the retention age.
    Age,
}

impl CloseKind {
    fn as_str(self) -> &'static str {
        match self {
            CloseKind::Count => "count",
            CloseKind::Age => "age",
        }
    }
}

pub(crate) struct CloseCandidate {
    pub name: String,
    pub checkpoint_id: String,
    pub created_at: String,
    pub kind: CloseKind,
}

pub(crate) struct OutsideBound {
    pub name: String,
    pub reason: &'static str,
}

pub(crate) struct RescuePlan {
    pub limit: u64,
    /// The age bound for workspace rescues, in days.
    pub workspace_days: u64,
    /// Workspace rescues subject to the age bound (exempt ones are not
    /// counted here: they sit in `stamped`).
    pub workspace_stamped: usize,
    /// Of those, the ones younger than the bound, so kept.
    pub workspace_retained: usize,
    /// Every head carrying the stamp, exempt ones included.
    pub stamped: usize,
    /// Stamped heads that count against the limit.
    pub bounded: usize,
    /// Oldest first; exactly `bounded - limit` long when over the limit.
    pub close: Vec<CloseCandidate>,
    pub outside_bound: Vec<OutsideBound>,
}

pub(crate) struct Skipped {
    pub name: String,
    pub checkpoint_id: String,
    pub reason: &'static str,
}

#[derive(Default)]
pub(crate) struct RescueOutcome {
    pub closed: Vec<(String, String)>,
    pub skipped: Vec<Skipped>,
}

fn head_rel(name: &str) -> Result<String, CheckpointError> {
    Ok(format!("heads/{}", head_filename(name)?))
}

fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// The head an in-flight restore names as its rescue, if any. An intent
/// that exists and cannot be read propagates: `roots` would refuse the same
/// store, and a plan made blind to it could close the restore's way back.
fn intent_rescue_heads(authority: &PlatformRootedDir) -> Result<Vec<String>, CheckpointError> {
    let Some(bytes) = authority.read_file_bounded(INTENT_FILE, ByteBudget::RESTORE_INTENT)? else {
        return Ok(Vec::new());
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        refusal(
            "json/invalid-utf8",
            "input is not valid UTF-8",
            JsonObject::from([("path", JsonValue::from(INTENT_FILE))]),
        )
    })?;
    let intent = parse_json(text)?;
    let mut heads: Vec<String> = intent
        .as_object()
        .and_then(|object| object.get("rescue_head"))
        .filter(|value| js_truthy(value))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .into_iter()
        .collect();
    // AN OPEN RESTORE ALSO NAMES THE RESCUE HEADS OF EVERY `--continue` /
    // `--abort` PASS THAT FOLLOWED: the tree as it was just before each, with
    // whatever the person changed while the restore was wedged. Closing one
    // would take away the only copy of those changes.
    let open = intent
        .as_object()
        .and_then(|object| object.get("phase"))
        .and_then(JsonValue::as_str)
        .is_none_or(|phase| phase != "complete");
    if open {
        // MUTANT:gc-drop-later-rescue-heads
        if let Some(JsonValue::Array(later)) = intent
            .as_object()
            .and_then(|object| object.get("lineage"))
            .and_then(JsonValue::as_object)
            .and_then(|lineage| lineage.get("later_rescues"))
        {
            for note in later {
                if let Some(head) = note
                    .as_object()
                    .and_then(|note| note.get("rescue_head"))
                    .and_then(JsonValue::as_str)
                {
                    heads.push(head.to_string());
                }
            }
        }
    }
    Ok(heads)
}

fn current_name(store: &StoreReader) -> Result<Option<String>, CheckpointError> {
    match store
        .heads
        .current()
        .map_err(|error| error.into_checkpoint("read the current head for rescue retention"))?
    {
        CurrentHead::Name(name) => Ok(name.as_str().map(str::to_string)),
        CurrentHead::Absent | CurrentHead::NoName => Ok(None),
    }
}

const DAY_MS: f64 = 86_400_000.0;

/// When a workspace rescue began its retention: `reclaimed_at`, else
/// `updated_at`, else `created_at`, as epoch milliseconds. `None` when the
/// first of them present does not parse: an age that cannot be read is never
/// guessed.
fn workspace_rescue_since(object: &JsonObject) -> Option<f64> {
    ["reclaimed_at", "updated_at", "created_at"]
        .iter()
        .find_map(|key| object.get(key).and_then(JsonValue::as_str))
        .and_then(parse_iso_ms_utc)
        .map(|ms| ms as f64)
}

/// Decide which rescue heads exceed `limit` (the store-wide count bound,
/// ordinary rescues only) and which workspace rescues are older than
/// `workspace_days` at `now_ms`. Pure observation: used by the read-only dry
/// run and, inside the held lock, by the real run.
#[cfg(test)]
pub(crate) fn plan(
    authority: &PlatformRootedDir,
    store: &StoreReader,
    limit: u64,
    workspace_days: u64,
    now_ms: f64,
) -> Result<RescuePlan, CheckpointError> {
    plan_with_pins(
        authority,
        store,
        limit,
        workspace_days,
        now_ms,
        &std::collections::BTreeSet::new(),
    )
}

pub(crate) fn plan_with_pins(
    authority: &PlatformRootedDir,
    store: &StoreReader,
    limit: u64,
    workspace_days: u64,
    now_ms: f64,
    pinned_ids: &std::collections::BTreeSet<String>,
) -> Result<RescuePlan, CheckpointError> {
    let listed = store
        .heads
        .list()
        .map_err(|error| error.into_checkpoint("list heads for rescue retention"))?;
    let current = current_name(store)?;
    let in_flight = intent_rescue_heads(authority)?;
    let mut stamped = 0_usize;
    let mut workspace_stamped = 0_usize;
    let mut workspace_retained = 0_usize;
    let mut outside_bound = Vec::new();
    let mut eligible: Vec<CloseCandidate> = Vec::new();
    let mut aged: Vec<CloseCandidate> = Vec::new();
    for head in &listed {
        let Some(object) = head.as_object() else {
            continue;
        };
        // `list` has already refused a non-string name.
        let Some(name) = object.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        if object.get("rescue") != Some(&JsonValue::Bool(true)) {
            if name.starts_with("pre-") {
                outside_bound.push(OutsideBound {
                    name: name.to_string(),
                    reason: "unstamped-legacy",
                });
            }
            continue;
        }
        stamped += 1;
        if object.get("promoted").is_some_and(js_truthy)
            || current.as_deref() == Some(name)
            || in_flight.iter().any(|head| head == name)
            || object
                .get("checkpoint_id")
                .and_then(JsonValue::as_str)
                .is_some_and(|id| pinned_ids.contains(id))
        {
            continue;
        }
        let is_workspace = object
            .get("workspace")
            .and_then(JsonValue::as_str)
            .is_some_and(|id| !id.is_empty());
        if is_workspace {
            workspace_stamped += 1;
            stamped -= 1;
            // (A pinned, current or in-flight head was exempted above, the
            // same way as an ordinary rescue.)
            let (Some(checkpoint_id), Some(created_at), Some(since)) = (
                object
                    .get("checkpoint_id")
                    .and_then(JsonValue::as_str)
                    .filter(|id| !id.is_empty()),
                object.get("created_at").and_then(JsonValue::as_str),
                workspace_rescue_since(object),
            ) else {
                outside_bound.push(OutsideBound {
                    name: name.to_string(),
                    reason: "malformed-head",
                });
                continue;
            };
            if now_ms - since > workspace_days as f64 * DAY_MS {
                aged.push(CloseCandidate {
                    name: name.to_string(),
                    checkpoint_id: checkpoint_id.to_string(),
                    created_at: created_at.to_string(),
                    kind: CloseKind::Age,
                });
            } else {
                workspace_retained += 1;
            }
            continue;
        }
        let (Some(checkpoint_id), Some(created_at)) = (
            object
                .get("checkpoint_id")
                .and_then(JsonValue::as_str)
                .filter(|id| !id.is_empty()),
            object.get("created_at").and_then(JsonValue::as_str),
        ) else {
            // A stamped head whose age or tip cannot be read has no honest
            // place in an age ordering: leave it, say so.
            outside_bound.push(OutsideBound {
                name: name.to_string(),
                reason: "malformed-head",
            });
            continue;
        };
        eligible.push(CloseCandidate {
            name: name.to_string(),
            checkpoint_id: checkpoint_id.to_string(),
            created_at: created_at.to_string(),
            kind: CloseKind::Count,
        });
    }
    let bounded = eligible.len();
    // Oldest first: created_at, then name (both UTF-16 order, the store's
    // one comparator, so the choice is the same on every platform).
    eligible.sort_by(|a, b| {
        utf16_cmp(&a.created_at, &b.created_at).then_with(|| utf16_cmp(&a.name, &b.name))
    });
    let overflow = bounded.saturating_sub(limit as usize);
    eligible.truncate(overflow);
    aged.sort_by(|a, b| {
        utf16_cmp(&a.created_at, &b.created_at).then_with(|| utf16_cmp(&a.name, &b.name))
    });
    eligible.extend(aged);
    Ok(RescuePlan {
        limit,
        workspace_days,
        workspace_stamped,
        workspace_retained,
        stamped,
        bounded,
        close: eligible,
        outside_bound,
    })
}

fn decision_row(run: &str, plan: &RescuePlan, rank: usize, row: &CloseCandidate) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        (
            "record_type",
            JsonValue::from("checkpoint-gc-head-decision"),
        ),
        ("run", JsonValue::from(run)),
        ("head", JsonValue::from(row.name.as_str())),
        ("checkpoint_id", JsonValue::from(row.checkpoint_id.as_str())),
        ("created_at", JsonValue::from(row.created_at.as_str())),
        ("verdict", JsonValue::from("close")),
        (
            "reason",
            JsonValue::from(match row.kind {
                CloseKind::Count => {
                    "rescue head beyond the retention bound; only its name is removed, its checkpoints stay until no root reaches them"
                }
                CloseKind::Age => {
                    "workspace rescue older than the retention age; only its name is removed, its checkpoints stay until no root reaches them"
                }
            }),
        ),
        ("kind", JsonValue::from(row.kind.as_str())),
        ("limit", JsonValue::Int(plan.limit as i64)),
        ("rank", JsonValue::Int(rank as i64)),
        ("rescue_heads_counted", JsonValue::Int(plan.bounded as i64)),
    ]))
}

fn progress_row(
    run: &str,
    name: &str,
    checkpoint_id: &str,
    outcome: &str,
    reason: Option<&str>,
    at: f64,
) -> JsonValue {
    let mut row = JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-head-closed")),
        ("run", JsonValue::from(run)),
        ("head", JsonValue::from(name)),
        ("checkpoint_id", JsonValue::from(checkpoint_id)),
        ("outcome", JsonValue::from(outcome)),
    ]);
    if let Some(reason) = reason {
        row.set("reason", JsonValue::from(reason));
    }
    row.set("at", JsonValue::from(iso_ms_utc(at as i64)));
    JsonValue::Object(row)
}

/// Close the planned heads: receipts first, then one witnessed removal each.
pub(crate) fn close(
    authority: &PlatformRootedDir,
    store: &StoreReader,
    run: &str,
    plan: &RescuePlan,
    now: fn() -> f64,
) -> Result<RescueOutcome, CheckpointError> {
    let mut outcome = RescueOutcome::default();
    if plan.close.is_empty() {
        return Ok(outcome);
    }
    authority.revalidate_binding()?;
    let run_dir = format!("gc/{run}");
    authority.ensure_dir_all(&run_dir)?;
    authority.ensure_dir_all(&format!("{run_dir}/{HEAD_REMOVALS_DIR}"))?;
    let heads_rel = format!("{run_dir}/{HEADS_FILE}");
    // THE DECISIONS ARE DURABLE BEFORE ANY HEAD IS TOUCHED.
    let rows: Vec<JsonValue> = plan
        .close
        .iter()
        .enumerate()
        .map(|(rank, row)| decision_row(run, plan, rank, row))
        .collect();
    write_rows(authority, &heads_rel, &rows)?;
    crate::seam::crash_point("gc:head-decisions-written-none-closed");

    for row in &plan.close {
        authority.revalidate_binding()?;
        let verdict = close_one(authority, store, run, row)?;
        let (label, reason) = match &verdict {
            Ok(()) => {
                crate::seam::crash_point("gc:head-removed-progress-unwritten");
                ("closed", None)
            }
            Err(reason) => ("skipped", Some(*reason)),
        };
        append_row(
            authority,
            &heads_rel,
            progress_row(run, &row.name, &row.checkpoint_id, label, reason, now()),
        )?;
        match verdict {
            Ok(()) => outcome
                .closed
                .push((row.name.clone(), row.checkpoint_id.clone())),
            Err(reason) => outcome.skipped.push(Skipped {
                name: row.name.clone(),
                checkpoint_id: row.checkpoint_id.clone(),
                reason,
            }),
        }
    }
    Ok(outcome)
}

/// Re-check one planned head under the held authority and remove it.
/// `Ok(Err(reason))` is a recorded skip; `Err` is a refusal that stops the
/// run (the decisions are already durable, so a rerun resumes).
///
/// The bytes inspected are read THROUGH the witness — the very inode the
/// removal will move — so a head rewritten between the check and the
/// removal cannot be removed on the strength of its predecessor's content;
/// `stage_witnessed_removal` additionally refuses if the name no longer
/// denotes the witnessed file.
fn close_one(
    authority: &PlatformRootedDir,
    store: &StoreReader,
    run: &str,
    row: &CloseCandidate,
) -> Result<Result<(), &'static str>, CheckpointError> {
    let rel = head_rel(&row.name)?;
    let Some(witness) = authority.witness_regular_file(&rel)? else {
        return Ok(Err("already-absent"));
    };
    let bytes = witness.read_bounded(ByteBudget::HEAD.bytes)?;
    let Some(head) = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| parse_plain_json(text).ok())
        .and_then(JsonValue::into_object)
    else {
        return Ok(Err("unreadable"));
    };
    if head.get("checkpoint_id").and_then(JsonValue::as_str) != Some(row.checkpoint_id.as_str()) {
        return Ok(Err("tip-moved"));
    }
    if head.get("promoted").is_some_and(js_truthy) {
        return Ok(Err("promoted"));
    }
    if head.get("rescue") != Some(&JsonValue::Bool(true)) {
        return Ok(Err("not-a-rescue-head"));
    }
    if current_name(store)?.as_deref() == Some(row.name.as_str()) {
        return Ok(Err("current"));
    }
    if intent_rescue_heads(authority)?
        .iter()
        .any(|head| head == &row.name)
    {
        return Ok(Err("in-flight-restore"));
    }
    let staged_rel = format!("gc/{run}/{HEAD_REMOVALS_DIR}/{}", head_filename(&row.name)?);
    let staged = match authority.stage_witnessed_removal(&rel, &staged_rel, &witness) {
        Ok(Some(staged)) => staged,
        Ok(None) => return Ok(Err("already-absent")),
        Err(error) if error.code == "fs/file-identity-changed" => {
            return Ok(Err("replaced-since-plan"));
        }
        Err(error) => return Err(error),
    };
    if let Err(error) = authority.revalidate_binding() {
        authority.restore_staged_removal(&rel, &staged_rel, &staged)?;
        return Err(error);
    }
    authority.finish_staged_removal(&staged)?;
    Ok(Ok(()))
}

/// Settle the head receipts of runs that were interrupted: every decision
/// without a progress row gets one, saying what the filesystem now shows.
/// A head file that is gone was removed by the interrupted run (the window
/// between the unlink and its progress row); a head still present was never
/// reached and is simply re-planned by THIS run from current state.
pub(crate) fn reconcile_pending(
    authority: &PlatformRootedDir,
    pending: &[PendingRun],
    now: f64,
) -> Result<(), CheckpointError> {
    for run in pending {
        let rel = format!("gc/{}/{HEADS_FILE}", run.run);
        let Some(bytes) = authority.read_file_bounded(&rel, RECEIPT_BUDGET)? else {
            continue;
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            refusal(
                "json/invalid-utf8",
                "input is not valid UTF-8",
                JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
            )
        })?;
        let mut decided: Vec<(String, String)> = Vec::new();
        let mut settled: Vec<String> = Vec::new();
        for raw in text.lines().filter(|line| !line.trim().is_empty()) {
            let parsed = parse_plain_json(raw)?;
            let Some(object) = parsed.as_object() else {
                continue;
            };
            let head = object.get("head").and_then(JsonValue::as_str);
            match (object.get("record_type").and_then(JsonValue::as_str), head) {
                (Some("checkpoint-gc-head-decision"), Some(head)) => decided.push((
                    head.to_string(),
                    object
                        .get("checkpoint_id")
                        .and_then(JsonValue::as_str)
                        .unwrap_or_default()
                        .to_string(),
                )),
                (Some("checkpoint-gc-head-closed"), Some(head)) => settled.push(head.to_string()),
                _ => {}
            }
        }
        for (head, checkpoint_id) in decided {
            if settled.contains(&head) {
                continue;
            }
            let present = authority.metadata(&head_rel(&head)?)?.is_some();
            let (outcome, reason) = if present {
                ("left-in-place", "interrupted-before-removal")
            } else {
                ("closed", "removed-by-interrupted-run")
            };
            append_row(
                authority,
                &rel,
                progress_row(&run.run, &head, &checkpoint_id, outcome, Some(reason), now),
            )?;
        }
    }
    Ok(())
}

/// The `rescue_heads` object of the machine payload.
pub(crate) fn payload(plan: &RescuePlan, outcome: Option<&RescueOutcome>) -> JsonValue {
    let head = |name: &str, id: &str, extra: Option<(&str, JsonValue)>| {
        let mut row = JsonObject::from([
            ("name", JsonValue::from(name)),
            ("checkpoint_id", JsonValue::from(id)),
        ]);
        if let Some((key, value)) = extra {
            row.set(key, value);
        }
        JsonValue::Object(row)
    };
    JsonValue::Object(JsonObject::from([
        ("limit", JsonValue::Int(plan.limit as i64)),
        ("stamped", JsonValue::Int(plan.stamped as i64)),
        ("counted", JsonValue::Int(plan.bounded as i64)),
        (
            "workspace_rescues",
            JsonValue::Object(JsonObject::from([
                ("max_age_days", JsonValue::Int(plan.workspace_days as i64)),
                (
                    "aged_counted",
                    JsonValue::Int(plan.workspace_stamped as i64),
                ),
                ("retained", JsonValue::Int(plan.workspace_retained as i64)),
            ])),
        ),
        (
            "will_close",
            JsonValue::Array(
                plan.close
                    .iter()
                    .map(|row| {
                        head(
                            &row.name,
                            &row.checkpoint_id,
                            Some(("created_at", JsonValue::from(row.created_at.as_str()))),
                        )
                    })
                    .collect(),
            ),
        ),
        (
            "closed",
            JsonValue::Array(
                outcome
                    .map(|o| o.closed.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|(name, id)| head(name, id, None))
                    .collect(),
            ),
        ),
        (
            "skipped",
            JsonValue::Array(
                outcome
                    .map(|o| o.skipped.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|row| {
                        head(
                            &row.name,
                            &row.checkpoint_id,
                            Some(("reason", JsonValue::from(row.reason))),
                        )
                    })
                    .collect(),
            ),
        ),
        (
            "outside_bound",
            JsonValue::Array(
                plan.outside_bound
                    .iter()
                    .map(|row| {
                        JsonValue::Object(JsonObject::from([
                            ("name", JsonValue::from(row.name.as_str())),
                            ("reason", JsonValue::from(row.reason)),
                        ]))
                    })
                    .collect(),
            ),
        ),
    ]))
}

/// Human lines for the dry run (`outcome == None`) or a real run.
pub(crate) fn lines(plan: &RescuePlan, outcome: Option<&RescueOutcome>) -> Vec<String> {
    let mut lines = Vec::new();
    match outcome {
        None if !plan.close.is_empty() => {
            let by_age = plan
                .close
                .iter()
                .filter(|row| row.kind == CloseKind::Age)
                .count();
            lines.push(if by_age == 0 {
                format!(
                    "This run would CLOSE {} rescue head(s): {} counted against a bound of {}, oldest first.",
                    plan.close.len(),
                    plan.bounded,
                    plan.limit
                )
            } else {
                format!(
                    "This run would CLOSE {} rescue head(s): {} beyond the bound of {} (oldest first) and {} workspace rescue(s) older than {} day(s).",
                    plan.close.len(),
                    plan.close.len() - by_age,
                    plan.limit,
                    by_age,
                    plan.workspace_days
                )
            });
            for row in plan.close.iter().take(10) {
                let prefix: String = row.checkpoint_id.chars().take(16).collect();
                lines.push(format!(
                    "  close head {} (at {}, created {}{})",
                    row.name,
                    prefix,
                    row.created_at,
                    if row.kind == CloseKind::Age {
                        ", workspace rescue past its age"
                    } else {
                        ""
                    }
                ));
            }
            if plan.close.len() > 10 {
                lines.push(format!("  ...and {} more", plan.close.len() - 10));
            }
            lines.push(
                "-- closing a head removes its NAME only; its checkpoints are collected once nothing else (other heads, undo history inside the journal horizon) reaches them."
                    .to_string(),
            );
        }
        Some(done) => {
            if !done.closed.is_empty() {
                lines.push(format!(
                    "CLOSED {} rescue head(s) beyond the bound of {}:",
                    done.closed.len(),
                    plan.limit
                ));
                for (name, _) in done.closed.iter().take(10) {
                    lines.push(format!("  {name}"));
                }
                if done.closed.len() > 10 {
                    lines.push(format!("  ...and {} more", done.closed.len() - 10));
                }
            }
            for row in &done.skipped {
                lines.push(format!(
                    "-- SKIPPED closing head {}: {} since the plan was made.",
                    row.name,
                    skip_phrase(row.reason)
                ));
            }
        }
        None => {}
    }
    if !plan.outside_bound.is_empty() {
        lines.push(format!(
            "-- {} head(s) are OUTSIDE the rescue bound and were not touched: {}",
            plan.outside_bound.len(),
            plan.outside_bound
                .iter()
                .take(10)
                .map(|row| format!("{} ({})", row.name, row.reason))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    lines
}

fn skip_phrase(reason: &str) -> &'static str {
    match reason {
        "already-absent" => "it was already gone",
        "tip-moved" => "its tip moved",
        "promoted" => "it was promoted",
        "current" => "it became the current head",
        "in-flight-restore" => "an in-flight restore names it",
        "not-a-rescue-head" => "it is no longer stamped as a rescue head",
        "replaced-since-plan" => "the head file was replaced",
        _ => "it could not be read",
    }
}

#[cfg(test)]
mod tests {
    //! The re-check under the held authority: heads planned for closing but
    //! changed between plan and removal are SKIPPED with a reason, recorded
    //! in the run's receipts, and never removed.

    use super::*;
    use std::path::{Path, PathBuf};

    const TIP: &str = "98415d06c14e0ee2492f8dfb17c09761fbac2a82542db4609cabba0c30b84d5d";
    const OTHER: &str = "982971861fd429ef7b0ccccf101f0fb8094a54734ab130870c9c208a2480e938";

    fn copy_tree(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    fn head_text(name: &str, id: &str, created: &str, rescue: bool, promoted: bool) -> String {
        let stamp = if rescue { ",\"rescue\":true" } else { "" };
        format!(
            "{{\"checkpoint_id\":\"{id}\",\"created_at\":\"{created}\",\"forked_from\":\"main\",\"name\":\"{name}\",\"promoted\":{promoted},\"updated_at\":\"{created}\"{stamp}}}"
        )
    }

    /// A scratch copy of the full-lanes fixture with 10 stamped rescue heads.
    fn store(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "gc-rescue-unit-{label}-{}-{}-{}",
            std::process::id(),
            {
                // The clock alone is not unique (a coarse Windows timer gives two
                // parallel tests the same reading); this counter is.
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../checkpoint-conformance/fixtures/full-lanes"),
            &root,
        );
        for index in 0..10 {
            let name = format!("pre-main-{index:02}");
            std::fs::write(
                root.join(format!("heads/{name}.json")),
                head_text(
                    &name,
                    TIP,
                    &format!("2026-02-01T00:00:{index:02}.000Z"),
                    true,
                    false,
                ),
            )
            .unwrap();
        }
        root
    }

    fn now() -> f64 {
        4_102_444_800_000.0
    }

    fn progress(root: &Path) -> Vec<(String, String, Option<String>)> {
        let run = std::fs::read_dir(root.join("gc"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::read_to_string(run.join(HEADS_FILE))
            .unwrap()
            .lines()
            .map(|line| parse_plain_json(line).unwrap().into_object().unwrap())
            .filter(|row| {
                row.get("record_type") == Some(&JsonValue::from("checkpoint-gc-head-closed"))
            })
            .map(|row| {
                let text = |key: &str| row.get(key).and_then(JsonValue::as_str).map(str::to_string);
                (
                    text("head").unwrap(),
                    text("outcome").unwrap(),
                    text("reason"),
                )
            })
            .collect()
    }

    /// Plan, let `change` run, then close; returns the root and the outcome.
    fn closing_after(label: &str, change: impl FnOnce(&Path)) -> (PathBuf, RescueOutcome) {
        let root = store(label);
        let authority = PlatformRootedDir::open(&root).unwrap();
        let reader = StoreReader::from_authority(&root, &authority).unwrap();
        let planned = plan(&authority, &reader, 8, 30, now()).unwrap();
        let names: Vec<_> = planned.close.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["pre-main-00", "pre-main-01"]);
        change(&root);
        let outcome = close(&authority, &reader, "run_x", &planned, now).unwrap();
        (root, outcome)
    }

    fn skipped(outcome: &RescueOutcome) -> Vec<(&str, &str)> {
        outcome
            .skipped
            .iter()
            .map(|row| (row.name.as_str(), row.reason))
            .collect()
    }

    #[test]
    fn a_head_whose_tip_moved_since_the_plan_is_skipped_and_the_other_still_closes() {
        let (root, outcome) = closing_after("moved", |root| {
            std::fs::write(
                root.join("heads/pre-main-00.json"),
                head_text(
                    "pre-main-00",
                    OTHER,
                    "2026-02-01T00:00:00.000Z",
                    true,
                    false,
                ),
            )
            .unwrap();
        });
        assert_eq!(skipped(&outcome), [("pre-main-00", "tip-moved")]);
        assert_eq!(outcome.closed.len(), 1);
        assert!(root.join("heads/pre-main-00.json").exists());
        assert!(!root.join("heads/pre-main-01.json").exists());
        assert_eq!(
            progress(&root),
            vec![
                (
                    "pre-main-00".into(),
                    "skipped".into(),
                    Some("tip-moved".into())
                ),
                ("pre-main-01".into(), "closed".into(), None),
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_head_promoted_since_the_plan_is_skipped() {
        let (root, outcome) = closing_after("promoted", |root| {
            std::fs::write(
                root.join("heads/pre-main-00.json"),
                head_text("pre-main-00", TIP, "2026-02-01T00:00:00.000Z", true, true),
            )
            .unwrap();
        });
        assert_eq!(skipped(&outcome), [("pre-main-00", "promoted")]);
        assert!(root.join("heads/pre-main-00.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_head_already_gone_is_skipped_with_a_reason_not_an_error() {
        let (root, outcome) = closing_after("absent", |root| {
            std::fs::remove_file(root.join("heads/pre-main-00.json")).unwrap();
        });
        assert_eq!(skipped(&outcome), [("pre-main-00", "already-absent")]);
        assert_eq!(outcome.closed.len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_head_that_became_current_is_skipped() {
        let (root, outcome) = closing_after("current", |root| {
            std::fs::write(
                root.join("current-head.json"),
                "{\"name\":\"pre-main-00\",\"updated_at\":\"2026-02-02T00:00:00.000Z\"}",
            )
            .unwrap();
        });
        assert_eq!(skipped(&outcome), [("pre-main-00", "current")]);
        assert!(root.join("heads/pre-main-00.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_head_that_lost_its_stamp_is_skipped() {
        let (root, outcome) = closing_after("unstamped", |root| {
            std::fs::write(
                root.join("heads/pre-main-01.json"),
                head_text("pre-main-01", TIP, "2026-02-01T00:00:01.000Z", false, false),
            )
            .unwrap();
        });
        assert_eq!(skipped(&outcome), [("pre-main-01", "not-a-rescue-head")]);
        assert!(root.join("heads/pre-main-01.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unparseable_head_is_skipped_never_removed() {
        let (root, outcome) = closing_after("garbage", |root| {
            std::fs::write(root.join("heads/pre-main-00.json"), "{ torn").unwrap();
        });
        assert_eq!(skipped(&outcome), [("pre-main-00", "unreadable")]);
        assert_eq!(
            std::fs::read(root.join("heads/pre-main-00.json")).unwrap(),
            b"{ torn"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reconcile_settles_decisions_an_interrupted_run_never_recorded() {
        let root = store("reconcile");
        let authority = PlatformRootedDir::open(&root).unwrap();
        let reader = StoreReader::from_authority(&root, &authority).unwrap();
        let planned = plan(&authority, &reader, 8, 30, now()).unwrap();
        // Simulate the interrupted run: decisions durable, 00 removed (the
        // unlink-before-progress window), 01 untouched, no progress rows.
        authority.ensure_dir_all("gc/run_x").unwrap();
        let rows: Vec<JsonValue> = planned
            .close
            .iter()
            .enumerate()
            .map(|(rank, row)| decision_row("run_x", &planned, rank, row))
            .collect();
        write_rows(&authority, "gc/run_x/heads.jsonl", &rows).unwrap();
        std::fs::remove_file(root.join("heads/pre-main-00.json")).unwrap();
        let pending = vec![PendingRun {
            run: "run_x".to_string(),
            decisions: Vec::new(),
            packs: Vec::new(),
        }];
        reconcile_pending(&authority, &pending, now()).unwrap();
        // Idempotent: a second settle appends nothing.
        reconcile_pending(&authority, &pending, now()).unwrap();
        let settled: Vec<_> = std::fs::read_to_string(root.join("gc/run_x/heads.jsonl"))
            .unwrap()
            .lines()
            .map(|line| parse_plain_json(line).unwrap().into_object().unwrap())
            .filter(|row| {
                row.get("record_type") == Some(&JsonValue::from("checkpoint-gc-head-closed"))
            })
            .map(|row| {
                (
                    row.get("head")
                        .and_then(JsonValue::as_str)
                        .unwrap()
                        .to_string(),
                    row.get("outcome")
                        .and_then(JsonValue::as_str)
                        .unwrap()
                        .to_string(),
                    row.get("reason")
                        .and_then(JsonValue::as_str)
                        .unwrap()
                        .to_string(),
                )
            })
            .collect();
        assert_eq!(
            settled,
            vec![
                (
                    "pre-main-00".to_string(),
                    "closed".to_string(),
                    "removed-by-interrupted-run".to_string()
                ),
                (
                    "pre-main-01".to_string(),
                    "left-in-place".to_string(),
                    "interrupted-before-removal".to_string()
                ),
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

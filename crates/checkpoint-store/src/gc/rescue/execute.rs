//! Receipt-first rescue-head closing and interrupted-run reconciliation.

use super::{
    head_rel, heads_may_alias, protected_heads, CloseCandidate, CloseKind, RescueOutcome,
    RescuePlan, Skipped, HEADS_FILE, HEAD_REMOVALS_DIR,
};
use crate::gc::receipts::{append_row, ensure_run_dir, line, PendingRun, RECEIPT_BUDGET};
use checkpoint_format::error::refusal;
use checkpoint_format::heads::head_filename;
use checkpoint_format::{
    iso_ms_utc, js_truthy, parse_plain_json, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, PlatformRootedDir, PublishOptions};
use checkpoint_history::StoreReader;

pub(super) fn decision_row(
    run: &str,
    plan: &RescuePlan,
    rank: usize,
    row: &CloseCandidate,
) -> JsonValue {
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
                CloseKind::Expired => {
                    "the saves of a removed worktree past their time; only the name is removed, its checkpoints stay until no root reaches them"
                }
            }),
        ),
        ("kind", JsonValue::from(row.kind.as_str())),
        ("limit", JsonValue::Int(plan.limit as i64)),
        ("rank", JsonValue::Int(rank as i64)),
        ("rescue_heads_counted", JsonValue::Int(plan.bounded as i64)),
    ]))
}

pub(super) fn progress_row(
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
    now: f64,
) -> Result<RescueOutcome, CheckpointError> {
    close_with_budget(authority, store, run, plan, now, RECEIPT_BUDGET)
}

pub(super) fn close_with_budget(
    authority: &PlatformRootedDir,
    store: &StoreReader,
    run: &str,
    plan: &RescuePlan,
    now: f64,
    budget: ByteBudget,
) -> Result<RescueOutcome, CheckpointError> {
    let mut outcome = RescueOutcome::default();
    if plan.close.is_empty() {
        return Ok(outcome);
    }
    authority.revalidate_binding()?;
    let run_dir = format!("gc/{run}");
    let heads_rel = format!("{run_dir}/{HEADS_FILE}");
    let substitute_at = i64::MIN as f64;
    // Admit the longest prefix of the plan whose decisions and worst-case
    // progress rows fit the receipt budget. The rest stay in place and are
    // planned again by a later run, so an oversized backlog shrinks run by
    // run instead of refusing every run.
    let mut decisions = Vec::new();
    let mut reserved = 0u64;
    let mut admitted = 0usize;
    for (rank, row) in plan.close.iter().enumerate() {
        let decision = line(decision_row(run, plan, rank, row))?;
        // One atomic progress row settles each decision. The longest outcome,
        // reason and timestamp also cover reconciliation after interruption.
        let progress = line(progress_row(
            run,
            &row.name,
            &row.checkpoint_id,
            "left-in-place",
            Some("interrupted-before-removal"),
            substitute_at,
        ))?;
        let next = reserved.saturating_add((decision.len() + progress.len()) as u64);
        if next > budget.bytes {
            if admitted == 0 {
                return Err(checkpoint_fs::error::budget_exceeded(
                    &heads_rel,
                    budget.role,
                    next,
                    budget.bytes,
                ));
            }
            break;
        }
        reserved = next;
        admitted += 1;
        decisions.extend(decision);
    }
    let (admit, defer) = plan.close.split_at(admitted);
    outcome.deferred = defer
        .iter()
        .map(|row| (row.name.clone(), row.checkpoint_id.clone()))
        .collect();
    ensure_run_dir(authority, &run_dir)?;
    authority.ensure_dir_all(&format!("{run_dir}/{HEAD_REMOVALS_DIR}"))?;
    // THE DECISIONS ARE DURABLE BEFORE ANY HEAD IS TOUCHED.
    authority.durable_write(&heads_rel, &decisions, PublishOptions::DURABLE)?;
    crate::seam::crash_point("gc:head-decisions-written-none-closed");

    for row in admit {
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
            progress_row(run, &row.name, &row.checkpoint_id, label, reason, now),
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
    let Ok(rel) = head_rel(&row.name) else {
        return Ok(Err("bad-name"));
    };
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
    let may_alias = heads_may_alias(authority);
    if may_alias {
        match store.heads.exists(&row.name) {
            Ok(true) => {}
            Ok(false) => return Ok(Err("already-absent")),
            Err(error) if error.code_string() == "head/name-alias" => {
                return Ok(Err("name-mismatch"));
            }
            Err(error) => return Err(error.into_checkpoint("recheck the rescue head filename")),
        }
    }
    if head.get("name").and_then(JsonValue::as_str) != Some(row.name.as_str()) {
        return Ok(Err("name-mismatch"));
    }
    if head.get("checkpoint_id").and_then(JsonValue::as_str) != Some(row.checkpoint_id.as_str()) {
        return Ok(Err("tip-moved"));
    }
    if head.get("promoted").is_some_and(js_truthy) {
        return Ok(Err("promoted"));
    }
    let is_rescue = head.get("rescue") == Some(&JsonValue::Bool(true));
    if is_rescue == (row.kind == CloseKind::Expired) {
        return Ok(Err("not-a-rescue-head"));
    }
    let (current, in_flight) = protected_heads(authority, store, may_alias)?;
    if current.as_deref() == Some(row.name.as_str()) {
        return Ok(Err("current"));
    }
    if in_flight.iter().any(|head| head == &row.name) {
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
            // A decision an older binary recorded for a name outside the
            // head-name rule was never acted on and cannot be addressed by
            // name now: it stays, and the row says why.
            let (outcome, reason) = match head_rel(&head) {
                Err(_) => ("left-in-place", "bad-name"),
                Ok(path) if authority.metadata(&path)?.is_some() => {
                    ("left-in-place", "interrupted-before-removal")
                }
                Ok(_) => ("closed", "removed-by-interrupted-run"),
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

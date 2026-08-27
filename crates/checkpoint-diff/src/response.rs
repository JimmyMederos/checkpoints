//! Diff summaries and byte-budgeted response fitting.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::error::Error;

use crate::budget::seal_budget;
use crate::config::{STATUS_ADDED, STATUS_CHANGED, STATUS_MODE_ONLY, STATUS_REMOVED};
use crate::model::{Row, SideEntry};
use crate::selection::in_selection;

// ---------------------------------------------------------------------------
// Summaries (diff-verb.mjs:842-885)
// ---------------------------------------------------------------------------

/// The two-way counts (`summarize`). ONE DERIVATION: a path the FROM side
/// holds and no row reports on did not change. Callers append
/// `files_listed`/`files_dropped` last (diff-verb.mjs:316-317). The tree form
/// reuses this and overwrites `ignored_at_capture` IN PLACE (key order kept).
pub(crate) fn summarize(
    matched: &[Row],
    from_paths: &[String],
    selectors: &[String],
) -> JsonObject {
    let in_scope = |candidates: &[String]| -> usize {
        candidates
            .iter()
            .filter(|candidate| selectors.is_empty() || in_selection(selectors, candidate))
            .count()
    };
    let count = |status: &str| {
        matched
            .iter()
            .filter(|row| row.status() == Some(status))
            .count()
    };
    let from_in_scope = in_scope(from_paths);
    // MUTANT:summary-counts-unchanged-outside-the-selection
    let unchanged = from_in_scope
        - matched
            .iter()
            .filter(|row| row.status() != Some(STATUS_ADDED))
            .count();
    let mut summary = JsonObject::new();
    summary.set("added", JsonValue::Int(count(STATUS_ADDED) as i64));
    summary.set("removed", JsonValue::Int(count(STATUS_REMOVED) as i64));
    summary.set("changed", JsonValue::Int(count(STATUS_CHANGED) as i64));
    summary.set("mode_only", JsonValue::Int(count(STATUS_MODE_ONLY) as i64));
    summary.set("files_differing", JsonValue::Int(matched.len() as i64));
    summary.set("unchanged", JsonValue::Int(unchanged as i64));
    // A CHECKPOINT PAIR HAS NO IGNORED CLASS AT ALL (diff-verb.mjs:496-499).
    summary.set("ignored_at_capture", JsonValue::Null);
    summary.set("from_files", JsonValue::Int(from_in_scope as i64));
    summary
}

/// The fork form's counts (`summarizeFork`, diff-verb.mjs:868-885), with the
/// BASE standing in as the from side.
/// MUTANT:fork-summary-folds-same-edits-into-diverged /
/// MUTANT:fork-summary-counts-unchanged-outside-the-selection
pub(crate) fn summarize_fork(
    matched: &[Row],
    base_paths: &[String],
    selectors: &[String],
) -> JsonObject {
    let in_scope = |candidates: &[String]| -> usize {
        candidates
            .iter()
            .filter(|candidate| selectors.is_empty() || in_selection(selectors, candidate))
            .count()
    };
    let both: Vec<&Row> = matched
        .iter()
        .filter(|row| {
            row.fork_parts()
                .is_some_and(|(_, changed_on, _)| changed_on.len() == 2)
        })
        .collect();
    let diverged = both
        .iter()
        .filter(|row| row.fork_parts().is_some_and(|(diverged, _, _)| diverged))
        .count();
    let base_in_scope = in_scope(base_paths);
    let unchanged = base_in_scope
        - matched
            .iter()
            .filter(|row| {
                row.fork_parts()
                    .is_some_and(|(_, _, base)| matches!(base, SideEntry::Present { .. }))
            })
            .count();
    let mut summary = JsonObject::new();
    summary.set("diverged", JsonValue::Int(diverged as i64));
    summary.set(
        "same_change",
        JsonValue::Int((both.len() - diverged) as i64),
    );
    summary.set(
        "only_a",
        JsonValue::Int(
            matched
                .iter()
                .filter(|row| {
                    row.fork_parts()
                        .is_some_and(|(_, changed_on, _)| changed_on == ["a"])
                })
                .count() as i64,
        ),
    );
    summary.set(
        "only_b",
        JsonValue::Int(
            matched
                .iter()
                .filter(|row| {
                    row.fork_parts()
                        .is_some_and(|(_, changed_on, _)| changed_on == ["b"])
                })
                .count() as i64,
        ),
    );
    summary.set("files_differing", JsonValue::Int(matched.len() as i64));
    summary.set("unchanged", JsonValue::Int(unchanged as i64));
    // NO `ignored_at_capture` HERE and it is null rather than zero
    // (diff-verb.mjs:879-882).
    summary.set("ignored_at_capture", JsonValue::Null);
    summary.set("from_files", JsonValue::Int(base_in_scope as i64));
    summary
}

// ---------------------------------------------------------------------------
// Budget fitting (diff-verb.mjs:887-970)
// ---------------------------------------------------------------------------

/// Fit the payload to its byte budget by DROPPING HUNKS, NEVER ROWS
/// (`fitToBudget`). End-of-path-order first, then a refill pass, then the
/// corrective pass (`CORRECTION_LIMIT` = 8); below the all-stripped floor the
/// receipt publishes honestly with `met:false`. Shared with the tree form.
pub(crate) fn fit_to_budget(
    payload: JsonObject,
    rows: &[Row],
    budget_bytes: i64,
) -> Result<JsonValue, Error> {
    let total = rows.len();

    // Full and stripped renderings of every row; costs are per-row byte deltas
    // measured over the serialized forms.
    let full: Vec<JsonObject> = rows
        .iter()
        .map(|row| row.to_json().into_object().expect("row renders as object"))
        .collect();
    let stripped: Vec<JsonObject> = rows
        .iter()
        .map(|row| {
            let mut copy = row.clone();
            copy.strip_hunks();
            copy.to_json().into_object().expect("row renders as object")
        })
        .collect();
    let costs: Vec<i64> = (0..total)
        .map(|index| stringify_len(&full[index]) - stringify_len(&stripped[index]))
        .collect();

    let with_budget =
        |payload: &JsonObject, files: &[JsonObject], hunks_shown: usize, hunks_dropped: usize| {
            let mut built = payload.clone();
            built.set(
                "files",
                JsonValue::Array(files.iter().map(|f| JsonValue::Object(f.clone())).collect()),
            );
            let mut budget = JsonObject::new();
            budget.set("requested_bytes", JsonValue::Int(budget_bytes));
            budget.set("actual_bytes", JsonValue::Int(0));
            budget.set("met", JsonValue::Bool(false));
            budget.set("files_total", JsonValue::Int(total as i64));
            budget.set("hunks_shown", JsonValue::Int(hunks_shown as i64));
            budget.set("hunks_dropped", JsonValue::Int(hunks_dropped as i64));
            built.set("budget", JsonValue::Object(budget));
            built
        };

    let selected = |keep: &[bool]| -> Vec<JsonObject> {
        (0..total)
            .map(|index| {
                if keep[index] {
                    full[index].clone()
                } else {
                    stripped[index].clone()
                }
            })
            .collect()
    };
    let shown_count = |keep: &[bool]| -> usize {
        (0..total)
            .filter(|&index| keep[index] && rows[index].carries_hunks())
            .count()
    };
    let dropped_count = |keep: &[bool]| -> usize { keep.iter().filter(|&&kept| !kept).count() };
    let seal =
        |built: JsonObject| -> Result<JsonObject, Error> { Ok(seal_budget(built, budget_bytes)?) };

    // Pass 1: everything, unstripped.
    let all_kept = vec![true; total];
    let mut sealed = seal(with_budget(
        &payload,
        &selected(&all_kept),
        shown_count(&all_kept),
        0,
    ))?;
    if budget_met(&sealed) {
        return Ok(JsonValue::Object(sealed));
    }

    // Pass 2: end-of-path-order drop until the estimate fits.
    let mut size = budget_actual(&sealed);
    let mut keep = vec![true; total];
    for index in (0..total).rev() {
        if size <= budget_bytes {
            break;
        }
        if !rows[index].carries_hunks() {
            continue;
        }
        keep[index] = false;
        size -= costs[index];
    }
    // Pass 3: the refill — an end-first drop overshoots.
    for index in 0..total {
        if keep[index] || !rows[index].carries_hunks() {
            continue;
        }
        if size + costs[index] > budget_bytes {
            continue; // MUTANT:diff-budget-never-refills
        }
        keep[index] = true;
        size += costs[index];
    }
    // Pass 4: the corrective pass — the receipt has to be CHECKABLE.
    for _ in 0..CORRECTION_LIMIT {
        sealed = seal(with_budget(
            &payload,
            &selected(&keep),
            shown_count(&keep),
            dropped_count(&keep),
        ))?;
        if budget_met(&sealed) {
            return Ok(JsonValue::Object(sealed));
        }
        let last = (0..total)
            .rev()
            .find(|&index| keep[index] && rows[index].carries_hunks());
        match last {
            None => return Ok(JsonValue::Object(sealed)), // nothing left: honest met:false
            Some(index) => keep[index] = false,
        }
    }
    Ok(JsonValue::Object(seal(with_budget(
        &payload,
        &selected(&keep),
        shown_count(&keep),
        dropped_count(&keep),
    ))?))
}

/// The runaway backstop, not the mechanism — the estimate settles in one pass
/// (`CORRECTION_LIMIT`, diff-verb.mjs:963).
const CORRECTION_LIMIT: usize = 8;

fn stringify_len(object: &JsonObject) -> i64 {
    checkpoint_format::stringify_json(&JsonValue::Object(object.clone()))
        .map(|text| text.len() as i64)
        .unwrap_or(0)
}

pub(crate) fn budget_field_int(result: &JsonObject, key: &str) -> i64 {
    result
        .get("budget")
        .and_then(JsonValue::as_object)
        .and_then(|budget| budget.get(key))
        .and_then(JsonValue::as_int)
        .unwrap_or(0)
}

pub(crate) fn budget_met(result: &JsonObject) -> bool {
    result
        .get("budget")
        .and_then(JsonValue::as_object)
        .and_then(|budget| budget.get("met"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
}

pub(crate) fn budget_actual(result: &JsonObject) -> i64 {
    budget_field_int(result, "actual_bytes")
}

// ---------------------------------------------------------------------------

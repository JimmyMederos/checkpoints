use super::model::is_protected;
use super::{GraphDetail, Rung, CORRECTION_LIMIT};

use checkpoint_format::{stringify_json, JsonObject, JsonValue};

use crate::error::{refusal, Error};
use crate::js::js_field;

// ---------------------------------------------------------------------------
// budget.mjs
// ---------------------------------------------------------------------------

/// The fixed point of "how many bytes is the thing that contains this
/// number" (`exactBytes`). Four rounds is a backstop; two settle every real
/// payload. The serializer's own refusals (depth/unsafe-integer — reachable
/// only on hand-built values) propagate.
fn exact_bytes(build: impl Fn(i64) -> JsonValue) -> Result<i64, Error> {
    let mut guess: i64 = 0;
    for _ in 0..4 {
        let size = stringify_json(&build(guess))?.len() as i64;
        if size == guess {
            return Ok(guess);
        }
        guess = size;
    }
    Ok(guess)
}

/// Stamp the exact byte length of the payload onto the payload
/// (`sealBudget`). `result.budget` must already exist with `actual_bytes`
/// and `met` present — their WIDTH is part of what is measured.
fn seal_budget(mut result: JsonObject, budget_bytes: u64) -> Result<JsonObject, Error> {
    let budget = result
        .get("budget")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();
    let actual = exact_bytes(|size| {
        let mut b = budget.clone();
        b.set("actual_bytes", JsonValue::Int(size));
        b.set(
            "met",
            JsonValue::Bool(size >= 0 && (size as u64) <= budget_bytes),
        );
        let mut r = result.clone();
        r.set("budget", JsonValue::Object(b));
        JsonValue::Object(r)
    })?;
    let mut budget = budget;
    budget.set("actual_bytes", JsonValue::Int(actual));
    budget.set(
        "met",
        JsonValue::Bool(actual >= 0 && (actual as u64) <= budget_bytes),
    );
    result.set("budget", JsonValue::Object(budget));
    Ok(result)
}

// ---------------------------------------------------------------------------
// fitToBudget — the ladder
// ---------------------------------------------------------------------------

/// Assemble the payload in the JS key order:
/// `{nodes, lines, fork_points, unnamed, current, summary}` (the `current`
/// key omitted when the JS value would be `undefined`), then
/// `detail_requested`, `detail_applied`, `budget`.
#[allow(clippy::too_many_arguments)]
fn assemble(
    nodes: Vec<JsonValue>,
    lines: &JsonValue,
    fork_points: &JsonValue,
    unnamed: &JsonValue,
    current: Option<&JsonValue>,
    summary: &JsonValue,
    total: usize,
    detail: GraphDetail,
    applied: Rung,
    budget_bytes: u64,
) -> JsonObject {
    let mut out = JsonObject::new();
    out.set("nodes", JsonValue::Array(nodes.clone()));
    out.set("lines", lines.clone());
    out.set("fork_points", fork_points.clone());
    out.set("unnamed", unnamed.clone());
    if let Some(current) = current {
        out.set("current", current.clone());
    }
    out.set("summary", summary.clone());
    out.set("detail_requested", JsonValue::from(detail.as_str()));
    out.set("detail_applied", JsonValue::from(applied.as_str()));
    out.set(
        "budget",
        JsonValue::Object(JsonObject::from([
            ("requested_bytes", JsonValue::Int(budget_bytes as i64)),
            ("actual_bytes", JsonValue::Int(0)),
            ("met", JsonValue::Bool(false)),
            ("nodes_total", JsonValue::Int(total as i64)),
            ("nodes_shown", JsonValue::Int(nodes.len() as i64)),
            (
                "nodes_dropped",
                JsonValue::Int(total as i64 - nodes.len() as i64),
            ),
        ])),
    );
    out
}

/// THE LADDER (`fitToBudget`): floor always rendered; rows dropped
/// oldest-first (the rendered array is newest-first, so the drop walks it
/// backward); dropped rows refilled newest-first; a corrective pass
/// reconciles the estimate with the exact receipt; the budget is REPORTED,
/// never enforced by throwing.
#[allow(clippy::too_many_arguments)]
pub(super) fn fit_to_budget(
    nodes: Vec<JsonValue>,
    lines: JsonValue,
    fork_points: JsonValue,
    unnamed: JsonValue,
    current: Option<JsonValue>,
    summary: JsonValue,
    detail: GraphDetail,
    budget_bytes: u64,
) -> Result<JsonValue, Error> {
    let total = nodes.len();
    let assemble_with = |nodes: Vec<JsonValue>, applied: Rung| {
        assemble(
            nodes,
            &lines,
            &fork_points,
            &unnamed,
            current.as_ref(),
            &summary,
            total,
            detail,
            applied,
            budget_bytes,
        )
    };

    if detail == GraphDetail::Lines {
        return Ok(JsonValue::Object(seal_budget(
            assemble_with(Vec::new(), Rung::Lines),
            budget_bytes,
        )?));
    }

    // The SELECTION runs on estimates; the RECEIPT is measured exactly.
    let costs: Vec<i64> = nodes
        .iter()
        .map(|node| Ok(stringify_json(node)?.len() as i64 + 1))
        .collect::<Result<Vec<i64>, Error>>()?;
    let floor_bytes = match seal_budget(assemble_with(Vec::new(), Rung::Lines), budget_bytes)?
        .get("budget")
        .and_then(|b| js_field(b, "actual_bytes"))
        .and_then(JsonValue::as_int)
    {
        Some(bytes) => bytes,
        None => {
            return Err(refusal(
                "graph/bad-budget",
                "budget receipt missing actual_bytes",
                JsonObject::new(),
            ))
        }
    };
    let mut keep: Vec<bool> = nodes.iter().map(|_| true).collect();
    let mut size: i64 = floor_bytes + costs.iter().sum::<i64>();

    // Drop oldest-first.
    let budget = budget_bytes as i64;
    for index in (0..nodes.len()).rev() {
        if size <= budget {
            break;
        }
        if is_protected(&nodes[index]) {
            continue;
        }
        keep[index] = false;
        size -= costs[index];
    }
    // THE REFILL: a row may stay dropped only if it genuinely does not fit.
    for index in 0..nodes.len() {
        if keep[index] {
            continue;
        }
        if size + costs[index] > budget {
            continue; // MUTANT:graph-budget-never-refills
        }
        keep[index] = true;
        size += costs[index];
    }

    // THE CORRECTIVE PASS: the receipt must be CHECKABLE.
    let last_droppable = |keep: &[bool]| -> Option<usize> {
        (0..nodes.len())
            .rev()
            .find(|&index| keep[index] && !is_protected(&nodes[index]))
    };
    for _ in 0..CORRECTION_LIMIT {
        let kept: Vec<JsonValue> = nodes
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(n, _)| n.clone())
            .collect();
        let rung = if kept.len() == total {
            Rung::Full
        } else if kept.is_empty() {
            Rung::Lines
        } else {
            Rung::Trimmed
        };
        let sealed = seal_budget(assemble_with(kept, rung), budget_bytes)?;
        let met = sealed
            .get("budget")
            .and_then(|b| js_field(b, "met"))
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        if met {
            return Ok(JsonValue::Object(sealed));
        }
        match last_droppable(&keep) {
            Some(oldest) => keep[oldest] = false,
            // Only protected rows left: `met: false`, honestly.
            None => return Ok(JsonValue::Object(sealed)),
        }
    }
    let kept: Vec<JsonValue> = nodes
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(n, _)| n.clone())
        .collect();
    let rung = if kept.is_empty() {
        Rung::Lines
    } else {
        Rung::Trimmed
    };
    Ok(JsonValue::Object(seal_budget(
        assemble_with(kept, rung),
        budget_bytes,
    )?))
}

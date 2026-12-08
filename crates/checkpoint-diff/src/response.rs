//! Diff summaries and byte-budgeted response fitting.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::error::Error;

use crate::budget::{seal_response_budget, ResponseBudget};
use crate::config::{STATUS_ADDED, STATUS_CHANGED, STATUS_MODE_ONLY, STATUS_REMOVED};
use crate::model::{Row, SideEntry};
use crate::selection::in_selection;

// ---------------------------------------------------------------------------
// Summaries
// ---------------------------------------------------------------------------

/// The two-way counts (`summarize`). ONE DERIVATION: a path the FROM side
/// holds and no row reports on did not change. Callers append
/// `files_listed`/`files_dropped` last. The tree form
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
    // A CHECKPOINT PAIR HAS NO IGNORED CLASS AT ALL.
    summary.set("ignored_at_capture", JsonValue::Null);
    summary.set("from_files", JsonValue::Int(from_in_scope as i64));
    summary
}

/// The fork form's counts, with the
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
    summary.set("ignored_at_capture", JsonValue::Null);
    summary.set("from_files", JsonValue::Int(base_in_scope as i64));
    summary
}

// ---------------------------------------------------------------------------
// Budget fitting
// ---------------------------------------------------------------------------

/// Fit the payload to its byte budget by DROPPING HUNKS, NEVER ROWS:
/// end-of-path-order first, then a refill pass, then the
/// corrective pass (`CORRECTION_LIMIT` = 8); below the all-stripped floor the
/// receipt publishes honestly with `met:false`. Shared with the tree form.
pub(crate) fn fit_to_budget(
    payload: JsonObject,
    rows: &[Row],
    budget: ResponseBudget,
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
            let mut receipt = JsonObject::new();
            receipt.set("requested_bytes", budget.requested_json());
            receipt.set("actual_bytes", JsonValue::Int(0));
            receipt.set("met", JsonValue::Bool(false));
            receipt.set("files_total", JsonValue::Int(total as i64));
            receipt.set("hunks_shown", JsonValue::Int(hunks_shown as i64));
            receipt.set("hunks_dropped", JsonValue::Int(hunks_dropped as i64));
            built.set("budget", JsonValue::Object(receipt));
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
    let seal = |built: JsonObject| -> Result<JsonObject, Error> {
        Ok(seal_response_budget(built, budget)?)
    };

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
        if size <= budget.ceiling() {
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
        if size + costs[index] > budget.ceiling() {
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

#[cfg(test)]
mod tests {
    use super::{budget_actual, budget_field_int, budget_met, fit_to_budget};
    use crate::budget::ResponseBudget;
    use crate::config::{DIFF_SCHEMA_VERSION, HUNKS_DROPPED_BY_BUDGET, STATUS_CHANGED};
    use crate::model::{Holder, Row, RowBody, SideEntry, SideSource};
    use checkpoint_format::stringify_json;
    use checkpoint_format::value::{JsonObject, JsonValue};

    /// A two-way `changed` row carrying one realistic hunk so carriesHunks
    /// holds and the byte cost is real.
    fn changed_row_with_hunks(path: &str, pad: usize) -> Row {
        let mut row = Row {
            path: path.to_string(),
            body: RowBody::TwoWay {
                status: STATUS_CHANGED.to_string(),
                from: SideEntry::Present {
                    kind: "file".to_string(),
                    size: Some(pad as i64),
                    hash: Some("a".repeat(64)),
                    mode: Some(0o644),
                    target: None,
                    source: SideSource::Manifest,
                    unreadable: None,
                },
                holder: Holder::new_row(SideEntry::Present {
                    kind: "file".to_string(),
                    size: Some(pad as i64),
                    hash: Some("b".repeat(64)),
                    mode: Some(0o644),
                    target: None,
                    source: SideSource::Manifest,
                    unreadable: None,
                }),
            },
        };
        let mut hunk = JsonObject::new();
        hunk.set("old_start", JsonValue::Int(1));
        hunk.set("old_lines", JsonValue::Int(1));
        hunk.set("new_start", JsonValue::Int(1));
        hunk.set("new_lines", JsonValue::Int(1));
        hunk.set("header", JsonValue::from("@@ -1,1 +1,1 @@"));
        hunk.set("pad", JsonValue::from("z".repeat(pad)));
        hunk.set("lines", JsonValue::Array(Vec::new()));
        if let RowBody::TwoWay { holder, .. } = &mut row.body {
            holder.hunks = vec![JsonValue::Object(hunk)];
            holder.hunks_state = Some("complete".to_string());
        }
        row
    }

    fn payload_with(rows: &[Row]) -> JsonObject {
        let mut payload = JsonObject::new();
        payload.set("schema", JsonValue::Int(DIFF_SCHEMA_VERSION));
        payload.set(
            "files",
            JsonValue::Array(rows.iter().map(Row::to_json).collect()),
        );
        payload
    }

    fn strip(payload: &JsonObject) -> i64 {
        stringify_json(&JsonValue::Object(payload.clone()))
            .expect("stringifies")
            .len() as i64
    }

    /// A fork row as compare emits it for a file changed on both sides: `a`
    /// is a binary change (no lines, its own diagnostic) and `b` a text
    /// change carrying a hunk.
    fn fork_row_binary_a_text_b(path: &str) -> Row {
        let donor = changed_row_with_hunks(path, 40);
        let RowBody::TwoWay { from, holder, .. } = donor.body else {
            unreachable!()
        };
        let mut a = Holder::new_fork_side(STATUS_CHANGED, holder.to.clone());
        a.hunks_state = Some("binary".to_string());
        let mut b = Holder::new_fork_side(STATUS_CHANGED, holder.to.clone());
        b.hunks = holder.hunks;
        b.hunks_state = holder.hunks_state;
        Row {
            path: path.to_string(),
            body: RowBody::Fork {
                diverged: true,
                changed_on: vec!["a", "b"],
                identical_change: Some(false),
                base: from,
                a: Some(a),
                b: Some(b),
            },
        }
    }

    fn fork_side_state<'a>(object: &'a JsonObject, side: &str) -> Option<&'a str> {
        let files = object.get("files").and_then(JsonValue::as_array)?;
        files[0]
            .as_object()?
            .get(side)?
            .as_object()?
            .get("hunks_state")
            .and_then(JsonValue::as_str)
    }

    #[test]
    fn a_fork_row_with_hunks_on_one_side_counts_and_is_budgeted() {
        let rows = vec![fork_row_binary_a_text_b("f.txt")];
        assert!(rows[0].carries_hunks());
        let fitted = fit_to_budget(payload_with(&rows), &rows, ResponseBudget::integer(100_000))
            .expect("fits");
        let object = fitted.as_object().expect("object");
        assert_eq!(budget_field_int(object, "hunks_shown"), 1);
        assert_eq!(fork_side_state(object, "a"), Some("binary"));
        assert_eq!(fork_side_state(object, "b"), Some("complete"));
        let fitted = fit_to_budget(payload_with(&rows), &rows, ResponseBudget::integer(60))
            .expect("publishes");
        let object = fitted.as_object().expect("object");
        assert_eq!(budget_field_int(object, "hunks_shown"), 0);
        assert_eq!(budget_field_int(object, "hunks_dropped"), 1);
        // `b`'s lines are dropped; `a` keeps its binary diagnostic.
        assert_eq!(fork_side_state(object, "a"), Some("binary"));
        assert_eq!(fork_side_state(object, "b"), Some(HUNKS_DROPPED_BY_BUDGET));
    }

    #[test]
    fn generous_budget_keeps_everything_and_seals_honestly() {
        let rows = vec![
            changed_row_with_hunks("a.txt", 40),
            changed_row_with_hunks("b.txt", 40),
        ];
        let fitted = fit_to_budget(payload_with(&rows), &rows, ResponseBudget::integer(100_000))
            .expect("fits");
        let object = fitted.as_object().expect("object");
        assert_eq!(
            strip(object),
            budget_actual(object),
            "actual_bytes must equal serialized length"
        );
        assert!(budget_met(object));
        assert_eq!(budget_field_int(object, "files_total"), 2);
        assert_eq!(budget_field_int(object, "hunks_shown"), 2);
        assert_eq!(budget_field_int(object, "hunks_dropped"), 0);
    }

    #[test]
    fn tight_budget_drops_hunks_never_rows_and_stays_honest_below_the_floor() {
        // Two fat rows against a tiny budget: both hunks dropped, every file
        // still listed, receipt says met:false HONESTLY.
        let rows = vec![
            changed_row_with_hunks("a.txt", 200),
            changed_row_with_hunks("b.txt", 200),
        ];
        let fitted = fit_to_budget(payload_with(&rows), &rows, ResponseBudget::integer(120))
            .expect("publishes");
        let object = fitted.as_object().expect("object");
        // THE FILE LIST IS NEVER TRIMMED.
        let files = object
            .get("files")
            .and_then(JsonValue::as_array)
            .expect("files");
        assert_eq!(files.len(), 2);
        for file in files {
            let holder = file.as_object().unwrap();
            assert_eq!(
                holder.get("hunks_state").and_then(JsonValue::as_str),
                Some(HUNKS_DROPPED_BY_BUDGET)
            );
            assert!(holder
                .get("hunks")
                .and_then(JsonValue::as_array)
                .is_some_and(|h| h.is_empty()));
        }
        assert_eq!(budget_field_int(object, "hunks_dropped"), 2);
        assert_eq!(budget_field_int(object, "hunks_shown"), 0);
        // Below the all-stripped floor: honest met:false, checkable bytes.
        assert!(!budget_met(object));
        assert_eq!(strip(object), budget_actual(object));
    }

    #[test]
    fn tight_budget_keeps_a_prefix_of_the_reading_order() {
        // Three fat rows against a budget between the all-stripped floor and
        // the everything-full total: end-first drop then refill keeps a
        // PREFIX of the path order (reading order intact from the top).
        let rows = vec![
            changed_row_with_hunks("a.txt", 150),
            changed_row_with_hunks("b.txt", 150),
            changed_row_with_hunks("c.txt", 150),
        ];
        let full_total = strip(&payload_with(&rows));
        let mut floored: Vec<Row> = rows.clone();
        for row in &mut floored {
            row.strip_hunks();
        }
        let floor_total = strip(&payload_with(&floored));
        let budget = (floor_total + full_total) / 2;
        let fitted = fit_to_budget(payload_with(&rows), &rows, ResponseBudget::integer(budget))
            .expect("publishes");
        let object = fitted.as_object().expect("object");
        let shown = budget_field_int(object, "hunks_shown");
        let dropped = budget_field_int(object, "hunks_dropped");
        assert_eq!(shown + dropped, 3);
        assert!(shown >= 1, "the mid-budget must keep at least one hunk set");
        let files = object
            .get("files")
            .and_then(JsonValue::as_array)
            .expect("files");
        let mut seen_dropped = false;
        for file in files {
            let state = file
                .as_object()
                .unwrap()
                .get("hunks_state")
                .and_then(JsonValue::as_str)
                .unwrap_or("complete");
            if state == HUNKS_DROPPED_BY_BUDGET {
                seen_dropped = true;
            } else {
                assert!(!seen_dropped, "kept hunks must precede dropped ones");
            }
        }
        assert!(budget_met(object));
        assert_eq!(strip(object), budget_actual(object));
    }
}

// ---------------------------------------------------------------------------

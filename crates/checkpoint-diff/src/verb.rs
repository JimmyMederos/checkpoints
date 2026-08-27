//! WHAT CHANGED, AT TWO ZOOM LEVELS — port of the frozen JS `diff-verb.mjs`
//! (tree `9005218a7c0f6a4964bfa07389c97477eaab1f42`), save-vs-save and
//! since-fork forms.
//!
//! # Forms shipped in Gate 2
//!
//! - **checkpoint** ([`diff_checkpoints`]): two save files compared head-on
//!   (`againstCheckpoint`, diff-verb.mjs:483-502). Two manifests, set
//!   arithmetic; no content is read until hunks are asked for.
//! - **fork** ([`diff_since_fork`]): the three-way picture (`againstFork`,
//!   diff-verb.mjs:534-619). Base manifest from the ported first-parent fork
//!   walk (`checkpoint_history::find_fork_point` — REUSED, not
//!   reimplemented), each side diffed against it. Detection only, NO merge.
//!
//! The **tree** form (live working tree vs save) is DEFERRED to a later
//! integration wave — it depends on the capture lane's tree observation. It is
//! deliberately NOT exposed here; when it lands it plugs into [`run`] as a
//! third arm beside [`against_checkpoint`]/[`against_fork`], exactly as the JS
//! dispatches at diff-verb.mjs:234-238. Calling without a second ref today
//! refuses `diff/no-root` with the frozen verb's own sentence (the tree form's
//! refusal, diff-verb.mjs:380-385) rather than inventing a placeholder code:
//! the honest reading of "not exposed yet" for that call shape.
//!
//! # Wire shapes
//!
//! Payload top-level keys exactly `{schema, form, from, to[, fork],
//! detail_requested, selectors, summary, files, notices[, budget]}`; row and
//! side object shapes are pinned by `expected/diff-and-fork.json`. Object key
//! ORDER matters beyond structure: `budget.actual_bytes` is the byte length of
//! the serialized answer measured over insertion order (JS `JSON.stringify`
//! semantics), so every object below is built in the exact key order the
//! frozen verb constructs it.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::error::{refusal, Error};
use checkpoint_history::store::StoreReader;

use crate::budget::seal_budget;
pub(crate) use crate::compare::display_label;
use crate::compare::{against_checkpoint, against_fork};
pub(crate) use crate::config::validate;
pub use crate::config::{
    Detail, DiffOptions, DEFAULT_DIFF_BUDGET_BYTES, DIFF_DETAIL_FILES, DIFF_DETAIL_HUNKS,
    DIFF_FORM_CHECKPOINT, DIFF_FORM_FORK, DIFF_SCHEMA_VERSION, HUNKS_CONTENT_GONE,
    HUNKS_DROPPED_BY_BUDGET, HUNKS_NOT_REQUESTED, HUNKS_NO_CONTENT_CHANGE, HUNKS_UNREADABLE,
    MAX_FILE_ROWS, STATUS_ADDED, STATUS_CHANGED, STATUS_MODE_ONLY, STATUS_REMOVED,
};
use crate::content::{fill_row_hunks, read_files_lane};
#[cfg(test)]
use crate::model::{Holder, RowBody, SideSource};
use crate::model::{Row, SideEntry};
use crate::selection::{in_selection, normalize_selectors, utf16_cmp};

pub use crate::text_diff::{
    BINARY_SNIFF_BYTES, CONTENT_BINARY, CONTENT_TEXT, HUNKS_BINARY, HUNKS_COMPLETE,
    HUNKS_TOO_LARGE, HUNKS_TOO_MANY_LINES, HUNKS_TRUNCATED, MAX_DIFF_FILE_BYTES, MAX_DIFF_LINES,
    MAX_EDIT_DISTANCE,
};

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

/// Two save files, compared head-on (`diffCheckpoints` with both refs and no
/// `--since-fork`). No tree is read and no history is walked.
///
/// Refusals: `diff/bad-detail` ([`Detail::parse`]), `diff/bad-budget`,
/// `diff/bad-context`, resolve propagation, `diff/no-files-lane`.
pub fn diff_checkpoints(
    store: &StoreReader,
    from: Option<&str>,
    to: &str,
    options: &DiffOptions,
) -> Result<JsonValue, Error> {
    validate(options)?;
    run(store, from, Some(to), false, options)
}

/// What EACH LINE did since they parted (`--since-fork`): the three-way
/// detection form. A missing second ref names the head you are standing on
/// (diff-verb.mjs:230-233).
pub fn diff_since_fork(
    store: &StoreReader,
    from: Option<&str>,
    to: Option<&str>,
    options: &DiffOptions,
) -> Result<JsonValue, Error> {
    validate(options)?;
    run(store, from, to, true, options)
}

fn run(
    store: &StoreReader,
    from: Option<&str>,
    to: Option<&str>,
    since_fork: bool,
    options: &DiffOptions,
) -> Result<JsonValue, Error> {
    // RESOLVED ONCE (diff-verb.mjs:213-215): a ref resolved twice can name two
    // different records if a head moves under the verb.
    let from_ref = store.resolve(from)?;
    let from_label = display_label(from, &from_ref);
    let from_payload = read_files_lane(store, &from_ref, &from_label)?;

    let selectors = normalize_selectors(&options.paths);

    let mut notices: Vec<JsonObject> = Vec::new();

    // THE FORM IS DECIDED HERE AND NOWHERE ELSE (diff-verb.mjs:225-238).
    // The tree arm (no second ref, no --since-fork) arrives with the capture
    // lane integration and plugs in here; it is deliberately not reachable
    // through this API yet.
    let sides = if since_fork {
        against_fork(
            store,
            &from_ref,
            &from_label,
            &from_payload,
            to,
            &mut notices,
        )?
    } else {
        match to {
            Some(to) => against_checkpoint(store, &from_ref, &from_payload, to)?,
            None => {
                return Err(refusal(
                    "diff/no-root",
                    "diff against your working tree needs the root to compare with; it is never inferred here",
                    JsonObject::from([
                        ("ref", JsonValue::from(from_ref.id.as_str())),
                        (
                            "recover",
                            JsonValue::from(
                                "pass --root <dir>, or name a second checkpoint to compare two save files instead",
                            ),
                        ),
                    ]),
                ))
            }
        }
    };

    // Selector filter then sort by UTF-16 code-unit order (the conductor pin;
    // the JS sorts with localeCompare, whose behavior agrees on every corpus
    // path). MUTANT:diff-lists-nothing
    let mut matched: Vec<Row> = sides
        .rows
        .into_iter()
        .filter(|row| selectors.is_empty() || in_selection(&selectors, &row.path))
        .collect();
    matched.sort_by(|a, b| utf16_cmp(&a.path, &b.path));

    // A SELECTOR THAT NAMES NOTHING AT ALL IS A TYPO, AND IT IS SAID — but it
    // is a NOTICE and never a refusal (diff-verb.mjs:243-253). Only a selector
    // that matches no path on EITHER side is worth mentioning, because that
    // one cannot be a question about anything. Pushed BEFORE the ceiling
    // notice, matching the JS construction order.
    for selector in &selectors {
        if selector.is_empty() {
            continue;
        }
        if sides
            .known
            .iter()
            .any(|known| in_selection(std::slice::from_ref(selector), known))
        {
            continue;
        }
        let mut notice = JsonObject::new();
        notice.set("level", JsonValue::from("loud"));
        notice.set(
            "message",
            JsonValue::from(format!(
                "{selector} matches nothing on either side — check the path; a diff cannot tell you about a file neither version holds"
            )),
        ); // MUTANT:diff-selector-matching-nothing-is-silent
        notices.push(notice);
    }

    // THE COUNTS, taken from the MATCHED rows rather than the view
    // (diff-verb.mjs:314-318): "how many files changed" must not change
    // because a budget dropped some hunks or a ceiling dropped some rows.
    let mut summary = if since_fork {
        summarize_fork(&matched, &sides.from_paths, &selectors)
    } else {
        summarize(&matched, &sides.from_paths, &selectors)
    };

    // THE ROW CEILING, applied before any content is read
    // (diff-verb.mjs:255-261). MUTANT:diff-file-row-ceiling-removed
    let total_matched = matched.len();
    let mut rows: Vec<Row> = std::mem::take(&mut matched);
    let rows_dropped = total_matched.saturating_sub(MAX_FILE_ROWS);
    rows.truncate(MAX_FILE_ROWS);
    if rows_dropped > 0 {
        let mut notice = JsonObject::new();
        notice.set("level", JsonValue::from("loud"));
        notice.set(
            "message",
            JsonValue::from(format!(
                "{rows_dropped} more differing file(s) are NOT listed — this answer stops at {MAX_FILE_ROWS} rows. Narrow it with a path after `--`."
            )),
        );
        notices.push(notice);
    }
    summary.set("files_listed", JsonValue::Int(rows.len() as i64));
    summary.set("files_dropped", JsonValue::Int(rows_dropped as i64));

    // THE HUNKS ARE READ ONLY WHEN ASKED FOR (diff-verb.mjs:263-303).
    if options.detail == Detail::Hunks {
        for row in &mut rows {
            fill_row_hunks(store, row, options)?;
        }
    } else {
        for row in &mut rows {
            for holder in row.holders_mut() {
                holder.hunks = Vec::new();
                holder.hunks_state = Some(HUNKS_NOT_REQUESTED.to_string());
                holder.more_changes = None;
            }
        }
    }

    let form = if since_fork {
        DIFF_FORM_FORK
    } else {
        DIFF_FORM_CHECKPOINT
    };

    // Top-level key order mirrors the JS literal at diff-verb.mjs:306-321;
    // fit_to_budget appends `budget` last, after `notices`.
    let mut payload = JsonObject::new();
    payload.set("schema", JsonValue::Int(DIFF_SCHEMA_VERSION));
    payload.set("form", JsonValue::from(form));

    let mut from_descriptor = JsonObject::new();
    from_descriptor.set("kind", JsonValue::from(from_ref.kind.as_str()));
    from_descriptor.set("ref", JsonValue::from(from_label.as_str()));
    from_descriptor.set("id", JsonValue::from(from_ref.id.as_str()));
    from_descriptor.set(
        "head",
        from_ref
            .head
            .as_deref()
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
    );
    from_descriptor.set("defaulted", JsonValue::Bool(from.is_none()));
    payload.set("from", JsonValue::Object(from_descriptor));

    payload.set("to", sides.to);
    if let Some(fork) = sides.fork {
        payload.set("fork", fork);
    }
    payload.set("detail_requested", JsonValue::from(options.detail.as_str()));
    payload.set(
        "selectors",
        JsonValue::Array(
            selectors
                .iter()
                .map(|s| JsonValue::from(s.as_str()))
                .collect(),
        ),
    );
    payload.set("summary", JsonValue::Object(summary));
    payload.set(
        "files",
        JsonValue::Array(rows.iter().map(Row::to_json).collect()),
    );
    payload.set(
        "notices",
        JsonValue::Array(
            notices
                .iter()
                .map(|n| JsonValue::Object(n.clone()))
                .collect(),
        ),
    );

    fit_to_budget(payload, &rows, options.budget_bytes)
}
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
fn summarize_fork(matched: &[Row], base_paths: &[String], selectors: &[String]) -> JsonObject {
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

fn budget_field_int(result: &JsonObject, key: &str) -> i64 {
    result
        .get("budget")
        .and_then(JsonValue::as_object)
        .and_then(|budget| budget.get(key))
        .and_then(JsonValue::as_int)
        .unwrap_or(0)
}

fn budget_met(result: &JsonObject) -> bool {
    result
        .get("budget")
        .and_then(JsonValue::as_object)
        .and_then(|budget| budget.get("met"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
}

fn budget_actual(result: &JsonObject) -> i64 {
    budget_field_int(result, "actual_bytes")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_format::stringify_json;

    #[test]
    fn same_outcome_treats_two_deletions_as_identical() {
        // diff-verb.mjs:662-667 — null and null are the same outcome.
        let present = |mode: Option<i64>| SideEntry::Present {
            kind: "file".to_string(),
            size: Some(10),
            hash: Some("deadbeef".to_string()),
            mode,
            target: None,
            source: SideSource::Manifest,
            unreadable: None,
        };
        assert!(SideEntry::same_outcome(
            &SideEntry::Absent,
            &SideEntry::Absent
        ));
        assert!(!SideEntry::same_outcome(&SideEntry::Absent, &present(None)));
        assert!(!SideEntry::same_outcome(&present(None), &SideEntry::Absent));
        assert!(SideEntry::same_outcome(
            &present(Some(0o644)),
            &present(Some(0o644))
        ));
        assert!(!SideEntry::same_outcome(
            &present(Some(0o644)),
            &present(Some(0o755))
        ));
    }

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

    #[test]
    fn generous_budget_keeps_everything_and_seals_honestly() {
        let rows = vec![
            changed_row_with_hunks("a.txt", 40),
            changed_row_with_hunks("b.txt", 40),
        ];
        let fitted = fit_to_budget(payload_with(&rows), &rows, 100_000).expect("fits");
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
        let fitted = fit_to_budget(payload_with(&rows), &rows, 120).expect("publishes");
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
        let fitted = fit_to_budget(payload_with(&rows), &rows, budget).expect("publishes");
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

//! WHAT CHANGED, AT TWO ZOOM LEVELS — port of the frozen JS `diff-verb.mjs`
//! (tree `9005218a7c0f6a4964bfa07389c97477eaab1f42`), save-vs-save and
//! since-fork forms. Live-tree diff is implemented separately by
//! [`crate::tree::diff_tree`] because it requires an explicit filesystem root.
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

use crate::compare::{against_checkpoint, against_fork, display_label};
use crate::config::validate;
pub use crate::config::{
    Detail, DiffOptions, DEFAULT_DIFF_BUDGET_BYTES, DIFF_DETAIL_FILES, DIFF_DETAIL_HUNKS,
    DIFF_FORM_CHECKPOINT, DIFF_FORM_FORK, DIFF_SCHEMA_VERSION, HUNKS_CONTENT_GONE,
    HUNKS_DROPPED_BY_BUDGET, HUNKS_NOT_REQUESTED, HUNKS_NO_CONTENT_CHANGE, HUNKS_UNREADABLE,
    MAX_FILE_ROWS, STATUS_ADDED, STATUS_CHANGED, STATUS_MODE_ONLY, STATUS_REMOVED,
};
use crate::content::{fill_row_hunks, read_files_lane};
use crate::model::Row;
use crate::response::{fit_to_budget, summarize, summarize_fork};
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

    // Top-level key order mirrors the JS literal at diff-verb.mjs:306-321;
    // fit_to_budget appends `budget` last, after `notices`.
    let mut payload = JsonObject::new();
    payload.set("schema", JsonValue::Int(DIFF_SCHEMA_VERSION));
    let form = if since_fork {
        DIFF_FORM_FORK
    } else {
        DIFF_FORM_CHECKPOINT
    };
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

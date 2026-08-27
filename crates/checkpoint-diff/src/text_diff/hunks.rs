//! Hunk construction and bounded replacement views.

use checkpoint_format::value::{JsonObject, JsonValue};

use super::config::{HUNKS_COMPLETE, HUNKS_REPLACED, HUNKS_TRUNCATED};
use super::script::Run;

/// One flat row of the expanded edit script: type plus zero-based per-side
/// indices.
#[derive(Debug, Clone, Copy)]
struct FlatRow {
    t: &'static str,
    old: Option<usize>,
    new: Option<usize>,
}

/// `buildHunks`' answer (`text-diff.mjs:398-408`).
pub struct BuiltHunks {
    pub hunks: Vec<JsonValue>,
    pub state: &'static str,
    /// WHAT DID NOT FIT, AS A NUMBER — a truncated diff that does not say how
    /// much it dropped reads as a complete one.
    pub more_changes: usize,
    pub rows: usize,
}

/// Turn an edit script into HUNKS (`buildHunks`, text-diff.mjs:327-408).
///
/// Line numbers are 1-BASED on both sides. A row carries the number for the
/// side it exists on and omits the other. THE ROW BUDGET IS ENFORCED HERE and
/// stops at a HUNK BOUNDARY: cutting mid-hunk would ship a hunk header whose
/// counts do not match the rows beneath it.
pub fn build_hunks(
    a_lines: &[String],
    b_lines: &[String],
    runs: &[Run],
    context: usize,
    max_rows: usize,
) -> BuiltHunks {
    let mut flat: Vec<FlatRow> = Vec::new();
    for run in runs {
        for index in 0..run.count {
            match run.t {
                "ctx" => flat.push(FlatRow {
                    t: "ctx",
                    old: Some(run.a.unwrap_or(0) + index),
                    new: Some(run.b.unwrap_or(0) + index),
                }),
                "del" => flat.push(FlatRow {
                    t: "del",
                    old: Some(run.a.unwrap_or(0) + index),
                    new: None,
                }),
                _ => flat.push(FlatRow {
                    t: "add",
                    old: None,
                    new: Some(run.b.unwrap_or(0) + index),
                }),
            }
        }
    }

    // Group changes within 2×context of each other into one hunk: any closer
    // and the two hunks' context regions would overlap and print the same
    // lines twice (text-diff.mjs:340-350). MUTANT:hunks-never-merge
    let mut groups: Vec<(usize, usize)> = Vec::new(); // (first, last)
    let mut open: Option<(usize, usize)> = None;
    for (index, row) in flat.iter().enumerate() {
        if row.t == "ctx" {
            continue;
        }
        match open {
            Some((first, last)) if index - last <= context * 2 => {
                open = Some((first, index));
                groups.last_mut().expect("open group").1 = index;
            }
            _ => {
                open = Some((index, index));
                groups.push((index, index));
            }
        }
    }

    let mut hunks: Vec<JsonValue> = Vec::new();
    let mut rows = 0usize;
    let mut shown_changes = 0usize;
    let mut truncated = false;
    for (first, last) in &groups {
        let start = first.saturating_sub(context);
        let end = (*last + context).min(flat.len() - 1);
        let mut slice: Vec<FlatRow> = flat[start..=end].to_vec();
        // THE CUT IS TAKEN HERE AND THE HEADER IS COMPUTED FROM WHAT SURVIVED
        // IT (text-diff.mjs:360-372). MUTANT:hunk-row-budget-removed
        if rows + slice.len() > max_rows {
            slice.truncate(max_rows.saturating_sub(rows));
            truncated = true;
        }
        if slice.is_empty() {
            break;
        }
        let mut lines: Vec<JsonValue> = Vec::with_capacity(slice.len());
        for row in &slice {
            let mut object = JsonObject::new();
            object.set("t", JsonValue::from(row.t));
            if let Some(old) = row.old {
                object.set("old", JsonValue::Int((old + 1) as i64));
            }
            if let Some(new) = row.new {
                object.set("new", JsonValue::Int((new + 1) as i64));
            }
            let text = if row.t == "add" {
                b_lines[row.new.expect("add row carries new")].as_str()
            } else {
                a_lines[row.old.expect("del/ctx row carries old")].as_str()
            };
            object.set("text", JsonValue::from(text));
            lines.push(JsonValue::Object(object));
        }
        let old_count = slice.iter().filter(|row| row.old.is_some()).count();
        let new_count = slice.iter().filter(|row| row.new.is_some()).count();
        // A hunk that is pure addition sits AFTER old line `oldStart`, the
        // 0-length convention every unified diff reader already knows
        // (text-diff.mjs:382-385).
        let old_start = if old_count == 0 {
            first_old_before(&flat, start)
        } else {
            slice
                .iter()
                .find(|row| row.old.is_some())
                .unwrap()
                .old
                .unwrap()
                + 1
        };
        let new_start = if new_count == 0 {
            first_new_before(&flat, start)
        } else {
            slice
                .iter()
                .find(|row| row.new.is_some())
                .unwrap()
                .new
                .unwrap()
                + 1
        };
        let mut hunk = JsonObject::new();
        hunk.set("old_start", JsonValue::Int(old_start as i64));
        hunk.set("old_lines", JsonValue::Int(old_count as i64));
        hunk.set("new_start", JsonValue::Int(new_start as i64));
        hunk.set("new_lines", JsonValue::Int(new_count as i64));
        hunk.set(
            "header",
            JsonValue::from(format!(
                "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
            )),
        );
        hunk.set("lines", JsonValue::Array(lines));
        hunks.push(JsonValue::Object(hunk));
        rows += slice.len();
        shown_changes += slice.iter().filter(|row| row.t != "ctx").count();
        if truncated {
            break;
        }
    }

    let total_changes = flat.iter().filter(|row| row.t != "ctx").count();
    BuiltHunks {
        hunks,
        state: if truncated {
            HUNKS_TRUNCATED
        } else {
            HUNKS_COMPLETE
        },
        more_changes: total_changes - shown_changes, // MUTANT:truncation-hides-what-it-dropped
        rows,
    }
}

/// Two files that share almost nothing, shown as the replacement they are
/// (`replacementView`, text-diff.mjs:423-453). Built directly rather than
/// through [`build_hunks`] because the input is by definition the whole of
/// both files — this loop stops at `max_rows` no matter how large they are.
pub(super) fn replacement_view(
    from_lines: &[String],
    to_lines: &[String],
    max_rows: usize,
) -> BuiltHunks {
    let mut lines: Vec<JsonValue> = Vec::new();
    for (index, text) in from_lines.iter().enumerate() {
        if lines.len() >= max_rows {
            break;
        }
        let mut object = JsonObject::new();
        object.set("t", JsonValue::from("del"));
        object.set("old", JsonValue::Int(index as i64 + 1));
        object.set("text", JsonValue::from(text.as_str()));
        lines.push(JsonValue::Object(object)); // MUTANT:replacement-shows-only-the-old-side
    }
    for (index, text) in to_lines.iter().enumerate() {
        if lines.len() >= max_rows {
            break;
        }
        let mut object = JsonObject::new();
        object.set("t", JsonValue::from("add"));
        object.set("new", JsonValue::Int(index as i64 + 1));
        object.set("text", JsonValue::from(text.as_str()));
        lines.push(JsonValue::Object(object));
    }
    let total = from_lines.len() + to_lines.len();
    // THE HEADER COUNTS WHAT IS BENEATH IT, not what the file holds
    // (text-diff.mjs:431-443).
    let old_shown = from_lines.len().min(lines.len());
    let new_shown = lines.len() - old_shown;
    let hunks = if lines.is_empty() {
        Vec::new()
    } else {
        let old_start = if old_shown == 0 { 0 } else { 1 };
        let new_start = if new_shown == 0 { 0 } else { 1 };
        let mut hunk = JsonObject::new();
        hunk.set("old_start", JsonValue::Int(old_start));
        hunk.set("old_lines", JsonValue::Int(old_shown as i64));
        hunk.set("new_start", JsonValue::Int(new_start));
        hunk.set("new_lines", JsonValue::Int(new_shown as i64));
        hunk.set(
            "header",
            JsonValue::from(format!(
                "@@ -{old_start},{old_shown} +{new_start},{new_shown} @@"
            )),
        );
        hunk.set("lines", JsonValue::Array(lines));
        vec![JsonValue::Object(hunk)]
    };
    BuiltHunks {
        state: HUNKS_REPLACED,
        hunks,
        // Counted against the whole of both files rather than against a hunk,
        // because the whole of both files is what this is.
        more_changes: total - (old_shown + new_shown),
        rows: old_shown + new_shown,
    }
}

/// The old-side line a pure-addition hunk sits after (0 when it is at the top)
/// (`firstOldBefore`, text-diff.mjs:456-461).
fn first_old_before(flat: &[FlatRow], start: usize) -> usize {
    for index in (0..start).rev() {
        if let Some(old) = flat[index].old {
            return old + 1;
        }
    }
    0
}

/// The new-side twin of [`first_old_before`], for a hunk that is pure deletion
/// (`firstNewBefore`, text-diff.mjs:464-469).
fn first_new_before(flat: &[FlatRow], start: usize) -> usize {
    for index in (0..start).rev() {
        if let Some(new) = flat[index].new {
            return new + 1;
        }
    }
    0
}

//! THE LINES THAT CHANGED, IN HOUSE — full port of the frozen JS
//! `text-diff.mjs` (tree `9005218a7c0f6a4964bfa07389c97477eaab1f42`).
//!
//! Greedy Myers O(ND) with common prefix/suffix trimming and integer-interned
//! lines. Every bound is named and every bound degrades OUT LOUD: each ceiling
//! below has its own verdict string, the file row carries it, and the renderer
//! prints it.
//!
//! Text versus binary is DECIDED from the bytes, never guessed from a name:
//! a NUL in the sniff window or a body that is not valid UTF-8 is binary
//! (`classifyContent`, text-diff.mjs:126-141).
//!
//! Hunk wire shape is pinned verbatim by
//! `checkpoint-conformance/expected/diff-and-fork.json :: diff_c1_to_c2_hunks`
//! — 1-based per-side numbers, ctx/del/add line objects, headers derived
//! post-trim (`buildHunks`, text-diff.mjs:327-408).

use checkpoint_format::value::{JsonObject, JsonValue};

/// How many bytes decide the NUL question (`BINARY_SNIFF_BYTES`,
/// text-diff.mjs:41).
pub const BINARY_SNIFF_BYTES: usize = 8000;

/// A body this file will diff by line (`CONTENT_TEXT`).
pub const CONTENT_TEXT: &str = "text";

/// A body this file refuses to pretend has lines (`CONTENT_BINARY`).
pub const CONTENT_BINARY: &str = "binary";

/// The largest body this file will read into memory to diff
/// (`MAX_DIFF_FILE_BYTES`, text-diff.mjs:57). Deliberately far below the
/// capture cap: a diff holds BOTH sides plus the interned line table at once.
pub const MAX_DIFF_FILE_BYTES: usize = 8 * 1024 * 1024;

/// The most lines either side may have before the line diff is refused
/// (`MAX_DIFF_LINES`, text-diff.mjs:65).
pub const MAX_DIFF_LINES: usize = 50_000;

/// The largest edit distance the search will pay for (`MAX_EDIT_DISTANCE`,
/// text-diff.mjs:80).
pub const MAX_EDIT_DISTANCE: usize = 1500;

/// The most diff rows one file may emit, hunks and context together
/// (`MAX_ROWS_PER_FILE`, text-diff.mjs:89).
pub const MAX_ROWS_PER_FILE: usize = 2000;

/// Lines of unchanged context either side of a change
/// (`DEFAULT_CONTEXT_LINES`, text-diff.mjs:92).
pub const DEFAULT_CONTEXT_LINES: i64 = 3;

// Why a file has no hunks. Every one of these is rendered; none is silent.
pub const HUNKS_COMPLETE: &str = "complete";
pub const HUNKS_TRUNCATED: &str = "truncated";
pub const HUNKS_BINARY: &str = "binary";
pub const HUNKS_TOO_LARGE: &str = "too-large";
pub const HUNKS_TOO_MANY_LINES: &str = "too-many-lines";
/// Internal verdict only — `diffFileContent` turns it into a REPLACEMENT view
/// before it can reach a row (diff-verb.mjs:1187-1191).
pub const HUNKS_TOO_DIFFERENT: &str = "too-different";
/// Shown as a whole-file replacement because the two versions could not be
/// aligned inside the distance ceiling (`HUNKS_REPLACED`, text-diff.mjs:115).
pub const HUNKS_REPLACED: &str = "replaced";

/// Text or binary, decided from the bytes, with the REASON carried
/// (`classifyContent`). Returns the decoded text on the text arm so the decode
/// which PROVED it is text is the same decode the hunks are built from.
pub struct Classified {
    pub content: &'static str,
    pub reason: Option<&'static str>,
    pub text: Option<String>,
}

pub fn classify_content(bytes: &[u8]) -> Classified {
    let window = &bytes[..bytes.len().min(BINARY_SNIFF_BYTES)];
    if window.contains(&0) {
        // MUTANT:binary-sniff-ignores-nul
        return Classified {
            content: CONTENT_BINARY,
            reason: Some("a NUL byte in the first bytes of the file"),
            text: None,
        };
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Classified {
            content: CONTENT_TEXT,
            reason: None,
            text: Some(text.to_string()),
        },
        Err(_) => {
            // A body that is not valid UTF-8 is BINARY for this verb's
            // purposes; decoding non-fatally would produce a screen of U+FFFD
            // and call it a diff. MUTANT:binary-sniff-accepts-invalid-utf8
            Classified {
                content: CONTENT_BINARY,
                reason: Some("not valid UTF-8, so it has no lines to show"),
                text: None,
            }
        }
    }
}

/// Split a decoded body into lines ON "\n" ONLY; a trailing "\r" STAYS IN THE
/// LINE (`splitLines`, text-diff.mjs:156-162). Returns `(lines, final_newline)`.
/// An empty body has no lines and therefore no missing terminator.
pub fn split_lines(text: &str) -> (Vec<String>, bool) {
    if text.is_empty() {
        return (Vec::new(), true);
    }
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let final_newline = lines.last().map(String::is_empty).unwrap_or(false);
    if final_newline {
        lines.pop(); // MUTANT:split-invents-a-trailing-line
    }
    (lines, final_newline)
}

/// One edit-script run (`{t, a, b, count}`, text-diff.mjs:170-173): `t` is
/// `"ctx"`/`"del"`/`"add"`, `a`/`b` are 0-based start indices into the two
/// arrays (`b` is null for a deletion, `a` for an addition).
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub t: &'static str,
    pub a: Option<usize>,
    pub b: Option<usize>,
    pub count: usize,
}

/// `diffLines`' answer: an edit script as RUNS, with honesty fields.
#[derive(Debug, Clone)]
pub struct LineScript {
    pub runs: Vec<Run>,
    /// `complete: false` is the ONLY way this reports a bound being hit.
    pub complete: bool,
    pub reason: Option<&'static str>,
    pub distance: Option<usize>,
    pub changed_lines: Option<usize>,
}

/// The edit script between two line arrays, as RUNS (`diffLines`,
/// text-diff.mjs:177-236).
pub fn diff_lines(a: &[String], b: &[String]) -> LineScript {
    diff_lines_bounded(a, b, MAX_EDIT_DISTANCE, MAX_DIFF_LINES)
}

pub fn diff_lines_bounded(
    a: &[String],
    b: &[String],
    max_edit_distance: usize,
    max_lines: usize,
) -> LineScript {
    if a.len() > max_lines || b.len() > max_lines {
        // MUTANT:diff-ignores-the-line-ceiling
        return LineScript {
            runs: Vec::new(),
            complete: false,
            reason: Some(HUNKS_TOO_MANY_LINES),
            distance: None,
            changed_lines: None,
        };
    }

    // COMMON PREFIX AND SUFFIX FIRST — a measured optimization carrying no
    // behavioural claim (text-diff.mjs:182-197): over the whole file the script
    // is still correct without it; what is lost is speed.
    let mut head = 0usize;
    while head < a.len() && head < b.len() && a[head] == b[head] {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < a.len() - head
        && tail < b.len() - head
        && a[a.len() - 1 - tail] == b[b.len() - 1 - tail]
    {
        tail += 1;
    }

    let mid_a: Vec<&String> = a[head..a.len() - tail].iter().collect();
    let mid_b: Vec<&String> = b[head..b.len() - tail].iter().collect();

    // Interned to integers so the inner loop compares machine words; the table
    // is shared across both sides, which is the whole point (text-diff.mjs:199-210).
    fn intern_slice(
        ids: &mut std::collections::HashMap<String, i64>,
        lines: &[&String],
    ) -> Vec<i64> {
        lines
            .iter()
            .map(|line| {
                if let Some(known) = ids.get(line.as_str()) {
                    return *known;
                }
                let id = ids.len() as i64;
                ids.insert((*line).clone(), id);
                id
            })
            .collect()
    }
    let mut ids: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let left = intern_slice(&mut ids, &mid_a);
    let right = intern_slice(&mut ids, &mid_b);

    let script = myers(&left, &right, max_edit_distance);
    let Some(script) = script else {
        return LineScript {
            runs: Vec::new(),
            complete: false,
            reason: Some(HUNKS_TOO_DIFFERENT),
            distance: None,
            changed_lines: None,
        };
    };

    // Assemble runs, merging consecutive runs of the same type
    // (text-diff.mjs:217-232).
    let mut runs: Vec<Run> = Vec::new();
    let push = |runs: &mut Vec<Run>,
                t: &'static str,
                a_start: Option<usize>,
                b_start: Option<usize>,
                count: usize| {
        if let Some(last) = runs.last_mut() {
            if last.t == t {
                last.count += count;
                return;
            }
        }
        runs.push(Run {
            t,
            a: a_start,
            b: b_start,
            count,
        });
    };
    if head > 0 {
        push(&mut runs, "ctx", Some(0), Some(0), head);
    }
    for step in &script.steps {
        match step.t {
            "ctx" => push(
                &mut runs,
                "ctx",
                Some(head + step.a.unwrap_or(0)),
                Some(head + step.b.unwrap_or(0)),
                step.count,
            ),
            "del" => push(
                &mut runs,
                "del",
                Some(head + step.a.unwrap_or(0)),
                None,
                step.count,
            ),
            _ => push(
                &mut runs,
                "add",
                None,
                Some(head + step.b.unwrap_or(0)),
                step.count,
            ),
        }
    }
    if tail > 0 {
        push(
            &mut runs,
            "ctx",
            Some(a.len() - tail),
            Some(b.len() - tail),
            tail,
        );
    }

    let changed: usize = runs
        .iter()
        .filter(|run| run.t != "ctx")
        .map(|run| run.count)
        .sum();
    LineScript {
        runs,
        complete: true,
        reason: None,
        distance: Some(script.distance),
        changed_lines: Some(changed),
    }
}

/// One backtracked Myers step (`{t, a, b, count}` from `backtrack`).
struct Step {
    t: &'static str,
    a: Option<usize>,
    b: Option<usize>,
    count: usize,
}

struct MyersResult {
    distance: usize,
    steps: Vec<Step>,
}

/// Greedy Myers, bounded (`myers`, text-diff.mjs:251-274). The bound IS the
/// loop's own limit: exceeding `max_d` costs exactly the work already done and
/// returns `None`. There is no arm here that returns a script it did not finish
/// finding.
fn myers(a: &[i64], b: &[i64], max_d: usize) -> Option<MyersResult> {
    let n = a.len();
    let m = b.len();
    let limit = max_d.min(n + m);
    let offset = limit + 1;
    let mut v = vec![0i32; 2 * limit + 3];
    let mut trace: Vec<Vec<i32>> = Vec::new();

    for d in 0..=limit {
        trace.push(v.clone());
        let mut k: i64 = -(d as i64);
        while k <= d as i64 {
            let down = k == -(d as i64)
                || (k != d as i64
                    && v[(offset as i64 + k - 1) as usize] < v[(offset as i64 + k + 1) as usize]);
            let mut x = if down {
                v[(offset as i64 + k + 1) as usize]
            } else {
                v[(offset as i64 + k - 1) as usize] + 1
            } as usize;
            let mut y = (x as i64 - k) as usize;
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            v[(offset as i64 + k) as usize] = x as i32;
            if x >= n && y >= m {
                return Some(MyersResult {
                    distance: d,
                    steps: backtrack(&trace, offset, n, m),
                });
            }
            k += 2;
        }
    }
    None // MUTANT:myers-distance-ceiling-removed
}

/// Walk the recorded traces back into an ordered edit script of steps
/// (`backtrack`, text-diff.mjs:277-311). Adjacent same-type emissions merge
/// into one run whose start indices track backward.
fn backtrack(trace: &[Vec<i32>], offset: usize, n: usize, m: usize) -> Vec<Step> {
    let mut reversed: Vec<Step> = Vec::new();
    let emit = |reversed: &mut Vec<Step>,
                t: &'static str,
                a_index: Option<usize>,
                b_index: Option<usize>| {
        if let Some(last) = reversed.last_mut() {
            if last.t == t {
                last.count += 1;
                last.a = a_index;
                last.b = b_index;
                return;
            }
        }
        reversed.push(Step {
            t,
            a: a_index,
            b: b_index,
            count: 1,
        });
    };

    let mut x = n;
    let mut y = m;
    for d in (0..trace.len()).rev() {
        let v = &trace[d];
        let k = x as i64 - y as i64;
        let down = k == -(d as i64)
            || (k != d as i64
                && v[(offset as i64 + k - 1) as usize] < v[(offset as i64 + k + 1) as usize]);
        let prev_k = if down { k + 1 } else { k - 1 };
        let prev_x = v[(offset as i64 + prev_k) as usize] as usize;
        let prev_y = (prev_x as i64 - prev_k) as usize;
        while x > prev_x && y > prev_y {
            emit(&mut reversed, "ctx", Some(x - 1), Some(y - 1));
            x -= 1;
            y -= 1;
        }
        if d == 0 {
            break;
        }
        if down {
            emit(&mut reversed, "add", None, Some(y - 1));
        } else {
            emit(&mut reversed, "del", Some(x - 1), None);
        }
        x = prev_x;
        y = prev_y;
    }
    reversed.reverse();
    reversed
}

/// One flat row of the expanded edit script (`flat`, buildHunks
/// text-diff.mjs:328-334): type plus 0-based per-side indices.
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
fn replacement_view(from_lines: &[String], to_lines: &[String], max_rows: usize) -> BuiltHunks {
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

/// `diffFileContent`'s end-to-end answer (`text-diff.mjs:481-516`). Every early
/// return carries a `state` from the named set, so a caller that renders
/// `state` renders every degradation without knowing which ones exist.
pub struct FileDiff {
    pub hunks: Vec<JsonValue>,
    pub state: &'static str,
    pub more_changes: Option<usize>,
    pub detail: Option<String>,
    /// CARRIED FROM THE CLASSIFIER, never re-derived from the state
    /// (diff-verb.mjs:784-788): a file never classified answers null.
    pub content: Option<&'static str>,
    /// The standard "\ No newline at end of file" fact, per side.
    pub final_newline: Option<(bool, bool)>,
}

/// One file's line diff, end to end: classify, split, diff, hunk
/// (`diffFileContent`). The size ceiling is checked against the BYTES rather
/// than the decoded text, because the bytes are what was read.
pub fn diff_file_content(
    from_bytes: &[u8],
    to_bytes: &[u8],
    context: usize,
    max_rows: usize,
) -> FileDiff {
    if from_bytes.len() > MAX_DIFF_FILE_BYTES || to_bytes.len() > MAX_DIFF_FILE_BYTES {
        // MUTANT:diff-reads-any-size
        return FileDiff {
            hunks: Vec::new(),
            state: HUNKS_TOO_LARGE,
            more_changes: None,
            detail: Some(format!(
                "over the {MAX_DIFF_FILE_BYTES}-byte line-diff ceiling"
            )),
            content: None,
            final_newline: None,
        };
    }
    let from_side = classify_content(from_bytes);
    let to_side = classify_content(to_bytes);
    if from_side.content == CONTENT_BINARY || to_side.content == CONTENT_BINARY {
        return FileDiff {
            hunks: Vec::new(),
            state: HUNKS_BINARY,
            more_changes: None,
            detail: Some(
                from_side
                    .reason
                    .or(to_side.reason)
                    .unwrap_or_default()
                    .to_string(),
            ),
            content: Some(CONTENT_BINARY),
            final_newline: None,
        };
    }
    let (from_lines, from_final) = split_lines(from_side.text.as_deref().unwrap_or_default());
    let (to_lines, to_final) = split_lines(to_side.text.as_deref().unwrap_or_default());
    let script = diff_lines(&from_lines, &to_lines);
    match script.reason {
        Some(HUNKS_TOO_DIFFERENT) => {
            // Turned into a REPLACEMENT view before it can reach a row
            // (diff-verb.mjs:1187-1191).
            let built = replacement_view(&from_lines, &to_lines, max_rows);
            FileDiff {
                hunks: built.hunks,
                state: built.state,
                more_changes: Some(built.more_changes),
                detail: None,
                content: Some(CONTENT_TEXT),
                final_newline: None,
            }
        }
        Some(reason) => FileDiff {
            hunks: Vec::new(),
            state: reason,
            more_changes: None,
            detail: None,
            content: Some(CONTENT_TEXT),
            final_newline: None,
        },
        None => {
            let built = build_hunks(&from_lines, &to_lines, &script.runs, context, max_rows);
            FileDiff {
                hunks: built.hunks,
                state: built.state,
                more_changes: Some(built.more_changes),
                detail: None,
                content: Some(CONTENT_TEXT),
                final_newline: Some((from_final, to_final)),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn hunk_field(hunk: &JsonValue, key: &str) -> i64 {
        hunk.as_object()
            .and_then(|o| o.get(key))
            .and_then(JsonValue::as_int)
            .unwrap_or_else(|| panic!("hunk lacks integer {key}"))
    }

    fn hunk_lines(hunk: &JsonValue) -> Vec<(&str, Option<i64>, Option<i64>, &str)> {
        hunk.as_object()
            .and_then(|o| o.get("lines"))
            .and_then(JsonValue::as_array)
            .expect("hunk lines")
            .iter()
            .map(|line| {
                let object = line.as_object().expect("line object");
                let t = object.get("t").and_then(JsonValue::as_str).expect("t");
                let old = object.get("old").and_then(JsonValue::as_int);
                let new = object.get("new").and_then(JsonValue::as_int);
                let text = object
                    .get("text")
                    .and_then(JsonValue::as_str)
                    .expect("text");
                (t, old, new, text)
            })
            .collect()
    }

    /// The unified-diff reconstruction law: walking the hunks in order —
    /// skipping unchanged lines on both sides together, taking ctx/del from
    /// the old side and emitting ctx/add into the new — must rebuild `new`
    /// from `old` exactly.
    fn assert_hunks_reconstruct(old: &[String], new: &[String], hunks: &[JsonValue]) {
        let mut pos_old = 0usize;
        let mut out: Vec<&str> = Vec::new();
        for hunk in hunks {
            let old_start = hunk_field(hunk, "old_start") as usize;
            let old_count = hunk_field(hunk, "old_lines") as usize;
            let skip = if old_count > 0 {
                old_start - 1 - pos_old
            } else {
                // Pure addition: sits AFTER old line `old_start` (0-based).
                old_start - pos_old
            };
            assert!(
                pos_old + skip <= old.len(),
                "hunk starts past the end of the old side"
            );
            out.extend(old[pos_old..pos_old + skip].iter().map(String::as_str));
            pos_old += skip;
            for (t, line_old, line_new, text) in hunk_lines(hunk) {
                match t {
                    "ctx" | "del" => {
                        assert_eq!(
                            old.get(pos_old).map(String::as_str),
                            Some(text),
                            "old-side text mismatch"
                        );
                        assert_eq!(line_old, Some(pos_old as i64 + 1));
                        if t == "ctx" {
                            assert!(line_new.is_some());
                            out.push(text);
                        } else {
                            assert!(line_new.is_none());
                        }
                        pos_old += 1;
                    }
                    _ => {
                        assert!(line_old.is_none());
                        out.push(text);
                    }
                }
            }
        }
        out.extend(old[pos_old..].iter().map(String::as_str));
        let rebuilt: Vec<String> = out.into_iter().map(str::to_string).collect();
        assert_eq!(rebuilt, new, "hunks must rebuild the new side");
    }

    /// Brute-force minimal edit distance (insert/delete cost 1) for small
    /// inputs — the oracle the greedy walk is checked against.
    fn dp_distance(a: &[String], b: &[String]) -> usize {
        let n = a.len();
        let m = b.len();
        let mut table = vec![vec![0usize; m + 1]; n + 1];
        for (i, row) in table.iter_mut().enumerate() {
            row[0] = i;
        }
        for (j, cell) in table[0].iter_mut().enumerate() {
            *cell = j;
        }
        for i in 1..=n {
            for j in 1..=m {
                table[i][j] = if a[i - 1] == b[j - 1] {
                    table[i - 1][j - 1]
                } else {
                    1 + table[i - 1][j].min(table[i][j - 1])
                };
            }
        }
        table[n][m]
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }
    }

    #[test]
    fn myers_matches_brute_force_on_small_cases() {
        let alphabet = ["a", "b", "c"];
        let mut rng = Rng(0x2545F4914F6CDD1D);
        for _case in 0..300 {
            let mut build = || {
                (0..rng.below(8))
                    .map(|_| alphabet[rng.below(3)].to_string())
                    .collect::<Vec<_>>()
            };
            let a = build();
            let b = build();
            let script = diff_lines(&a, &b);
            assert!(script.complete);
            assert_eq!(
                script.distance,
                Some(dp_distance(&a, &b)),
                "a={a:?} b={b:?}"
            );
            // Runs concatenate back to BOTH sides exactly.
            let (mut pa, mut pb) = (0usize, 0usize);
            for run in &script.runs {
                match run.t {
                    "ctx" => {
                        for k in 0..run.count {
                            assert_eq!(a[pa + k], b[pb + k]);
                        }
                        pa += run.count;
                        pb += run.count;
                    }
                    "del" => pa += run.count,
                    _ => pb += run.count,
                }
            }
            assert_eq!((pa, pb), (a.len(), b.len()));
        }
    }

    #[test]
    fn identical_inputs_produce_an_empty_complete_script() {
        let text = lines(&["same", "lines", "only"]);
        let script = diff_lines(&text, &text);
        assert!(script.complete);
        assert_eq!(script.distance, Some(0));
        assert_eq!(script.changed_lines, Some(0));
        assert_eq!(script.runs.len(), 1);
        assert_eq!(script.runs[0].count, 3);
    }

    #[test]
    fn empty_versus_text_is_a_whole_file_addition() {
        let a: Vec<String> = Vec::new();
        let b = lines(&["one"]);
        let script = diff_lines(&a, &b);
        assert_eq!(script.changed_lines, Some(1));
        let built = build_hunks(&a, &b, &script.runs, 3, 2000);
        assert_eq!(built.state, HUNKS_COMPLETE);
        let header = built.hunks[0]
            .as_object()
            .and_then(|o| o.get("header"))
            .and_then(JsonValue::as_str)
            .expect("header")
            .to_string();
        assert_eq!(header, "@@ -0,0 +1,1 @@");
    }

    #[test]
    fn pure_addition_sits_after_old_line_zero_length_convention() {
        let a = Vec::new();
        let b = lines(&["first", "second"]);
        let script = diff_lines(&a, &b);
        let built = build_hunks(&a, &b, &script.runs, 3, 2000);
        let hunk = &built.hunks[0];
        assert_eq!(hunk_field(hunk, "old_start"), 0);
        assert_eq!(hunk_field(hunk, "old_lines"), 0);
        assert_eq!(hunk_field(hunk, "new_start"), 1);
        assert_eq!(hunk_field(hunk, "new_lines"), 2);
        assert_hunks_reconstruct(&a, &b, &built.hunks);
    }

    #[test]
    fn pure_deletion_uses_new_side_zero_length_convention() {
        let a = lines(&["gone"]);
        let b: Vec<String> = Vec::new();
        let script = diff_lines(&a, &b);
        let built = build_hunks(&a, &b, &script.runs, 3, 2000);
        let hunk = &built.hunks[0];
        assert_eq!(hunk_field(hunk, "old_start"), 1);
        assert_eq!(hunk_field(hunk, "old_lines"), 1);
        assert_eq!(hunk_field(hunk, "new_start"), 0);
        assert_eq!(hunk_field(hunk, "new_lines"), 0);
        let header = hunk.as_object().unwrap().get("header").cloned().unwrap();
        assert_eq!(
            checkpoint_format::stringify_json(&header).unwrap(),
            "\"@@ -1,1 +0,0 @@\""
        );
    }

    #[test]
    fn changes_within_two_contexts_merge_into_one_hunk() {
        // Two one-line edits 4 flat rows apart (<= 2*context=6): ONE hunk.
        let a = lines(&["a", "x1", "k", "k", "k", "k", "y1", "b"]);
        let b = lines(&["a", "X1", "k", "k", "k", "k", "Y1", "b"]);
        let script = diff_lines(&a, &b);
        let built = build_hunks(&a, &b, &script.runs, 3, 2000);
        assert_eq!(built.hunks.len(), 1); // MUTANT:hunks-never-merge territory
        assert_hunks_reconstruct(&a, &b, &built.hunks);

        // Six rows apart (> 2*context=6 between change indices): TWO hunks.
        let a = lines(&["a", "x1", "k", "k", "k", "k", "k", "k", "y1", "b"]);
        let b = lines(&["a", "X1", "k", "k", "k", "k", "k", "k", "Y1", "b"]);
        let script = diff_lines(&a, &b);
        let built = build_hunks(&a, &b, &script.runs, 3, 2000);
        assert_eq!(built.hunks.len(), 2);
        assert_hunks_reconstruct(&a, &b, &built.hunks);
    }

    #[test]
    fn row_budget_truncates_at_a_hunk_boundary_and_counts_the_rest() {
        // Three separated single-line edits; each hunk costs 7 rows with
        // context 3. maxRows 14 admits exactly two whole hunks.
        let mut a = vec!["top".to_string()];
        let mut b = vec!["top".to_string()];
        for index in 0..3 {
            for pad in 0..10 {
                let filler = format!("{index}-{pad}");
                a.push(filler.clone());
                b.push(filler);
            }
            a.push(format!("old-{index}"));
            b.push(format!("NEW-{index}"));
        }
        a.push("bottom".to_string());
        b.push("bottom".to_string());
        let script = diff_lines(&a, &b);
        let built = build_hunks(&a, &b, &script.runs, 3, 14);
        assert_eq!(built.state, HUNKS_TRUNCATED);
        assert_eq!(built.rows, 14);
        // Each edit is a del+add pair: 3 edits = 6 changed rows, 2 hunks
        // shown carry 4 of them.
        assert_eq!(built.more_changes, 2); // MUTANT:truncation-hides-what-it-dropped
                                           // Headers count what is beneath them, never mid-hunk cuts:
                                           // lines = old_count + new_count - ctx (ctx rows belong to both sides).
        for hunk in &built.hunks {
            let old_count = hunk_field(hunk, "old_lines") as usize;
            let new_count = hunk_field(hunk, "new_lines") as usize;
            let rows = hunk_lines(hunk);
            let ctx = rows.iter().filter(|(t, ..)| *t == "ctx").count();
            assert_eq!(rows.len(), old_count + new_count - ctx);
        }
        // Reconstruction holds for COMPLETE hunk sets; a truncated tail is
        // cut mid-change by design.
        let rebuilt = build_hunks(&a, &b, &script.runs, 3, usize::MAX);
        assert_eq!(rebuilt.state, HUNKS_COMPLETE);
        assert_hunks_reconstruct(&a[..], &b[..], &rebuilt.hunks);
    }

    #[test]
    fn distance_ceiling_turns_into_the_replacement_view() {
        // 751 disjoint lines each way: D = 1502 > 1500 → too-different →
        // replaced view end-to-end.
        let a: Vec<String> = (0..751).map(|i| format!("a{i}")).collect();
        let b: Vec<String> = (0..751).map(|i| format!("b{i}")).collect();
        let bytes_a = a.join("\n").into_bytes();
        let bytes_b = b.join("\n").into_bytes();
        let diff = diff_file_content(&bytes_a, &bytes_b, 3, 2000);
        assert_eq!(diff.state, HUNKS_REPLACED);
        assert_eq!(diff.content, Some(CONTENT_TEXT));
        assert_eq!(diff.final_newline, None);
        assert_eq!(diff.hunks.len(), 1);
        let hunk = &diff.hunks[0];
        assert_eq!(hunk_field(hunk, "old_lines"), 751);
        assert_eq!(hunk_field(hunk, "new_lines"), 751);
        assert_eq!(diff.more_changes, Some(0));

        // Exactly at the ceiling: D = 1500 completes normally.
        let a: Vec<String> = (0..750).map(|i| format!("a{i}")).collect();
        let b: Vec<String> = (0..750).map(|i| format!("b{i}")).collect();
        let script = diff_lines(&a, &b);
        assert!(script.complete);
        assert_eq!(script.distance, Some(1500));
    }

    #[test]
    fn replacement_view_stops_at_max_rows_and_counts_both_files() {
        // MUTANT:replacement-shows-only-the-old-side
        let a: Vec<String> = (0..30).map(|i| format!("a{i}")).collect();
        let b: Vec<String> = (0..40).map(|i| format!("b{i}")).collect();
        let view = replacement_view(&a, &b, 45);
        assert_eq!(view.state, HUNKS_REPLACED);
        assert_eq!(view.rows, 45);
        assert_eq!(view.more_changes, 30 + 40 - 45);
        let hunk = &view.hunks[0];
        // Header counts WHAT IS BENEATH IT.
        assert_eq!(hunk_field(hunk, "old_lines"), 30);
        assert_eq!(hunk_field(hunk, "new_lines"), 15);
    }

    #[test]
    fn binary_sniff_nul_in_window() {
        // MUTANT:binary-sniff-ignores-nul
        let classified = classify_content(b"plain text \0 with a NUL");
        assert_eq!(classified.content, CONTENT_BINARY);
        assert_eq!(
            classified.reason,
            Some("a NUL byte in the first bytes of the file")
        );
    }

    #[test]
    fn binary_sniff_invalid_utf8_anywhere() {
        // MUTANT:binary-sniff-accepts-invalid-utf8
        let mut bytes = vec![b'x'; BINARY_SNIFF_BYTES + 100];
        bytes[BINARY_SNIFF_BYTES + 50] = 0xFF; // lone continuation byte
        let classified = classify_content(&bytes);
        assert_eq!(classified.content, CONTENT_BINARY);
        assert_eq!(
            classified.reason,
            Some("not valid UTF-8, so it has no lines to show")
        );
    }

    #[test]
    fn sniff_window_is_a_heuristic_nul_beyond_it_reads_as_text() {
        // A NUL past byte 8000 in an otherwise valid UTF-8 body reads as
        // text and its hunks will contain that NUL — stated, not pretended
        // away (text-diff.mjs:32-40).
        let mut bytes = vec![b'a'; BINARY_SNIFF_BYTES];
        bytes.push(0);
        let classified = classify_content(&bytes);
        assert_eq!(classified.content, CONTENT_TEXT);
        assert!(classified.text.is_some());
    }

    #[test]
    fn size_ceiling_refuses_by_name() {
        // MUTANT:diff-reads-any-size
        let big = vec![b'x'; MAX_DIFF_FILE_BYTES + 1];
        let diff = diff_file_content(&big, b"small", 3, 2000);
        assert_eq!(diff.state, HUNKS_TOO_LARGE);
        assert_eq!(
            diff.detail,
            Some("over the 8388608-byte line-diff ceiling".to_string())
        );
        assert_eq!(diff.content, None);
    }

    #[test]
    fn line_ceiling_refuses_by_name() {
        // MUTANT:diff-ignores-the-line-ceiling
        let many: Vec<String> = std::iter::repeat_n("x".to_string(), MAX_DIFF_LINES + 1).collect();
        let few: Vec<String> = vec!["y".to_string()];
        let script = diff_lines(&many, &few);
        assert!(!script.complete);
        assert_eq!(script.reason, Some(HUNKS_TOO_MANY_LINES));
        // At the ceiling exactly: a 50k-line file against itself minus one
        // edit still diffs (small distance, huge line count).
        let mut exact: Vec<String> = std::iter::repeat_n("x".to_string(), MAX_DIFF_LINES).collect();
        exact[0] = "y".to_string();
        let mut same = exact.clone();
        same[0] = "x".to_string();
        assert!(diff_lines(&exact, &same).complete);
    }

    #[test]
    fn split_lines_final_newline_facts() {
        // MUTANT:split-invents-a-trailing-line
        assert_eq!(split_lines(""), (Vec::<String>::new(), true));
        let (lines_out, final_newline) = split_lines("a\nb");
        assert_eq!(lines_out, vec!["a".to_string(), "b".to_string()]);
        assert!(!final_newline);
        let (lines_out, final_newline) = split_lines("a\nb\n");
        assert_eq!(lines_out, vec!["a".to_string(), "b".to_string()]);
        assert!(final_newline);
    }

    #[test]
    fn crlf_carriage_return_stays_in_the_line() {
        // ON "\n" ONLY: a CRLF file rewritten LF has genuinely changed, so
        // the CR stays visible in the row text (text-diff.mjs:146-152).
        let (lines_out, _) = split_lines("a\r\nb\r\n");
        assert_eq!(lines_out, vec!["a\r".to_string(), "b\r".to_string()]);
        let a = lines(&["a\r", "tail"]);
        let b = lines(&["a", "tail"]);
        let script = diff_lines(&a, &b);
        // "a\r" -> "a" is one deletion + one addition: 2 changed rows.
        assert_eq!(script.changed_lines, Some(2));
    }
}

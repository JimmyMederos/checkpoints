//! End-to-end file diff policy.

use checkpoint_format::JsonValue;

use super::classification::{classify_content, split_lines};
use super::config::{
    CONTENT_BINARY, CONTENT_TEXT, HUNKS_BINARY, HUNKS_TOO_DIFFERENT, HUNKS_TOO_LARGE,
    MAX_DIFF_FILE_BYTES,
};
use super::hunks::{build_hunks, replacement_view};
use super::script::diff_lines;

/// `diffFileContent`'s end-to-end answer. Every early return carries a named
/// state, so callers render every degradation without knowing its origin.
pub struct FileDiff {
    pub hunks: Vec<JsonValue>,
    pub state: &'static str,
    pub more_changes: Option<usize>,
    pub detail: Option<String>,
    /// CARRIED FROM THE CLASSIFIER, never re-derived from the state
    /// a file never classified answers null.
    pub content: Option<&'static str>,
    /// The standard "\ No newline at end of file" fact, per side.
    pub final_newline: Option<(bool, bool)>,
}

/// The answer for a side over [`MAX_DIFF_FILE_BYTES`]. A caller that knows
/// a side's size before reading it answers this without reading.
pub fn too_large_diff() -> FileDiff {
    FileDiff {
        hunks: Vec::new(),
        state: HUNKS_TOO_LARGE,
        more_changes: None,
        detail: Some(format!(
            "over the {MAX_DIFF_FILE_BYTES}-byte line-diff ceiling"
        )),
        content: None,
        final_newline: None,
    }
}

/// One file's line diff, end to end: classify, split, diff, hunk
/// The size ceiling is checked against the BYTES rather
/// than the decoded text, because the bytes are what was read.
pub fn diff_file_content(
    from_bytes: &[u8],
    to_bytes: &[u8],
    context: usize,
    max_rows: usize,
) -> FileDiff {
    if from_bytes.len() > MAX_DIFF_FILE_BYTES || to_bytes.len() > MAX_DIFF_FILE_BYTES {
        // MUTANT:diff-reads-any-size
        return too_large_diff();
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

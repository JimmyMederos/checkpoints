//! Public diff vocabulary and invocation options.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::error::{refusal, Error};

use crate::text_diff::{DEFAULT_CONTEXT_LINES, MAX_DIFF_LINES, MAX_ROWS_PER_FILE};

/// One row per changed path; content is not read for hunks.
pub const DIFF_DETAIL_FILES: &str = "files";
/// Changed paths with bounded line hunks. This is the default detail.
pub const DIFF_DETAIL_HUNKS: &str = "hunks";
/// Default serialized-answer budget.
pub const DEFAULT_DIFF_BUDGET_BYTES: i64 = 256 * 1024;
/// Direct checkpoint-to-checkpoint answer form.
pub const DIFF_FORM_CHECKPOINT: &str = "checkpoint";
/// Three-way answer measuring both tips from their fork point.
pub const DIFF_FORM_FORK: &str = "fork";
/// A path exists only on the destination side.
pub const STATUS_ADDED: &str = "added";
/// A path exists only on the source side.
pub const STATUS_REMOVED: &str = "removed";
/// Kind, content hash, or link target changed.
pub const STATUS_CHANGED: &str = "changed";
/// Content identity is unchanged but the captured mode differs.
pub const STATUS_MODE_ONLY: &str = "mode-only";
/// Files detail was requested, so no content read occurred.
pub const HUNKS_NOT_REQUESTED: &str = "not-requested";
/// Hunks were removed to honor the answer byte budget.
pub const HUNKS_DROPPED_BY_BUDGET: &str = "dropped-by-budget";
/// Content could not be read and is never represented as empty bytes.
pub const HUNKS_UNREADABLE: &str = "unreadable";
/// A manifest names content no longer present in this store.
pub const HUNKS_CONTENT_GONE: &str = "content-gone";
/// A mode-only row has no content difference to expand.
pub const HUNKS_NO_CONTENT_CHANGE: &str = "no-content-change";
/// Version of the diff JSON wire shape.
pub const DIFF_SCHEMA_VERSION: i64 = 1;
/// Maximum file rows, applied before any content read.
pub const MAX_FILE_ROWS: usize = 5000;

/// Requested diff zoom level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    /// File-level rows without content hunks.
    Files,
    /// File rows plus bounded content hunks.
    Hunks,
}

impl Detail {
    /// Wire spelling used in `detail_requested`.
    pub fn as_str(self) -> &'static str {
        match self {
            Detail::Files => DIFF_DETAIL_FILES,
            Detail::Hunks => DIFF_DETAIL_HUNKS,
        }
    }

    /// Parse the two detail spellings.
    ///
    /// Refuses with `diff/bad-detail` and the allowed values for every other
    /// input.
    pub fn parse(text: &str) -> Result<Self, Error> {
        match text {
            DIFF_DETAIL_FILES => Ok(Detail::Files),
            DIFF_DETAIL_HUNKS => Ok(Detail::Hunks),
            other => Err(refusal(
                "diff/bad-detail",
                format!("detail must be one of {DIFF_DETAIL_FILES}, {DIFF_DETAIL_HUNKS}"),
                JsonObject::from([
                    ("detail", JsonValue::from(other)),
                    (
                        "allowed",
                        JsonValue::Array(vec![
                            JsonValue::from(DIFF_DETAIL_FILES),
                            JsonValue::from(DIFF_DETAIL_HUNKS),
                        ]),
                    ),
                ]),
            )),
        }
    }
}

/// Shared options for checkpoint, fork, and live-tree diff forms.
///
/// Defaults are the documented ones. Budgets and row ceilings are
/// explicit so callers may lower presentation cost without changing the
/// underlying comparison.
pub struct DiffOptions {
    /// Optional exact-path or subtree selectors, in caller order.
    pub paths: Vec<String>,
    /// File-only or hunk detail.
    pub detail: Detail,
    /// Maximum serialized answer bytes before hunks are dropped.
    pub budget_bytes: i64,
    /// Unchanged context lines around each hunk.
    pub context: i64,
    /// Maximum rendered line rows per changed file.
    pub max_rows: usize,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            detail: Detail::Hunks,
            budget_bytes: DEFAULT_DIFF_BUDGET_BYTES,
            context: DEFAULT_CONTEXT_LINES,
            max_rows: MAX_ROWS_PER_FILE,
        }
    }
}

impl DiffOptions {
    pub(crate) fn context_lines(&self) -> usize {
        self.context.clamp(0, MAX_DIFF_LINES as i64) as usize
    }
}

pub(crate) fn validate(options: &DiffOptions) -> Result<(), Error> {
    if options.budget_bytes <= 0 {
        return Err(refusal(
            "diff/bad-budget",
            "budget_bytes must be a positive number of bytes",
            JsonObject::from([("budget_bytes", JsonValue::Int(options.budget_bytes))]),
        ));
    }
    if options.context < 0 {
        return Err(refusal(
            "diff/bad-context",
            "context must be a whole number of lines, zero or more",
            JsonObject::from([("context", JsonValue::Int(options.context))]),
        ));
    }
    Ok(())
}

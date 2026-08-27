//! Public diff vocabulary and invocation options.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::error::{refusal, Error};

use crate::text_diff::{DEFAULT_CONTEXT_LINES, MAX_ROWS_PER_FILE};

pub const DIFF_DETAIL_FILES: &str = "files";
pub const DIFF_DETAIL_HUNKS: &str = "hunks";
pub const DEFAULT_DIFF_BUDGET_BYTES: i64 = 256 * 1024;
pub const DIFF_FORM_CHECKPOINT: &str = "checkpoint";
pub const DIFF_FORM_FORK: &str = "fork";
pub const STATUS_ADDED: &str = "added";
pub const STATUS_REMOVED: &str = "removed";
pub const STATUS_CHANGED: &str = "changed";
pub const STATUS_MODE_ONLY: &str = "mode-only";
pub const HUNKS_NOT_REQUESTED: &str = "not-requested";
pub const HUNKS_DROPPED_BY_BUDGET: &str = "dropped-by-budget";
pub const HUNKS_UNREADABLE: &str = "unreadable";
pub const HUNKS_CONTENT_GONE: &str = "content-gone";
pub const HUNKS_NO_CONTENT_CHANGE: &str = "no-content-change";
pub const DIFF_SCHEMA_VERSION: i64 = 1;
pub const MAX_FILE_ROWS: usize = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    Files,
    Hunks,
}

impl Detail {
    pub fn as_str(self) -> &'static str {
        match self {
            Detail::Files => DIFF_DETAIL_FILES,
            Detail::Hunks => DIFF_DETAIL_HUNKS,
        }
    }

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

pub struct DiffOptions {
    pub paths: Vec<String>,
    pub detail: Detail,
    pub budget_bytes: i64,
    pub context: i64,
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

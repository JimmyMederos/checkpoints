//! Frozen CLI-shaped diff request boundary.
//!
//! This is the only surface that admits JavaScript `Number` budget/context
//! inputs. Existing integer [`crate::DiffOptions`] entry points remain exact
//! compatibility wrappers over the same private orchestration and fitting.

use std::path::PathBuf;

use checkpoint_format::{ApiNumber, JsonObject, JsonValue};
use checkpoint_history::error::{refusal, Error};
use checkpoint_history::store::StoreReader;

use crate::budget::ResponseBudget;
use crate::config::{Detail, DiffOptions};
use crate::text_diff::{MAX_DIFF_LINES, MAX_ROWS_PER_FILE};
use crate::verb::{self, Request};

/// Which frozen diff question the command asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffCommandForm {
    /// Compare one checkpoint with a rooted live tree.
    Tree { root: PathBuf },
    /// Compare two checkpoints directly.
    Checkpoint { to: String },
    /// Compare two history lines from their fork point.
    SinceFork { to: Option<String> },
}

/// Complete command-level request with finite JavaScript numeric inputs.
#[derive(Debug, Clone)]
pub struct DiffCommandRequest {
    /// Typed or defaulted source reference.
    pub from: Option<String>,
    /// Comparison form and destination.
    pub form: DiffCommandForm,
    /// Exact/subtree selectors in caller order.
    pub paths: Vec<String>,
    /// File map or bounded line hunks.
    pub detail: Detail,
    /// Original finite positive JavaScript response-byte budget.
    pub budget_bytes: ApiNumber,
    /// Original finite, nonnegative integral JavaScript context value.
    pub context: ApiNumber,
}

/// Execute one CLI-shaped diff request through the existing semantic core.
pub fn diff_command(store: &StoreReader, request: &DiffCommandRequest) -> Result<JsonValue, Error> {
    let budget_number = request.budget_bytes.get();
    if budget_number <= 0.0 {
        return Err(refusal(
            "diff/bad-budget",
            "budget_bytes must be a positive number of bytes",
            JsonObject::from([("budget_bytes", JsonValue::ApiNumber(request.budget_bytes))]),
        ));
    }
    let context_number = request.context.get();
    if context_number < 0.0 || context_number.fract() != 0.0 {
        return Err(refusal(
            "diff/bad-context",
            "context must be a whole number of lines, zero or more",
            JsonObject::from([("context", JsonValue::ApiNumber(request.context))]),
        ));
    }

    // No input above the maximum possible file line count changes a hunk, so
    // this is the maximum meaningful context rather than a machine-width cap.
    let context = context_number.min(MAX_DIFF_LINES as f64) as i64;
    let options = DiffOptions {
        paths: request.paths.clone(),
        detail: request.detail,
        budget_bytes: i64::MAX,
        context,
        max_rows: MAX_ROWS_PER_FILE,
    };
    let budget = ResponseBudget::api(request.budget_bytes);
    match &request.form {
        DiffCommandForm::Tree { root } => crate::tree::diff_tree_with_budget(
            store,
            request.from.as_deref(),
            root,
            &options,
            budget,
        ),
        DiffCommandForm::Checkpoint { to } => verb::run(
            store,
            request.from.as_deref(),
            Request::Checkpoint(to),
            &options,
            budget,
        ),
        DiffCommandForm::SinceFork { to } => verb::run(
            store,
            request.from.as_deref(),
            Request::Fork(to.as_deref()),
            &options,
            budget,
        ),
    }
}

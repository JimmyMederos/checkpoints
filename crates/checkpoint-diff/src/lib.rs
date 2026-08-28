//! checkpoint-diff — diff, hunks, and since-fork.
//!
//! Ports the frozen JS `diff-verb.mjs` + `text-diff.mjs` + `budget.mjs`
//! (tree `9005218a7c0f6a4964bfa07389c97477eaab1f42`) per
//! rust-campaign/GATE2-INTERFACES.md §Diff pins. Machine JSON shapes must
//! structurally match `checkpoint-conformance/expected/diff-and-fork.json`
//! (keys `diff_c1_to_c2_files`, `diff_c1_to_c2_hunks`, `diff_since_fork` —
//! compare.rs semantics, key order ignored but `budget.actual_bytes` measured
//! over the frozen verb's own insertion order).
//!
//! Shipped forms: [`verb::diff_checkpoints`] (save-vs-save),
//! [`verb::diff_since_fork`] (three-way detection, no merge) and
//! [`tree::diff_tree`] (`diff <ref>` against the live working tree — the
//! shared capture observation + planner inversion).
//!
//! The fork form reuses `checkpoint_history::find_fork_point` — the same
//! ported first-parent interleaved walk the graph verb answers with; it is not
//! reimplemented here.

#![forbid(unsafe_code)]

pub mod budget;
mod command;
mod compare;
mod config;
mod content;
mod model;
mod response;
mod selection;
pub mod text_diff;
pub mod tree;
pub mod verb;

pub use command::{diff_command, DiffCommandForm, DiffCommandRequest};
pub use text_diff::{
    classify_content, diff_file_content, diff_lines, split_lines, BINARY_SNIFF_BYTES,
    DEFAULT_CONTEXT_LINES, MAX_DIFF_FILE_BYTES, MAX_DIFF_LINES, MAX_EDIT_DISTANCE,
    MAX_ROWS_PER_FILE,
};
pub use tree::{diff_tree, DIFF_FORM_TREE};
pub use verb::{
    diff_checkpoints, diff_since_fork, Detail, DiffOptions, DEFAULT_DIFF_BUDGET_BYTES,
    DIFF_DETAIL_FILES, DIFF_DETAIL_HUNKS, DIFF_FORM_CHECKPOINT, DIFF_FORM_FORK,
    DIFF_SCHEMA_VERSION, HUNKS_CONTENT_GONE, HUNKS_DROPPED_BY_BUDGET, HUNKS_NOT_REQUESTED,
    HUNKS_NO_CONTENT_CHANGE, HUNKS_UNREADABLE, MAX_FILE_ROWS, STATUS_ADDED, STATUS_CHANGED,
    STATUS_MODE_ONLY, STATUS_REMOVED,
};

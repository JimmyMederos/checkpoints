//! THE LINES THAT CHANGED, IN HOUSE: the line diff behind hunks.

mod classification;
mod config;
mod file;
mod hunks;
mod script;
#[cfg(test)]
mod tests;

pub use classification::{classify_content, split_lines, Classified};
pub use config::{
    BINARY_SNIFF_BYTES, CONTENT_BINARY, CONTENT_TEXT, DEFAULT_CONTEXT_LINES, HUNKS_BINARY,
    HUNKS_COMPLETE, HUNKS_REPLACED, HUNKS_TOO_DIFFERENT, HUNKS_TOO_LARGE, HUNKS_TOO_MANY_LINES,
    HUNKS_TRUNCATED, MAX_DIFF_FILE_BYTES, MAX_DIFF_LINES, MAX_EDIT_DISTANCE, MAX_ROWS_PER_FILE,
};
pub(crate) use file::too_large_diff;
pub use file::{diff_file_content, FileDiff};
pub use hunks::{build_hunks, BuiltHunks};
pub use script::{diff_lines, diff_lines_bounded, LineScript, Run};

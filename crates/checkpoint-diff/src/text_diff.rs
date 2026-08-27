//! THE LINES THAT CHANGED, IN HOUSE — full port of frozen text-diff.mjs.

mod classification;
mod config;
mod file;
mod hunks;
mod script;
#[cfg(test)]
mod tests;

pub use classification::{classify_content, split_lines, Classified};
pub use config::*;
pub use file::{diff_file_content, FileDiff};
pub use hunks::{build_hunks, BuiltHunks};
pub use script::{diff_lines, diff_lines_bounded, LineScript, Run};

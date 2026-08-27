//! Frozen text-diff limits and result vocabulary.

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

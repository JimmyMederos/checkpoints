//! The error type for the read-side store lanes.
//!
//! The JS engine throws two families out of these modules: typed
//! `CheckpointError` refusals (which [`checkpoint_format::CheckpointError`]
//! already models byte-exactly, constructors included — this module wraps
//! them, never re-implements them) and RAW OS errors from `fs` calls (ENOENT
//! handled at each site, everything else propagated untouched). Rust has no
//! untyped throw, so propagated I/O failures ride in [`Error::Io`] and
//! refusals in [`Error::Checkpoint`]. Every site that in JS discriminates on
//! `error?.code` discriminates here on the variant.
//!
//! Where the JS surfaces an error code STRING into structured output (the
//! cannot-tell `detail.code` fields in `reachability.mjs`), [`os_code()`] — the
//! format crate's one mapping — maps `std::io::Error` back to the Node errno
//! spelling (`ENOENT`, `EACCES`, ...).

use std::fmt;

use checkpoint_format::{CheckpointError, JsonObject};

pub use checkpoint_format::os_code;

/// A store-lane failure: a typed refusal, or a propagated OS error.
#[derive(Debug)]
pub enum Error {
    /// A typed refusal/integrity error — the JS `CheckpointError` family.
    Checkpoint(CheckpointError),
    /// A raw OS error propagated untouched, exactly as the JS rethrows.
    Io(std::io::Error),
}

impl Error {
    /// The code a JS consumer would see on the caught error: the refusal
    /// `code` for typed errors, the Node errno spelling for OS errors.
    /// (`error?.code ?? error?.message ?? "unknown"` in `reachability.mjs`.)
    pub fn code_string(&self) -> String {
        match self {
            Error::Checkpoint(err) => err.code.to_string(),
            Error::Io(err) => os_code(err),
        }
    }

    /// True when this is the OS-level absence JS spells `error?.code === "ENOENT"`.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::Io(err) if err.kind() == std::io::ErrorKind::NotFound)
    }

    /// Losslessly flatten this lane error for a caller that speaks only the
    /// shared checkpoint error surface. Typed errors pass through; raw I/O
    /// retains its errno detail under the caller's explicit operation name.
    pub fn into_checkpoint(self, io_operation: &'static str) -> CheckpointError {
        match self {
            Error::Checkpoint(error) => error,
            Error::Io(error) => CheckpointError::io(error, io_operation, JsonObject::new()),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Checkpoint(err) => write!(f, "{err}"),
            Error::Io(err) => write!(f, "{}: {err}", os_code(err)),
        }
    }
}

impl std::error::Error for Error {}

impl From<CheckpointError> for Error {
    fn from(err: CheckpointError) -> Self {
        Error::Checkpoint(err)
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Error::Io(err)
    }
}

/// Build a refusal wrapped in the lane error type.
pub fn refusal(code: &'static str, message: impl Into<String>, detail: JsonObject) -> Error {
    Error::Checkpoint(checkpoint_format::error::refusal(code, message, detail))
}

/// Build an integrity error wrapped in the lane error type.
pub fn integrity_error(
    code: &'static str,
    message: impl Into<String>,
    detail: JsonObject,
) -> Error {
    Error::Checkpoint(checkpoint_format::error::integrity_error(
        code, message, detail,
    ))
}

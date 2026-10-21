//! Typed errors — the refusal vocabulary.
//!
//! Every failure this crate reports is a [`CheckpointError`] carrying a
//! machine-readable `code` (`area/subcode`), a human message, and structured
//! `detail`. Codes are stable and preserved byte-for-byte; callers and the
//! conformance corpus match on them. Codes for conditions that have no named
//! refusal in the original design (malformed JSON, wrong head shape) are
//! listed in the crate-level docs.

use std::fmt;

use crate::value::{JsonObject, JsonValue};

/// The error class: the four checkpoint error kinds, plus `Io`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// The caller asked for something the laws forbid, or handed us a bad
    /// argument (`CheckpointRefusal`).
    Refusal,
    /// Stored bytes did not match the address they were stored under
    /// (`CheckpointIntegrityError`).
    Integrity,
    /// A sealed ENV entry could not be opened (`CheckpointKeyError`).
    Key,
    /// The per-project single-writer lock is held elsewhere
    /// (`CheckpointLockError`).
    Lock,
    /// A raw OS error propagated from a syscall. The errno spelling
    /// lives in `detail["code"]` (injected by
    /// [`CheckpointError::io`]); the cannot-tell vocabulary in
    /// `docs/STORE-FORMAT.md` §7.1 matches on that spelling.
    Io,
}

impl ErrorKind {
    /// The class name this kind has in the original object model. `Io`
    /// corresponds to no checkpoint class: it is a raw error, so this is
    /// `"Error"`.
    pub fn js_class_name(self) -> &'static str {
        match self {
            ErrorKind::Refusal => "CheckpointRefusal",
            ErrorKind::Integrity => "CheckpointIntegrityError",
            ErrorKind::Key => "CheckpointKeyError",
            ErrorKind::Lock => "CheckpointLockError",
            ErrorKind::Io => "Error",
        }
    }
}

/// A typed checkpoint error: `code`, message, structured detail.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckpointError {
    pub kind: ErrorKind,
    /// Machine-readable `area/subcode` string. Codes are byte-exact and
    /// stable; see crate docs for the additions.
    pub code: &'static str,
    pub message: String,
    pub detail: JsonObject,
}

impl CheckpointError {
    pub fn new(
        kind: ErrorKind,
        code: &'static str,
        message: impl Into<String>,
        detail: JsonObject,
    ) -> Self {
        CheckpointError {
            kind,
            code,
            message: message.into(),
            detail,
        }
    }
}

impl fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for CheckpointError {}

/// Build a refusal from `(code, message, detail)`.
pub fn refusal(
    code: &'static str,
    message: impl Into<String>,
    detail: JsonObject,
) -> CheckpointError {
    CheckpointError::new(ErrorKind::Refusal, code, message, detail)
}

/// Build an integrity error (`CheckpointIntegrityError`).
pub fn integrity_error(
    code: &'static str,
    message: impl Into<String>,
    detail: JsonObject,
) -> CheckpointError {
    CheckpointError::new(ErrorKind::Integrity, code, message, detail)
}

/// Build a key error (`CheckpointKeyError`).
pub fn key_error(
    code: &'static str,
    message: impl Into<String>,
    detail: JsonObject,
) -> CheckpointError {
    CheckpointError::new(ErrorKind::Key, code, message, detail)
}

/// Build a lock error (`CheckpointLockError`).
pub fn lock_error(
    code: &'static str,
    message: impl Into<String>,
    detail: JsonObject,
) -> CheckpointError {
    CheckpointError::new(ErrorKind::Lock, code, message, detail)
}

impl CheckpointError {
    /// Wrap a raw OS error. The errno spelling (`ENOENT`, `EACCES`, `EIO`, …)
    /// becomes BOTH `code` and `detail["code"]` — that is exactly where
    /// callers and the cannot-tell vocabulary read it. An
    /// explicitly provided `code` key in `detail` is NOT overwritten.
    pub fn io(err: std::io::Error, message: impl Into<String>, mut detail: JsonObject) -> Self {
        let spelling = crate::os_code::errno_spelling(&err);
        if !detail.contains_key("code") {
            detail.set("code", JsonValue::from(spelling));
        }
        CheckpointError::new(ErrorKind::Io, spelling, message, detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::JsonValue;

    #[test]
    fn carries_code_message_detail() {
        let err = refusal(
            "canonical/non-integer",
            "canonical encoding refuses a non-integer number at $",
            JsonObject::from([("path", JsonValue::Str("$".to_string()))]),
        );
        assert_eq!(err.kind, ErrorKind::Refusal);
        assert_eq!(err.code, "canonical/non-integer");
        assert_eq!(
            err.detail.get("path"),
            Some(&JsonValue::Str("$".to_string()))
        );
        assert!(format!("{err}").starts_with("canonical/non-integer: "));
    }

    #[test]
    fn kinds_match_js_classes() {
        assert_eq!(ErrorKind::Refusal.js_class_name(), "CheckpointRefusal");
        assert_eq!(
            ErrorKind::Integrity.js_class_name(),
            "CheckpointIntegrityError"
        );
        assert_eq!(ErrorKind::Key.js_class_name(), "CheckpointKeyError");
        assert_eq!(ErrorKind::Lock.js_class_name(), "CheckpointLockError");
        // Io models a raw OS error with an errno `.code`, not a checkpoint class.
        assert_eq!(ErrorKind::Io.js_class_name(), "Error");
    }

    #[test]
    fn io_injects_errno_spelling_without_overwriting() {
        let raw = std::io::Error::from_raw_os_error(2);
        let err = CheckpointError::io(raw, "could not read the thing", JsonObject::new());
        assert_eq!(err.kind, ErrorKind::Io);
        assert_eq!(err.code, "ENOENT");
        assert_eq!(err.detail.get("code"), Some(&JsonValue::from("ENOENT")));

        // 5 is EIO on POSIX and ERROR_ACCESS_DENIED (EACCES) on Windows; the
        // test is about the code being kept, so use the platform's own number.
        let (raw_code, spelled) = if cfg!(windows) {
            (5, "EACCES")
        } else {
            (5, "EIO")
        };
        let raw = std::io::Error::from_raw_os_error(raw_code);
        let err = CheckpointError::io(
            raw,
            "could not write the thing",
            JsonObject::from([("code", JsonValue::from("CUSTOM"))]),
        );
        // An explicit detail.code wins; the field code still carries the errno.
        assert_eq!(err.code, spelled);
        assert_eq!(err.detail.get("code"), Some(&JsonValue::from("CUSTOM")));
    }
}

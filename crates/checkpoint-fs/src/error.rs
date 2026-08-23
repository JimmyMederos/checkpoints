//! Typed error constructors for the `fs/` refusal vocabulary.
//!
//! Codes in the `fs/` area are Rust-only additions (the JS engine either
//! propagated raw OS errors or used lane-level codes like
//! `files/scope-escapes-root`). They follow the B1 law of
//! `rust-campaign/FS-THREAT-MODEL.md` §8: budget and containment refusals are
//! typed, name path/role/limit, and never silently truncate. Raw OS errors
//! that are not classifiable here propagate through
//! [`CheckpointError::io`], which preserves the Node errno spelling per C8.

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

/// `fs/path-invalid` — the path string never reaches the filesystem (C5).
pub fn path_invalid(path: &str, reason: &'static str) -> CheckpointError {
    refusal(
        "fs/path-invalid",
        format!("refusing invalid relative path {path:?}: {reason}"),
        JsonObject::from([
            ("path", JsonValue::from(path)),
            ("reason", JsonValue::from(reason)),
        ]),
    )
}

/// `fs/type-mismatch` — the opened handle is not the type the operation
/// requires (C4: type checks happen on the handle / its lstat, never on a
/// prior walk's belief).
pub fn type_mismatch(path: &str, expected: &'static str, actual: &'static str) -> CheckpointError {
    refusal(
        "fs/type-mismatch",
        format!("{path:?}: expected {expected}, found {actual}"),
        JsonObject::from([
            ("path", JsonValue::from(path)),
            ("expected", JsonValue::from(expected)),
            ("actual", JsonValue::from(actual)),
        ]),
    )
}

/// `fs/budget-exceeded` — modeled on `files/file-too-large`
/// (`src/files-lane.mjs:430-433`): a refusal naming path, role, size, limit.
pub fn budget_exceeded(path: &str, role: &str, size: u64, limit: u64) -> CheckpointError {
    refusal(
        "fs/budget-exceeded",
        format!("{path:?}: {size} bytes exceeds the {role} budget of {limit} bytes"),
        JsonObject::from([
            ("path", JsonValue::from(path)),
            ("role", JsonValue::from(role)),
            (
                "size",
                JsonValue::from(i64::try_from(size).unwrap_or(i64::MAX)),
            ),
            (
                "limit",
                JsonValue::from(i64::try_from(limit).unwrap_or(i64::MAX)),
            ),
        ]),
    )
}

/// Wrap a raw OS error with operation context. ENOENT is handled by callers
/// as *absent* before reaching this; anything here propagates with its Node
/// errno spelling intact (C8).
pub fn io(err: std::io::Error, op: &'static str, path: &str) -> CheckpointError {
    // ONLY the fallback backend's distinguished marker maps to the typed
    // platform gap (Gate 2 exit revision): generic Unsupported errors keep
    // their own spelling so an unrelated "unsupported operation" is never
    // misdiagnosed as a whole-platform gap.
    let is_gap = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<crate::backend::PlatformGap>())
        .is_some();
    if is_gap {
        return platform_unavailable(op);
    }
    CheckpointError::io(
        err,
        format!("{op} failed for {path:?}"),
        JsonObject::from([("op", JsonValue::from(op)), ("path", JsonValue::from(path))]),
    )
}

/// `fs/platform-unavailable` — the selected fallback backend refused an
/// operation because the platform has no certified containment backend
/// (Gate 2 exit compile subgate). Fail-closed by construction.
pub fn platform_unavailable(operation: &'static str) -> CheckpointError {
    refusal(
        "fs/platform-unavailable",
        format!("{operation}: this platform has no certified checkpoint-fs backend"),
        JsonObject::from([("operation", JsonValue::from(operation))]),
    )
}

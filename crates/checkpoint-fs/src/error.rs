//! Typed error constructors for the `fs/` refusal vocabulary.
//!
//! Codes in the `fs/` area are typed refusals (raw OS errors propagate
//! otherwise, next to lane-level codes like
//! `files/scope-escapes-root`). They follow the B1 law of
//! `docs/FS-THREAT-MODEL.md` §8: budget and containment refusals are
//! typed, name path/role/limit, and never silently truncate. Raw OS errors
//! that are not classifiable here propagate through
//! [`CheckpointError::io`], which preserves the errno spelling per C8.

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
/// a refusal naming path, role, size, limit.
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
/// as *absent* before reaching this; anything here propagates with its
/// errno spelling intact (C8).
pub fn io(err: std::io::Error, op: &'static str, path: &str) -> CheckpointError {
    // ONLY the fallback backend's distinguished marker maps to the typed
    // platform gap: generic Unsupported errors keep
    // their own spelling so an unrelated "unsupported operation" is never
    // misdiagnosed as a whole-platform gap.
    let is_gap = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<crate::backend::PlatformGap>())
        .is_some();
    if is_gap {
        return platform_unavailable(op);
    }
    match err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<crate::backend::NameCrossing>())
    {
        Some(crate::backend::NameCrossing::Crossed) => return name_crossing(path),
        Some(crate::backend::NameCrossing::CannotTell(why)) => {
            return name_crossing_unknown(path, why)
        }
        None => {}
    }
    if let Some(refused) = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<crate::backend::WorkspaceRefusal>())
    {
        return workspace_refusal(refused, op, path);
    }
    if let Some(held_up) = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<crate::backend::HeldUp>())
    {
        return held_up_error(*held_up, op, path);
    }
    // A backend that cannot read a link's target (Windows: symbolic links,
    // junctions and every other reparse point) says so; name the path and
    // what to do instead of a bare "readlink failed".
    if op == "readlink" && err.kind() == std::io::ErrorKind::Unsupported {
        return link_unsupported(path);
    }
    let mut detail =
        JsonObject::from([("op", JsonValue::from(op)), ("path", JsonValue::from(path))]);
    // An OS error keeps its meaning in the errno code. An error built with a
    // message of its own (an injected fault, a backend's explanation) has no
    // errno to carry it, so the message and the detail keep that text.
    let message = match err
        .raw_os_error()
        .is_none()
        .then(|| err.get_ref())
        .flatten()
    {
        Some(cause) => {
            let cause = cause.to_string();
            let message = format!("{op} failed for {path:?}: {cause}");
            detail.set("cause", JsonValue::from(cause));
            message
        }
        None => format!("{op} failed for {path:?}"),
    };
    CheckpointError::io(err, message, detail)
}

/// `fs/link-unsupported` — the path is a symbolic link, junction or other
/// reparse point encountered in the tree being observed, and this platform's
/// backend cannot record or compare it yet. The link is never followed.
pub fn link_unsupported(path: &str) -> CheckpointError {
    refusal(
        "fs/link-unsupported",
        format!(
            "{path:?} is a symbolic link, junction or other reparse point; ckpt does not save, compare or restore links on Windows yet, and it never follows one"
        ),
        JsonObject::from([
            ("path", JsonValue::from(path)),
            (
                "hint",
                JsonValue::from(concat!(
                    "move the link out of the project and run the command again. ",
                    "A line in .ckptignore lets `save` skip it. ",
                    "Whole-tree `diff`, `load` and `restore-files` still refuse while the link is in the tree, ignored or not. ",
                    "`take` refuses when the selection includes the link or a path beneath it",
                )),
            ),
        ]),
    )
}

/// `fs/mount-boundary` — the kernel refused to open a directory because it
/// is a mount point (`EXDEV` under `RESOLVE_NO_XDEV`): a bind mount, another
/// filesystem, a container volume. Nothing beneath it was entered. It is a
/// typed refusal, not an I/O failure, so the caller can say what it meant.
pub fn mount_boundary(path: &str) -> CheckpointError {
    refusal(
        "fs/mount-boundary",
        format!("{path:?} is a mount point; it was not entered"),
        JsonObject::from([("path", JsonValue::from(path))]),
    )
}

/// `fs/mount-guard-unavailable` — an operation that must not cross a mount
/// needs a kernel that can refuse to (`openat2` `RESOLVE_NO_XDEV`, Linux
/// 5.6), and this one cannot, so the operation is refused rather than done
/// without the guarantee.
pub fn mount_guard_unavailable(path: &str) -> CheckpointError {
    refusal(
        "fs/mount-guard-unavailable",
        format!(
            "{path:?}: this system cannot be made to refuse to cross a mount (openat2              RESOLVE_NO_XDEV needs Linux 5.6 or newer), so it will not descend here"
        ),
        JsonObject::from([("path", JsonValue::from(path))]),
    )
}

/// `fs/mount-boundary` on Windows: the entry at `path` is reached under a
/// name that is not its own (a bind link, Windows 11 24H2), so it lies
/// outside the directory being walked. Nothing was opened beneath it, read
/// through it, or changed.
pub fn name_crossing(path: &str) -> CheckpointError {
    refusal(
        "fs/mount-boundary",
        format!("{path:?} is a bind link (another directory's or file's contents shown under this name); it was not entered"),
        JsonObject::from([
            ("path", JsonValue::from(path)),
            ("hint", JsonValue::from("remove the bind link (RemoveBindLink, or the tool that made it) or move the work out from under it, then run the command again")),
        ]),
    )
}

/// `fs/mount-guard-unavailable` on Windows: the volume could not say whether
/// the entry at `path` is the directory's own (FAT, exFAT and some network
/// shares do not list an entry's names), so ckpt does not open it.
pub fn name_crossing_unknown(path: &str, why: &str) -> CheckpointError {
    refusal(
        "fs/mount-guard-unavailable",
        format!("{path:?}: this volume cannot show that the name is the directory's own entry and not a bind link, so ckpt will not open it ({why}); ckpt supports NTFS volumes on Windows"),
        JsonObject::from([("path", JsonValue::from(path))]),
    )
}

/// `fs/held-open`, `why` "no-answer": a call that waited for another program
/// to let go of the entry was given up, and did nothing. The message says no
/// more than is known (see [`crate::backend::HeldUp`]).
fn held_up_error(held_up: crate::backend::HeldUp, op: &'static str, path: &str) -> CheckpointError {
    refusal(
        "fs/held-open",
        format!(
            "{op} gave up on {path:?}: {held_up}. ckpt left it exactly as it is. Close the program \
             that has it open and run the command again"
        ),
        JsonObject::from([
            ("op", JsonValue::from(op)),
            ("path", JsonValue::from(path)),
            ("why", JsonValue::from("no-answer")),
            (
                "waited_ms",
                JsonValue::from(i64::try_from(held_up.waited().as_millis()).unwrap_or(i64::MAX)),
            ),
        ]),
    )
}

/// `fs/platform-unavailable` — the selected fallback backend refused an
/// operation because the platform has no certified containment backend
/// Fail-closed by construction.
pub fn platform_unavailable(operation: &'static str) -> CheckpointError {
    refusal(
        "fs/platform-unavailable",
        format!("{operation}: ckpt cannot do this safely on this platform yet (there is no filesystem backend that guarantees it stays inside the directory)"),
        JsonObject::from([("operation", JsonValue::from(operation))]),
    )
}

/// What a workspace removal or a private directory refuses (Windows parity
/// B5, B6), as its typed code:
///
/// - `fs/case-sensitive-directory`: a directory that compares names exactly;
/// - `fs/reparse-point-refused`: a reparse point that is not a link (a cloud
///   files placeholder, WOF, dedup, a socket, a container layer);
/// - `fs/delete-semantics-unavailable`: the volume cannot delete the way a
///   workspace removal must (POSIX semantics, ignoring read-only), and no
///   fallback that changes the entry first is taken;
/// - `fs/private-dir-changed`: a private directory's owner or access list is
///   not what ckpt made;
/// - `fs/unsupported-volume`: not a local, fixed NTFS volume;
/// - `fs/cloud-sync-root`: inside a cloud files sync root (OneDrive).
pub fn workspace_refusal(
    refused: &crate::backend::WorkspaceRefusal,
    op: &'static str,
    path: &str,
) -> CheckpointError {
    use crate::backend::WorkspaceRefusal as R;
    let (code, hint) = match refused {
        R::CaseSensitive => (
            "fs/case-sensitive-directory",
            "ckpt does not support case-sensitive directories on Windows yet; `fsutil file \
             setCaseSensitiveInfo <dir> disable` turns it off when no two names in it differ \
             only by case",
        ),
        R::ReparseTag(_) => (
            "fs/reparse-point-refused",
            "it was not removed; if it is a cloud files placeholder, move it out of the synced \
             folder first (deleting it there deletes it in the cloud), or remove it yourself",
        ),
        R::DeleteSemantics(_) => (
            "fs/delete-semantics-unavailable",
            "workspaces need an NTFS volume on Windows 10 1709 or later",
        ),
        R::PrivateDirChanged(_) => (
            "fs/private-dir-changed",
            "ckpt made this directory private and someone changed who may use it since, so \
             nothing in it is trusted or removed; look at it yourself: files in it can be yours",
        ),
        R::Volume(_) => (
            "fs/unsupported-volume",
            "workspaces need a local, fixed NTFS volume on Windows",
        ),
        R::CloudSync(_) => (
            "fs/cloud-sync-root",
            "ckpt does not keep workspaces in a OneDrive or other sync client's folder: a \
             delete there reaches the cloud",
        ),
    };
    refusal(
        code,
        format!("{op} refused for {path:?}: {refused}"),
        JsonObject::from([
            ("op", JsonValue::from(op)),
            ("path", JsonValue::from(path)),
            ("reason", JsonValue::from(refused.to_string())),
            ("hint", JsonValue::from(hint)),
        ]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_keeps_a_cause_only_an_error_of_its_own_carries() {
        let err = io(std::io::Error::other("injected fault"), "sync dir", "src");
        assert_eq!(err.message, "sync dir failed for \"src\": injected fault");
        assert_eq!(
            err.detail.get("cause").and_then(JsonValue::as_str),
            Some("injected fault")
        );
        // An OS error's meaning is its errno code; the message is unchanged.
        // Raw error 5 is EIO on Unix and ERROR_ACCESS_DENIED on Windows.
        let (raw, code) = if cfg!(windows) {
            (5, "EACCES")
        } else {
            (5, "EIO")
        };
        let err = io(std::io::Error::from_raw_os_error(raw), "sync dir", "src");
        assert_eq!(err.code, code);
        assert_eq!(err.message, "sync dir failed for \"src\"");
        assert!(err.detail.get("cause").is_none());
        let err = io(std::io::ErrorKind::NotFound.into(), "open", "x");
        assert_eq!(err.message, "open failed for \"x\"");
    }
}

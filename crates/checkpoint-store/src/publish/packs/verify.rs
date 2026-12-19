//! Verification and in-place durability flushing for an existing entry at
//! `objects/pack/<name>.pack` before reusing it on pack publication or GC
//! recovery.

#[cfg(target_os = "macos")]
use checkpoint_cas::pack::PACK_DIR;
use checkpoint_cas::pack::{hex_from_raw, PackError, PackFile, RawHash};
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{FileId, PlatformRootedDir, SyncVerified};

/// Outcome of attempting to flush an already-verified existing pack file in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FlushOutcome {
    /// The verified inode was flushed durably to storage in place.
    Flushed,
    /// Flushing could not be confirmed durable on the verified inode (for
    /// example an ACL-denied write handle or I/O error). Callers fail closed
    /// and leave the existing pack untouched at its canonical name.
    Unavailable(FlushFailure),
    /// The destination vanished, became non-regular, or changed `FileId`
    /// between verification and flush. Must refuse.
    IdentityChanged,
}

/// Why an in-place flush failed: the OS error's errno spelling and its text,
/// carried into the `unsynced` refusal so the person can fix the cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlushFailure {
    /// Errno spelling (`"EIO"`, `"EACCES"`, `"EROFS"`, ...; `"UNKNOWN"`).
    pub(crate) code: String,
    /// The OS error message.
    pub(crate) message: String,
}

impl FlushFailure {
    #[cfg(unix)]
    fn from_io(error: &std::io::Error) -> Self {
        FlushFailure {
            code: checkpoint_format::os_code::os_code(error),
            message: error.to_string(),
        }
    }

    fn from_checkpoint(error: &CheckpointError) -> Self {
        let code = error
            .detail
            .get("code")
            .and_then(JsonValue::as_str)
            .unwrap_or(error.code)
            .to_string();
        FlushFailure {
            code,
            message: error.message.clone(),
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_FLUSH_OVERRIDE: std::cell::RefCell<Option<FlushOutcome>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_flush_outcome<T>(outcome: FlushOutcome, run: impl FnOnce() -> T) -> T {
    struct Reset(Option<FlushOutcome>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let prev = self.0.take();
            TEST_FLUSH_OVERRIDE.with(|cell| *cell.borrow_mut() = prev);
        }
    }
    let prev = TEST_FLUSH_OVERRIDE.with(|cell| cell.borrow_mut().replace(outcome));
    let _guard = Reset(prev);
    run()
}

/// A stand-in OS failure for tests that force [`FlushOutcome::Unavailable`].
#[cfg(test)]
pub(crate) fn test_flush_failure() -> FlushFailure {
    FlushFailure {
        code: "EIO".to_string(),
        message: "Input/output error (os error 5)".to_string(),
    }
}

/// What to do about a refused existing pack. A pack refused for what it IS
/// (absent, not regular, invalid, corrupt, missing an object, or a different
/// file than the one checked) may be inspected or removed; one refused only
/// because it could not be flushed was VERIFIED INTACT and may hold the only
/// copy of older checkpoints' objects, so its hint never suggests removing it.
fn recover_hint(reason: &str, cause: Option<&FlushFailure>) -> String {
    match (reason, cause) {
        ("unsynced", Some(cause)) => format!(
            "the existing pack in objects/pack/ is intact (it verified) but could not be flushed to disk ({}: {}). Do NOT remove it: it may hold the only copy of older checkpoints' objects. Fix the cause (permissions on the file or objects/pack/, a read-only or full volume, another program holding the file open) and re-run",
            cause.code, cause.message
        ),
        _ => "run `verify`; inspect or remove the unexpected or damaged entry in objects/pack/, then re-run"
            .to_string(),
    }
}

fn refuse_existing_pack(
    rel: &str,
    pack_name: &str,
    reason: &str,
    detail: String,
    cause: Option<&FlushFailure>,
) -> CheckpointError {
    let mut fields = JsonObject::from([
        ("path", JsonValue::from(rel)),
        ("pack", JsonValue::from(pack_name)),
        ("reason", JsonValue::from(reason)),
        ("detail", JsonValue::from(detail.as_str())),
    ]);
    if let Some(cause) = cause {
        fields.set("os_code", JsonValue::from(cause.code.as_str()));
        fields.set("os_error", JsonValue::from(cause.message.as_str()));
    }
    fields.set("recover", JsonValue::from(recover_hint(reason, cause)));
    checkpoint_format::error::refusal(
        "pack/existing-unverified",
        format!("refusing to reuse existing entry at {rel:?}: {detail}"),
        fields,
    )
}

/// Verify an existing entry at `rel` (`objects/pack/<pack_name>.pack`) and
/// make it durable in place before reusing it:
///
/// 1. Open no-follow as a regular file through the held store authority.
/// 2. Validate header, version, footer, index checksum, entry ranges, and name
///    binding (`PackFile::open`).
/// 3. Stream-verify every entry header and payload SHA-256 (`PackFile::verify_body`).
/// 4. Confirm every hash in `required` is present in the index.
/// 5. Flush the verified inode durably in place (`sync_regular_file_verified`,
///    which on Windows clears `FILE_ATTRIBUTE_READONLY` on the verified handle,
///    calls `FlushFileBuffers` through a verified write handle, and restores
///    the attribute). If durability cannot be confirmed, fail closed and leave
///    the existing pack untouched at its canonical name.
/// 6. Re-witness the entry's identity and root binding on EVERY return path.
pub(crate) fn verify_existing_pack_file(
    root: &PlatformRootedDir,
    rel: &str,
    pack_name: &str,
    required: &[RawHash],
) -> Result<(), CheckpointError> {
    verify_existing_pack_with_flush(root, rel, pack_name, required, flush_existing_pack)
}

pub(super) fn verify_existing_pack_with_flush<F>(
    root: &PlatformRootedDir,
    rel: &str,
    pack_name: &str,
    required: &[RawHash],
    flush: F,
) -> Result<(), CheckpointError>
where
    F: FnOnce(&PlatformRootedDir, &str, &PackFile, FileId) -> FlushOutcome,
{
    root.revalidate_binding()?;
    let refuse =
        |reason: &str, detail: String| refuse_existing_pack(rel, pack_name, reason, detail, None);
    let file = match root.open_regular_file(rel) {
        Ok(Some(file)) => file,
        Ok(None) => {
            return Err(refuse(
                "absent",
                "existing pack entry vanished before verification".to_string(),
            ));
        }
        Err(error) if error.code == "fs/type-mismatch" => {
            return Err(refuse("not-regular", error.message));
        }
        Err(error) => return Err(error),
    };
    let verified_id = checkpoint_fs::file_id(&file)
        .map_err(|e| checkpoint_fs::error::io(e, "witness existing pack identity", rel))?;
    let pack = PackFile::open(pack_name.to_string(), file).map_err(|error| match error {
        PackError::Io(io_err) => checkpoint_fs::error::io(io_err, "read existing pack", rel),
        other => refuse("invalid-pack", other.to_string()),
    })?;
    pack.verify_body().map_err(|error| match error {
        PackError::Io(io_err) => checkpoint_fs::error::io(io_err, "verify existing pack", rel),
        other => refuse("corrupt-pack", other.to_string()),
    })?;
    for hash in required {
        if pack.index.find(hash).is_none() {
            return Err(refuse(
                "missing-object",
                format!(
                    "existing pack does not contain required object {}",
                    hex_from_raw(hash)
                ),
            ));
        }
    }
    let flush_outcome = flush(root, rel, &pack, verified_id);
    if matches!(flush_outcome, FlushOutcome::IdentityChanged) {
        return Err(refuse(
            "identity",
            "existing pack entry changed identity before flush".to_string(),
        ));
    }
    #[cfg(target_os = "macos")]
    if matches!(flush_outcome, FlushOutcome::Flushed) {
        root.sync_ancestor_directories(PACK_DIR)?;
    }
    let fresh = match root.open_regular_file(rel) {
        Ok(Some(file)) => file,
        Ok(None) => {
            return Err(refuse(
                "absent",
                "existing pack entry vanished during verification".to_string(),
            ));
        }
        Err(error) if error.code == "fs/type-mismatch" => {
            return Err(refuse("not-regular", error.message));
        }
        Err(error) => return Err(error),
    };
    let now_id = checkpoint_fs::file_id(&fresh)
        .map_err(|e| checkpoint_fs::error::io(e, "re-witness existing pack identity", rel))?;
    if now_id != verified_id {
        return Err(refuse(
            "identity",
            "existing pack entry changed identity during verification".to_string(),
        ));
    }
    root.revalidate_binding()?;
    match flush_outcome {
        FlushOutcome::Flushed => Ok(()),
        FlushOutcome::Unavailable(cause) => Err(refuse_existing_pack(
            rel,
            pack_name,
            "unsynced",
            format!(
                "existing pack verified intact but could not be flushed durably in place ({}: {}); left untouched at its canonical name",
                cause.code, cause.message
            ),
            Some(&cause),
        )),
        FlushOutcome::IdentityChanged => unreachable!(),
    }
}

/// Flush the verified pack file durably in place through the held authority.
fn flush_existing_pack(
    root: &PlatformRootedDir,
    rel: &str,
    pack: &PackFile,
    verified_id: FileId,
) -> FlushOutcome {
    #[cfg(test)]
    if let Some(forced) = TEST_FLUSH_OVERRIDE.with(|cell| cell.borrow().clone()) {
        return forced;
    }
    // Through the very descriptor that was verified first. Only a refusal to
    // flush through a read descriptor (`fsync_needs_write_handle`) goes on
    // to a verified write handle: a writeback error (EIO, ENOSPC, ...) is
    // reported once per open file description, so a fresh descriptor's flush
    // could succeed and hide it. Anything else fails closed here.
    #[cfg(unix)]
    checkpoint_fs::barriers::file();
    #[cfg(unix)]
    match pack.file.sync_all() {
        Ok(()) => return FlushOutcome::Flushed,
        Err(error) if checkpoint_fs::fsync_needs_write_handle(&error) => {}
        Err(error) => return FlushOutcome::Unavailable(FlushFailure::from_io(&error)),
    }
    #[cfg(not(unix))]
    let _ = pack;
    match root.sync_regular_file_verified(rel, verified_id) {
        Ok(SyncVerified::Synced) => FlushOutcome::Flushed,
        Ok(SyncVerified::IdentityChanged) => FlushOutcome::IdentityChanged,
        Err(error) => FlushOutcome::Unavailable(FlushFailure::from_checkpoint(&error)),
    }
}

/// An `unsynced` refusal names the OS cause and never tells the person to
/// remove the pack: it verified intact and may hold the only copy of objects.
#[cfg(test)]
pub(crate) fn assert_unsynced_carries_cause(err: &checkpoint_format::CheckpointError) {
    assert_eq!(
        err.detail.get("os_code").and_then(JsonValue::as_str),
        Some("EIO"),
        "{err}"
    );
    assert!(
        err.detail
            .get("os_error")
            .and_then(JsonValue::as_str)
            .is_some_and(|text| text.contains("Input/output error")),
        "{err}"
    );
    assert!(err.message.contains("EIO"), "{err}");
    let hint = err
        .detail
        .get("recover")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    assert!(hint.contains("intact"), "{hint}");
    assert!(hint.contains("EIO"), "{hint}");
    assert!(hint.contains("Do NOT remove"), "{hint}");
    assert!(!hint.contains("inspect or remove"), "{hint}");
}

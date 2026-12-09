//! Verification and in-place durability flushing for an existing entry at
//! `objects/pack/<name>.pack` before reusing it on pack publication or GC
//! recovery.

#[cfg(target_os = "macos")]
use checkpoint_cas::pack::PACK_DIR;
use checkpoint_cas::pack::{hex_from_raw, PackError, PackFile, RawHash};
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{FileId, PlatformRootedDir, SyncVerified};

/// Outcome of attempting to flush an already-verified existing pack file in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlushOutcome {
    /// The verified inode was flushed durably to storage in place.
    Flushed,
    /// Flushing could not be confirmed durable on the verified inode (for
    /// example an ACL-denied write handle or I/O error). Callers fail closed
    /// and leave the existing pack untouched at its canonical name.
    Unavailable,
    /// The destination vanished, became non-regular, or changed `FileId`
    /// between verification and flush. Must refuse.
    IdentityChanged,
}

#[cfg(test)]
thread_local! {
    static TEST_FLUSH_OVERRIDE: std::cell::Cell<Option<FlushOutcome>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_flush_outcome<T>(outcome: FlushOutcome, run: impl FnOnce() -> T) -> T {
    struct Reset(Option<FlushOutcome>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_FLUSH_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let prev = TEST_FLUSH_OVERRIDE.with(|cell| cell.replace(Some(outcome)));
    let _guard = Reset(prev);
    run()
}

fn refuse_existing_pack(
    rel: &str,
    pack_name: &str,
    reason: &str,
    detail: String,
) -> CheckpointError {
    checkpoint_format::error::refusal(
        "pack/existing-unverified",
        format!("refusing to reuse existing entry at {rel:?}: {detail}"),
        JsonObject::from([
            ("path", JsonValue::from(rel)),
            ("pack", JsonValue::from(pack_name)),
            ("reason", JsonValue::from(reason)),
            ("detail", JsonValue::from(detail)),
            (
                "recover",
                JsonValue::from(
                    "run `verify`; inspect or remove the unexpected or damaged entry in objects/pack/, then re-run",
                ),
            ),
        ]),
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
        |reason: &str, detail: String| refuse_existing_pack(rel, pack_name, reason, detail);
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
    if flush_outcome == FlushOutcome::IdentityChanged {
        return Err(refuse(
            "identity",
            "existing pack entry changed identity before flush".to_string(),
        ));
    }
    #[cfg(target_os = "macos")]
    if flush_outcome == FlushOutcome::Flushed {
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
        FlushOutcome::Unavailable => Err(refuse(
            "unsynced",
            "existing pack verified intact but could not be flushed durably in place; left untouched at its canonical name"
                .to_string(),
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
    if let Some(forced) = TEST_FLUSH_OVERRIDE.with(|cell| cell.get()) {
        return forced;
    }
    #[cfg(unix)]
    if pack.file.sync_all().is_ok() {
        return FlushOutcome::Flushed;
    }
    #[cfg(not(unix))]
    let _ = pack;
    match root.sync_regular_file_verified(rel, verified_id) {
        Ok(SyncVerified::Synced) => FlushOutcome::Flushed,
        Ok(SyncVerified::IdentityChanged) => FlushOutcome::IdentityChanged,
        Err(_) => FlushOutcome::Unavailable,
    }
}

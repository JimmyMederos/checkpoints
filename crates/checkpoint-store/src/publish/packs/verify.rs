//! Verification and durability flushing for an existing entry at
//! `objects/pack/<name>.pack` before reusing it on pack publication or GC
//! recovery.

#[cfg(target_os = "macos")]
use checkpoint_cas::pack::PACK_DIR;
use checkpoint_cas::pack::{hex_from_raw, PackError, PackFile, RawHash};
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::PlatformRootedDir;

/// Result of verifying an existing regular file at `objects/pack/<name>.pack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExistingPackSync {
    /// Verified regular file, flushed durably to disk, and identity-confirmed.
    Synced,
    /// Verified regular file containing every required object, but its handle
    /// could not be flushed durably in place (for example on Windows when a
    /// write-capable handle for `FlushFileBuffers` cannot be opened); the caller
    /// should atomically rename its own already-synced copy over it instead of
    /// trusting cached bytes.
    NeedsReplace,
}

/// Verify an existing entry at `rel` (`objects/pack/<pack_name>.pack`) before
/// trusting it:
///
/// 1. Open no-follow as a regular file through the held store authority.
/// 2. Validate header, version, footer, index checksum, entry ranges, and name
///    binding (`PackFile::open`).
/// 3. Stream-verify every entry header and payload SHA-256 (`PackFile::verify_body`).
/// 4. Confirm every hash in `required` is present in the index.
/// 5. Flush the file through a handle that allows `sync_all` (`FlushFileBuffers`
///    needs write access on Windows). If flushing cannot be done, report
///    [`ExistingPackSync::NeedsReplace`] so the caller atomically replaces the
///    entry with its own synced staging copy.
/// 6. Re-witness the entry's identity and root binding before reporting
///    [`ExistingPackSync::Synced`].
pub(crate) fn verify_existing_pack_file(
    root: &PlatformRootedDir,
    rel: &str,
    pack_name: &str,
    required: &[RawHash],
) -> Result<ExistingPackSync, CheckpointError> {
    verify_existing_pack_with_flush(root, rel, pack_name, required, flush_existing_pack)
}

pub(super) fn verify_existing_pack_with_flush<F>(
    root: &PlatformRootedDir,
    rel: &str,
    pack_name: &str,
    required: &[RawHash],
    flush: F,
) -> Result<ExistingPackSync, CheckpointError>
where
    F: FnOnce(&PlatformRootedDir, &str, &PackFile, checkpoint_fs::FileId) -> bool,
{
    root.revalidate_binding()?;
    let refuse = |reason: &str, detail: String| {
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
    };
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
    if !flush(root, rel, &pack, verified_id) {
        return Ok(ExistingPackSync::NeedsReplace);
    }
    #[cfg(target_os = "macos")]
    root.sync_ancestor_directories(PACK_DIR)?;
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
    Ok(ExistingPackSync::Synced)
}

/// Flush the verified pack file through a handle that permits `sync_all`.
///
/// On Unix, `fsync` works on the already-held read-only descriptor (falling
/// back to a write-open handle if a filesystem refuses `fsync` on read-only).
/// On Windows, `FlushFileBuffers` requires `GENERIC_WRITE`, so we open a
/// no-follow write handle through the held authority, confirm it names the
/// exact verified inode, and flush it. Returns `false` if flushing could not
/// be completed so the caller atomically replaces the file with its own synced
/// staging copy instead of trusting cached bytes.
fn flush_existing_pack(
    root: &PlatformRootedDir,
    rel: &str,
    pack: &PackFile,
    verified_id: checkpoint_fs::FileId,
) -> bool {
    #[cfg(unix)]
    if pack.file.sync_all().is_ok() {
        return true;
    }
    #[cfg(not(unix))]
    let _ = pack;
    let Ok(Some(writable)) = root.open_regular_file_write(rel) else {
        return false;
    };
    if checkpoint_fs::file_id(&writable).ok() != Some(verified_id) {
        return false;
    }
    writable.sync_all().is_ok()
}

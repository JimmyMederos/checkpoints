//! The files lane, captured into a store: every save goes through
//! [`captured_files_lane_with_notices`].

use checkpoint_format::{CheckpointError, JsonValue};

use crate::publish::Publisher;

use checkpoint_capture::payload::{capture_files_cached, CaptureOutcome, CaptureRequest};
use checkpoint_fs::PlatformRootedDir;

/// A publishing `CaptureSink`: every captured file's bytes flow to the CAS
/// exactly once (single pass; no whole-capture buffering).
struct PublishingSink<'a, 'b> {
    batch: &'a mut crate::publish::PublishBatch<'b>,
}

impl checkpoint_capture::payload::CaptureSink for PublishingSink<'_, '_> {
    fn blob(&mut self, bytes: &[u8]) -> Result<String, CheckpointError> {
        Ok(self.batch.publish_bytes("files", bytes)?.hash.into_string())
    }

    /// Capture already hashed these exact bytes while it read them; the
    /// batch does not hash them again.
    fn blob_prehashed(
        &mut self,
        bytes: &[u8],
        sha256_hex: &str,
    ) -> Result<String, CheckpointError> {
        Ok(self
            .batch
            .publish_bytes_prehashed("files", bytes, sha256_hex)?
            .hash
            .into_string())
    }

    /// Historical presence hint, retained for the CaptureSink API. Capture
    /// always calls blob_prehashed instead, so dedup verifies existing
    /// content and can repair corruption rather than accepting a size match.
    fn has_blob(&mut self, hash: &str, size: u64) -> bool {
        self.batch.holds(hash, size)
    }
}

/// A no-op race probe: production captures observe nothing between
/// observation rounds (the stability protocol itself does the detecting).
struct NoProbe;

impl checkpoint_capture::stable_read::RaceProbe for NoProbe {}

/// A structured notice (data, never text): code plus rows, split into
/// loud and quiet notices.
#[derive(Debug, Clone)]
pub struct Notice {
    pub code: String,
    pub level: String,
    /// The real count of skipped entries (rows are capped at 8).
    pub total_skipped: usize,
    pub rows: Vec<(String, String)>,
}

/// Refuse a capture root that is the store (by identity: a link to it, a
/// case variant of its name) or lies inside it (by canonical path: a link
/// into it). Capturing either would publish the store's own files as
/// project data.
fn refuse_root_in_store(
    root: &PlatformRootedDir,
    root_path: &std::path::Path,
    store: &PlatformRootedDir,
    store_path: &std::path::Path,
) -> Result<(), CheckpointError> {
    let store_identity = store.identity();
    // Ancestry is read from the held root handle (`..` opened by the kernel
    // from the directory itself), so it describes the directory the capture
    // walks, not whatever a path names now. Where the backend cannot open a
    // parent by handle (Windows), the paths the two held handles report are
    // compared (by volume GUID, so a volume without a drive letter works). Either
    // answers for the topology as it stands; a program renaming directories
    // with deliberate timing during the save is outside the filesystem model
    // (FS-THREAT-MODEL §1, H169). Any failure to establish the relationship
    // refuses the save.
    let inside = root.identity() == store_identity
        || match root.has_ancestor(store_identity)? {
            Some(inside) => inside,
            None => match (root.held_path()?, store.held_path()?) {
                (Some(root), Some(store)) => root.starts_with(store),
                _ => {
                    let canonical = |path: &std::path::Path| {
                        std::fs::canonicalize(path).map_err(|e| {
                            checkpoint_fs::error::io(e, "resolve", &path.display().to_string())
                        })
                    };
                    canonical(root_path)?.starts_with(canonical(store_path)?)
                }
            },
        };
    if !inside {
        return Ok(());
    }
    Err(checkpoint_format::error::refusal(
        "files/root-inside-store",
        format!(
            "the directory to save, {}, is the store {} or lies inside it; a save never \
             records the store's own files. Nothing was saved. Save the project directory \
             instead (--root <project>).",
            root_path.display(),
            store_path.display()
        ),
        checkpoint_format::JsonObject::from([
            (
                "root",
                checkpoint_format::JsonValue::from(root_path.display().to_string()),
            ),
            (
                "store",
                checkpoint_format::JsonValue::from(store_path.display().to_string()),
            ),
        ]),
    ))
}

/// Capture the tree at `root_path` into the store's objects and return the
/// `files` lane payload for [`checkpoint`](super::checkpoint) or
/// [`save_prefix`](super::save_prefix), with the structured capture notices.
pub fn captured_files_lane_with_notices(
    publisher: &Publisher,
    root_path: &std::path::Path,
    request: &CaptureRequest,
) -> Result<(JsonValue, Vec<Notice>), CheckpointError> {
    // Where anyone can mount over a directory (macOS), this authority
    // refuses to cross a mount in every open, the content reads included
    // (`checkpoint_fs::UNPRIVILEGED_MOUNTS`), so a mount that appears after
    // the walk listed the tree is never read through.
    let mut root = PlatformRootedDir::open(root_path)?;
    // The capture never reads the store, however the root or the store is
    // spelled: a root that IS the store, or lies inside it, refuses; below
    // the root, the store's identity is forbidden to every open (the walk
    // skips it as the store; a content read through it refuses).
    let store_identity = publisher.rooted().identity();
    refuse_root_in_store(
        &root,
        root_path,
        publisher.rooted(),
        &publisher.paths().root,
    )?;
    root.forbid_identity(store_identity);
    // The stat cache lives inside the store, keyed by the capture root, and
    // is read and written through the store handle the publisher holds.
    let cache = checkpoint_capture::StatCacheOptions::in_store(
        std::sync::Arc::new(publisher.rooted().try_clone()?),
        &publisher.paths().root,
        &checkpoint_capture::payload::root_identity(root_path),
    );
    // Blobs are published as ONE batch: staged without per-object fsync,
    // then synced/renamed/dir-synced in parallel, all complete BEFORE
    // `with_batch` returns, i.e. before any manifest or record can name them.
    let outcome: CaptureOutcome = publisher.with_batch(|batch| {
        capture_files_cached(
            root_path,
            &root,
            // The pinned public signature borrows the request; capture_files
            // owns one. Field-for-field reconstruction preserves byte
            // behavior exactly (the request types are clone-shaped but
            // CaptureRequest is not derive(Clone) in checkpoint-capture).
            CaptureRequest {
                store_root: request.store_root.clone(),
                floor_paths: request.floor_paths.clone(),
                ignore: request.ignore.clone(),
                scope_selectors: request.scope_selectors.clone(),
                root_id: request.root_id.clone(),
                max_file_bytes: request.max_file_bytes,
                budgets: request.budgets,
                captured_at: request.captured_at.clone(),
            },
            &mut PublishingSink { batch },
            &NoProbe,
            Some(&cache),
        )
    })?;
    let notices = outcome
        .notices
        .into_iter()
        .map(|n| Notice {
            code: n.code.to_string(),
            level: n.level.to_string(),
            total_skipped: n.total_skipped,
            rows: n.rows.into_iter().map(|row| (row.path, row.kind)).collect(),
        })
        .collect();
    Ok((outcome.payload, notices))
}

/// [`captured_files_lane_with_notices`] for a caller that renders none.
pub fn captured_files_lane(
    publisher: &Publisher,
    root_path: &std::path::Path,
    request: &CaptureRequest,
) -> Result<JsonValue, CheckpointError> {
    Ok(captured_files_lane_with_notices(publisher, root_path, request)?.0)
}

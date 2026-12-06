//! The lock-time recheck of the objects a save is about to name.
//!
//! Capture, and every "do we already hold this object?" decision it makes
//! (the batch's `holds`, the pack index, the stat cache), run BEFORE the
//! store lock: holding the lock across a capture would serialise every
//! agent's cold save. An object that was only deduped, never written, can
//! therefore be swept by a collection between that decision and the lock: an
//! old unreferenced object past the grace window is exactly what GC collects,
//! and a save in flight is invisible to it until its record exists.
//!
//! [`Publisher::ensure_referenced_objects`] closes the window. The save calls
//! it UNDER the lock, before the first manifest or the record is written
//! (GC takes the same lock, so nothing can sweep after the check):
//!
//! 1. every blob the files lane names is looked up against a REFRESHED pack
//!    set (in memory) and, for a large one, its loose address (an lstat);
//! 2. each one that is absent, or present at the wrong size, is read again
//!    from the tree the save was captured from, hashed, and required to still
//!    equal the hash the payload names;
//! 3. the survivors are republished in one batch, which returns only when
//!    they are durable where readers will find them.
//!
//! If a file no longer holds the captured bytes, nothing is written and the
//! save refuses `save/tree-changed`: the caller re-runs the save, which
//! captures the new bytes. The batch law is unchanged: a record is published
//! only after every object it references is durable.

use std::collections::BTreeMap;
use std::path::Path;

use checkpoint_cas::pack::raw_from_hex;
use checkpoint_fs::ByteBudget;

use super::*;

/// What a files-lane payload says about one blob.
struct Wanted {
    size: u64,
    /// One path that holds it (the first, in payload order).
    path: String,
}

/// Every distinct blob named by the `file` entries of a files-lane payload.
fn referenced_blobs(payload: &JsonValue) -> BTreeMap<String, Wanted> {
    let mut wanted = BTreeMap::new();
    let entries = payload
        .as_object()
        .and_then(|payload| payload.get("entries"))
        .and_then(JsonValue::as_array);
    for entry in entries.into_iter().flatten() {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        if entry.get("kind").and_then(JsonValue::as_str) != Some("file") {
            continue;
        }
        let (Some(hash), Some(size), Some(path)) = (
            entry.get("hash").and_then(JsonValue::as_str),
            entry.get("size").and_then(JsonValue::as_int),
            entry.get("path").and_then(JsonValue::as_str),
        ) else {
            continue;
        };
        let Ok(size) = u64::try_from(size) else {
            continue;
        };
        wanted.entry(hash.to_string()).or_insert_with(|| Wanted {
            size,
            path: path.to_string(),
        });
    }
    wanted
}

impl Publisher {
    /// Whether `hash` is findable right now at exactly `size` bytes: in the
    /// given pack set (memory only) or at its loose address (one lstat).
    /// `false` is always safe: the caller republishes.
    fn findable(
        &self,
        packs: Option<&checkpoint_cas::pack::PackSet>,
        hash: &str,
        size: u64,
    ) -> bool {
        if let Some(set) = packs {
            if raw_from_hex(hash)
                .and_then(|raw| set.size_of(&raw))
                .is_some_and(|len| len == size)
            {
                return true;
            }
        }
        let Ok(hash) = ContentHash::new(hash.to_string()) else {
            return false;
        };
        let path = self
            .paths()
            .objects_dir
            .join(hash.shard())
            .join(hash.as_str());
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == size)
    }

    /// Under the store lock, before the save publishes anything that names
    /// them: make sure every blob of the files lane `payload` is still in the
    /// store, republishing from `tree` (the directory it was captured from)
    /// any that vanished. Returns how many were republished. See the module
    /// doc for the argument.
    pub fn ensure_referenced_objects(
        &self,
        payload: &JsonValue,
        tree: &Path,
    ) -> Result<usize, CheckpointError> {
        self.revalidate_objects(payload, Some(tree), None)
    }

    pub(crate) fn ensure_referenced_objects_from(
        &self,
        payload: &JsonValue,
        source: &crate::save::CaptureSourceReader<'_>,
    ) -> Result<usize, CheckpointError> {
        self.revalidate_objects(payload, None, Some(source))
    }

    fn revalidate_objects(
        &self,
        payload: &JsonValue,
        tree: Option<&Path>,
        source: Option<&crate::save::CaptureSourceReader<'_>>,
    ) -> Result<usize, CheckpointError> {
        let wanted = referenced_blobs(payload);
        if wanted.is_empty() {
            return Ok(0);
        }
        // A fresh listing: the set loaded at capture time predates whatever
        // a collection or merge has done since.
        let packs = if self.packs_enabled() {
            Some(self.blob_reader()?.refresh_pack_set()?)
        } else {
            None
        };
        let missing: Vec<(&String, &Wanted)> = wanted
            .iter()
            .filter(|(hash, blob)| !self.findable(packs.as_deref(), hash, blob.size))
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }
        let opened;
        let read_opened;
        let source = if let Some(source) = source {
            source
        } else {
            opened = PlatformRootedDir::open(tree.expect("path or held source is supplied"))?;
            read_opened = |path: &str, budget| opened.read_file_bounded(path, budget);
            &read_opened
        };
        self.with_batch(|batch| {
            for (hash, blob) in &missing {
                let bytes = source(
                    &blob.path,
                    ByteBudget {
                        role: "republish-source",
                        bytes: blob.size,
                    },
                )
                .ok()
                .flatten();
                // Same bytes, or no save: a file edited since capture would
                // otherwise be filed under the hash of its earlier content.
                let intact = bytes
                    .as_deref()
                    .filter(|bytes| sha256_hex(bytes) == **hash && bytes.len() as u64 == blob.size);
                let Some(bytes) = intact else {
                    return Err(checkpoint_format::error::refusal(
                        "save/tree-changed",
                        format!(
                            "{} changed after it was captured, and the object it was captured as \
                             is no longer in the store; nothing was saved, run the save again",
                            blob.path
                        ),
                        JsonObject::from([
                            ("path", JsonValue::from(blob.path.as_str())),
                            ("hash", JsonValue::from(hash.as_str())),
                            ("retryable", JsonValue::Bool(true)),
                        ]),
                    ));
                };
                batch.publish_bytes_prehashed("files", bytes, hash)?;
            }
            Ok(())
        })?;
        Ok(missing.len())
    }
}

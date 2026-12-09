//! Packs on the write side: streaming a pack under `tmp/`, making it durable
//! and visible, and consolidating small packs (docs/STORE-FORMAT.md §11).
//!
//! # Writing
//!
//! [`PackWriter`] appends entries (`codec | hash | len | bytes`) to a staged
//! file under `tmp/` through a buffered writer; only the in-memory index
//! grows. There is no per-object fsync and no per-object rename. When the
//! batch ends (or the pack would exceed [`PACK_TARGET_BYTES`]) the index and
//! footer are appended and the pack is made durable by
//! [`Publisher::finalize_pack`]: fsync the file, rename it NO-REPLACE into
//! `objects/pack/<name>.pack`, and (at the end of the batch) fsync
//! `objects/pack/`. The batch law holds only after that last step.
//!
//! An existing entry at `objects/pack/<name>.pack` is reused ONLY if it is a
//! regular file opened no-follow through the held store authority whose header,
//! index, and every entry header and payload hash validate and contain every
//! required object; otherwise publication refuses and leaves existing packs
//! untouched.
//!
//! # Consolidation
//!
//! One pack per save would make every command load hundreds of indexes, so
//! after a save has published its record, and while it still holds the store
//! lock, if the store holds more than [`PACK_MERGE_TRIGGER`] packs,
//! the SMALLEST packs are merged: sorted ascending, the two smallest, then
//! each next pack while it is no larger than twice the sum so far and the
//! total stays within [`PACK_TARGET_BYTES`]. That is geometric: a pack is
//! rewritten only when merged with peers of comparable size, so write
//! amplification is O(log) and the pack count stays O(log(total/min) +
//! total/target). One call merges at most [`PACK_MERGE_BYTES_PER_SAVE`] (64
//! MiB) of input, because it runs under the store lock that every writer
//! waits for; only a backlog past [`PACK_MERGE_HARD_LIMIT`] packs may spend up
//! to [`PACK_TARGET_BYTES`] in one call.
//! Every entry is REHASHED on the way through; a merge that meets a corrupt
//! entry is abandoned (nothing is propagated, nothing removed), the pack is
//! reported and left in place, and the other packs are merged without it.
//! The new pack is durable before any input is unlinked; a crash in between
//! leaves duplicates across packs, harmless.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Write};

use checkpoint_cas::pack::{
    encode_entry_header, encode_header, encode_tail, hex_from_raw, HashKeyed, IndexEntry, PackSet,
    RawHash, ENTRY_HEADER_LEN, HEADER_LEN, PACK_DIR, PACK_MERGE_TRIGGER, PACK_TARGET_BYTES,
};
use checkpoint_cas::BlobReader;
use checkpoint_format::Sha256;
use checkpoint_fs::{PlatformDir, StagedPublication};

use super::*;

const WRITE_BUFFER: usize = 256 * 1024;

/// The most pack input one call of [`Publisher::consolidate_packs`] reads,
/// rehashes and rewrites. A save runs it while it holds the store lock, and
/// the other writers wait for that lock (30 s by default), so the work done
/// under it has a ceiling: 64 MiB is well under a second of I/O. A backlog
/// is worked off over the following saves.
pub const PACK_MERGE_BYTES_PER_SAVE: u64 = 64 * 1024 * 1024;

/// Past this many packs the backlog is itself the problem (every command
/// loads every index), and one call may merge up to [`PACK_TARGET_BYTES`].
pub const PACK_MERGE_HARD_LIMIT: usize = 4 * PACK_MERGE_TRIGGER;

#[cfg(target_os = "macos")]
const CONSOLIDATION_NOT_DURABLE: &str = "pack/consolidation-not-durable";

#[cfg(target_os = "macos")]
fn consolidation_not_durable(
    error: CheckpointError,
    operation: &str,
    outcome: &str,
) -> CheckpointError {
    checkpoint_format::error::refusal(
        CONSOLIDATION_NOT_DURABLE,
        format!("could not {operation} ({error}); {outcome}"),
        JsonObject::from([("cause", JsonValue::from(error.code))]),
    )
}

/// Milliseconds since the Unix epoch (0 if the clock is before it).
pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A pack being streamed into a staged file under `tmp/`.
struct OpenPack<'p> {
    staged: StagedPublication<'p, PlatformDir>,
    out: BufWriter<File>,
    entries: Vec<IndexEntry>,
    /// Bytes written so far (== the next entry's offset).
    len: u64,
}

/// A complete pack file (index and footer written, not yet synced).
pub(super) struct FinishedPack<'p> {
    staged: StagedPublication<'p, PlatformDir>,
    pub(super) name: String,
    pub(super) required: Vec<RawHash>,
}

impl<'p> OpenPack<'p> {
    fn start(publisher: &'p Publisher) -> Result<OpenPack<'p>, CheckpointError> {
        let staging = try_staging_name(publisher.entropy.as_ref(), "pack")?;
        let staged = publisher.root.stage_named_publication(
            "tmp",
            &staging,
            &[],
            checkpoint_fs::PublishOptions::ATOMIC_ONLY,
        )?;
        let file = staged
            .file()
            .try_clone()
            .map_err(|e| checkpoint_fs::error::io(e, "clone pack staging handle", "tmp"))?;
        let mut out = BufWriter::with_capacity(WRITE_BUFFER, file);
        out.write_all(&encode_header())
            .map_err(|e| checkpoint_fs::error::io(e, "write pack header", "tmp"))?;
        Ok(OpenPack {
            staged,
            out,
            entries: Vec::new(),
            len: HEADER_LEN,
        })
    }

    fn append(
        &mut self,
        raw: &RawHash,
        bytes: &[u8],
        written_at_ms: u64,
    ) -> Result<(), CheckpointError> {
        let io = |e| checkpoint_fs::error::io(e, "write pack entry", "tmp");
        self.entries.push(IndexEntry {
            hash: *raw,
            offset: self.len,
            len: bytes.len() as u64,
            written_at_ms,
        });
        self.out
            .write_all(&encode_entry_header(raw, bytes.len() as u64))
            .map_err(io)?;
        self.out.write_all(bytes).map_err(io)?;
        self.len += ENTRY_HEADER_LEN + bytes.len() as u64;
        Ok(())
    }

    fn finish(mut self) -> Result<FinishedPack<'p>, CheckpointError> {
        let tail = encode_tail(&mut self.entries, self.len);
        self.out
            .write_all(&tail.bytes)
            .and_then(|()| self.out.flush())
            .map_err(|e| checkpoint_fs::error::io(e, "write pack index", "tmp"))?;
        let required = self.entries.iter().map(|entry| entry.hash).collect();
        Ok(FinishedPack {
            staged: self.staged,
            name: tail.name,
            required,
        })
    }
}

/// Streams objects into one pack at a time, rolling at `target` bytes.
pub(super) struct PackWriter<'p> {
    publisher: &'p Publisher,
    open: Option<OpenPack<'p>>,
    target: u64,
}

impl<'p> PackWriter<'p> {
    pub(super) fn new(publisher: &'p Publisher, target: u64) -> PackWriter<'p> {
        PackWriter {
            publisher,
            open: None,
            target,
        }
    }

    /// Append one object. Returns the previous pack, finished, when this
    /// entry would have pushed it past the target size.
    pub(super) fn append(
        &mut self,
        raw: &RawHash,
        bytes: &[u8],
        written_at_ms: u64,
    ) -> Result<Option<FinishedPack<'p>>, CheckpointError> {
        let mut rolled = None;
        if let Some(open) = &self.open {
            if !open.entries.is_empty()
                && open.len + ENTRY_HEADER_LEN + bytes.len() as u64 > self.target
            {
                rolled = self.finish()?;
            }
        }
        if self.open.is_none() {
            self.open = Some(OpenPack::start(self.publisher)?);
        }
        if let Some(open) = &mut self.open {
            open.append(raw, bytes, written_at_ms)?;
        }
        Ok(rolled)
    }

    /// Finish the current pack, if it holds anything. An empty pack is
    /// swept, never published.
    pub(super) fn finish(&mut self) -> Result<Option<FinishedPack<'p>>, CheckpointError> {
        match self.open.take() {
            Some(open) if !open.entries.is_empty() => open.finish().map(Some),
            Some(open) => {
                open.staged.discard();
                Ok(None)
            }
            None => Ok(None),
        }
    }
}

/// What the durability steps learned about `objects/pack/`.
#[derive(Default)]
pub(super) struct PackDirState {
    /// `objects/pack/` was looked at (and created if it was absent) for
    /// this batch, so later packs skip the check.
    pub(super) checked: bool,
    /// A pack was renamed into place: the directory needs its fsync.
    pub(super) dirty: bool,
    /// Held staging parents for deferred pack and loose-object renames.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    staging_parents: std::collections::BTreeMap<(u64, u64), checkpoint_fs::PlatformRootedDir>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl PackDirState {
    pub(super) fn track_staging_parent(
        &mut self,
        staged: &StagedPublication<'_, PlatformDir>,
    ) -> Result<(), CheckpointError> {
        let id = staged.staging_parent_identity()?;
        if let std::collections::btree_map::Entry::Vacant(entry) =
            self.staging_parents.entry((id.device, id.inode))
        {
            entry.insert(staged.hold_staging_parent()?);
        }
        Ok(())
    }

    pub(super) fn sync_staging_parents(&self) -> Result<(), CheckpointError> {
        for parent in self.staging_parents.values() {
            parent.sync_held_directory()?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn track_held_staging_parent(&mut self, parent: checkpoint_fs::PlatformRootedDir) {
        let id = parent.identity();
        self.staging_parents
            .entry((id.device, id.inode))
            .or_insert(parent);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn has_staging_parents(&self) -> bool {
        !self.staging_parents.is_empty()
    }

    /// An earlier publication we deduped against may have missed this
    /// barrier. Include the current tmp/ once, even in a mixed batch.
    #[cfg(target_os = "linux")]
    pub(super) fn track_reused_staging_parent(
        &mut self,
        root: &checkpoint_fs::PlatformRootedDir,
    ) -> Result<(), CheckpointError> {
        root.revalidate_binding()?;
        match root.open_child_root("tmp") {
            Ok(parent) => {
                self.track_held_staging_parent(parent);
                Ok(())
            }
            Err(error) if error.code == "ENOENT" => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// What [`Publisher::consolidate_packs`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MergeReport {
    /// Number of merges completed.
    pub merges: usize,
    /// Input packs unlinked after their replacement was durable.
    pub removed_inputs: usize,
    /// `(pack name, object hash)`: a corrupt entry met on the way; that pack
    /// was left untouched.
    pub corrupt: Vec<(String, String)>,
}

/// Which packs to merge: indices into `sizes` (pack file lengths), or
/// `None`. Pure; see the module doc for the geometric rule.
pub fn plan_merge(sizes: &[(usize, u64)]) -> Option<Vec<usize>> {
    plan_merge_within(sizes, PACK_TARGET_BYTES)
}

/// [`plan_merge`] with the group's total input capped at `cap` bytes (never
/// above [`PACK_TARGET_BYTES`], the size of a pack).
pub fn plan_merge_within(sizes: &[(usize, u64)], cap: u64) -> Option<Vec<usize>> {
    let cap = cap.min(PACK_TARGET_BYTES);
    let mut sorted: Vec<(usize, u64)> = sizes.to_vec();
    sorted.sort_by_key(|&(_, len)| len);
    let mut group: Vec<usize> = Vec::new();
    let mut sum: u64 = 0;
    for (i, (index, len)) in sorted.iter().enumerate() {
        let fits = sum.saturating_add(*len) <= cap;
        let geometric = i < 2 || *len <= sum.saturating_mul(2);
        if !(fits && geometric) {
            break;
        }
        group.push(*index);
        sum += len;
    }
    (group.len() >= 2).then_some(group)
}

impl Publisher {
    /// Whether this store may hold packs: its `store.json` speaks schema
    /// major >= 2. Read once. Anything unreadable answers `false`: writing
    /// loose objects is always safe.
    pub(crate) fn packs_enabled(&self) -> bool {
        *self.packs_enabled.get_or_init(|| {
            let Ok(Some(bytes)) = self.root.read_file_bounded(
                checkpoint_format::config::STORE_FILE,
                ByteBudget::STORE_CONFIG,
            ) else {
                return false;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                return false;
            };
            checkpoint_format::decode_config(&text, &self.paths.root.display().to_string())
                .is_ok_and(|config| config.allows_packs())
        })
    }

    /// The authority-bound reader over this store (shares the loaded pack
    /// set with every other user of it).
    pub fn blob_reader(&self) -> Result<&BlobReader, CheckpointError> {
        if let Some(reader) = self.reader.get() {
            return Ok(reader);
        }
        let reader = BlobReader::from_authority(&self.paths, &self.root)?;
        Ok(self.reader.get_or_init(|| reader))
    }

    /// Make a finished pack durable and visible: fsync the file, then
    /// rename it no-replace into `objects/pack/`. `seams` selects the
    /// batch's crash seams (`save:pack-*`). The rename parents' fsync is the
    /// caller's, once per batch ([`Publisher::sync_pack_dirs`]); on Linux,
    /// creating `objects/pack/` here syncs `objects/` at `mkdir` time.
    pub(super) fn finalize_pack(
        &self,
        pack: FinishedPack<'_>,
        state: &mut PackDirState,
        seams: bool,
    ) -> Result<String, CheckpointError> {
        if seams {
            crate::seam::crash_point("save:pack-written-unsynced");
        }
        pack.staged.sync_file()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        state.track_staging_parent(&pack.staged)?;
        if seams {
            crate::seam::crash_point("save:pack-synced-unrenamed");
        }
        if !state.checked {
            let absent = self.root.metadata(PACK_DIR)?.is_none();
            #[cfg(target_os = "linux")]
            if absent {
                self.root.ensure_dir_all_for_publish(PACK_DIR)?;
            }
            #[cfg(not(target_os = "linux"))]
            let _ = absent;
            state.checked = true;
        }
        self.promote_pack(
            pack.staged,
            &pack.name,
            &pack.required,
            checkpoint_fs::PublishOptions::ATOMIC_ONLY,
        )?;
        state.dirty = true;
        if seams {
            crate::seam::crash_point("save:pack-renamed-dir-unsynced");
        }
        Ok(pack.name)
    }

    fn promote_pack(
        &self,
        staged: StagedPublication<'_, PlatformDir>,
        pack_name: &str,
        required: &[RawHash],
        options: checkpoint_fs::PublishOptions<'_>,
    ) -> Result<(), CheckpointError> {
        let file_name = format!("{pack_name}.pack");
        let rel = format!("{PACK_DIR}/{file_name}");
        if self.root.metadata(&rel)?.is_some() {
            self.verify_existing_pack(&rel, pack_name, required)?;
            staged.discard();
            return Ok(());
        }
        if let Err(error) = staged.promote_noreplace(PACK_DIR, &file_name, options) {
            // Only a collision reported by the rename itself can be a lost
            // race. Post-rename verification failures and other errors still
            // refuse immediately on every platform.
            if !is_promote_collision(&error) {
                return Err(error);
            }
            self.verify_existing_pack(&rel, pack_name, required)?;
        }
        Ok(())
    }

    /// Reuse an existing entry at `objects/pack/<name>.pack` ONLY if it is a
    /// regular file opened no-follow through the held store authority whose
    /// header, footer, index, and every entry header and payload hash validate
    /// and contain every hash in `required`.
    fn verify_existing_pack(
        &self,
        rel: &str,
        pack_name: &str,
        required: &[RawHash],
    ) -> Result<(), CheckpointError> {
        self.root.revalidate_binding()?;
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
        let file = match self.root.open_regular_file(rel) {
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
        let pack =
            checkpoint_cas::pack::PackFile::open(pack_name.to_string(), file).map_err(|error| {
                match error {
                    checkpoint_cas::pack::PackError::Io(io_err) => {
                        checkpoint_fs::error::io(io_err, "read existing pack", rel)
                    }
                    other => refuse("invalid-pack", other.to_string()),
                }
            })?;
        pack.verify_body().map_err(|error| match error {
            checkpoint_cas::pack::PackError::Io(io_err) => {
                checkpoint_fs::error::io(io_err, "verify existing pack", rel)
            }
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
        #[cfg(unix)]
        pack.file
            .sync_all()
            .map_err(|e| checkpoint_fs::error::io(e, "sync existing pack", rel))?;
        #[cfg(target_os = "macos")]
        self.root.sync_ancestor_directories(PACK_DIR)?;
        let fresh = match self.root.open_regular_file(rel) {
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
        self.root.revalidate_binding()?;
        Ok(())
    }

    /// Sync the held staging parents on Linux and macOS, and
    /// `objects/pack/` when used.
    /// A caller that may create `pack/` also syncs `objects/`.
    pub(super) fn sync_pack_dirs(&self, state: &PackDirState) -> Result<(), CheckpointError> {
        #[cfg(target_os = "macos")]
        state.sync_staging_parents()?;
        self.sync_pack_destination(state)?;
        #[cfg(target_os = "linux")]
        state.sync_staging_parents()?;
        Ok(())
    }

    pub(super) fn sync_pack_destination(
        &self,
        state: &PackDirState,
    ) -> Result<(), CheckpointError> {
        if state.dirty {
            self.root.sync_directory(PACK_DIR)?;
        }
        Ok(())
    }

    /// Merge small packs while the store holds more than
    /// [`PACK_MERGE_TRIGGER`].
    ///
    /// Call it ONLY while holding the store lock (the argument is that
    /// proof): a merge reads every input, writes a replacement and unlinks
    /// the inputs, so run unlocked it could overlap a collection's inventory
    /// of the same packs or a second merge. Under the lock it is
    /// serialised with both, and with every save's presence recheck. A crash
    /// at any point still leaves only harmless duplicates (the replacement
    /// is durable before any input is unlinked).
    pub fn consolidate_packs(
        &self,
        _held: &crate::lock::StoreLock,
    ) -> Result<MergeReport, CheckpointError> {
        let mut report = MergeReport::default();
        if !self.packs_enabled() {
            return Ok(report);
        }
        let reader = self.blob_reader()?;
        // Fixed at the first pass, from how big the backlog is, and spent
        // down by every merge of this call.
        let mut budget: Option<u64> = None;
        let mut left_alone: HashSet<String> = HashSet::new();
        loop {
            let set = reader.refresh_pack_set()?;
            if set.packs().len() <= PACK_MERGE_TRIGGER {
                break;
            }
            let sizes: Vec<(usize, u64)> = set
                .packs()
                .iter()
                .enumerate()
                .filter(|(_, p)| !left_alone.contains(&p.name))
                .map(|(i, p)| (i, p.index.file_len))
                .collect();
            let allowed = *budget.get_or_insert(if set.packs().len() > PACK_MERGE_HARD_LIMIT {
                PACK_TARGET_BYTES
            } else {
                PACK_MERGE_BYTES_PER_SAVE
            });
            let Some(group) = plan_merge_within(&sizes, allowed) else {
                break;
            };
            let total: u64 = group.iter().map(|&i| set.packs()[i].index.file_len).sum();
            budget = Some(allowed.saturating_sub(total));
            match self.merge_group(&set, &group)? {
                MergeStep::Merged { removed } => {
                    report.merges += 1;
                    report.removed_inputs += removed;
                }
                MergeStep::Corrupt { pack, hash } => {
                    left_alone.insert(pack.clone());
                    report.corrupt.push((pack, hash));
                }
            }
        }
        Ok(report)
    }

    /// Consolidation runs after the save already has a durable receipt.
    pub(crate) fn consolidate_after_save(&self, lock: &crate::lock::StoreLock) {
        let result = self.consolidate_packs(lock);
        #[cfg(target_os = "macos")]
        if let Err(error) = result {
            if error.code == CONSOLIDATION_NOT_DURABLE {
                use checkpoint_format::late_warnings::{record_late_warning, LateWarning};
                record_late_warning(LateWarning::Typed(error));
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = result;
    }

    fn merge_group(&self, set: &PackSet, group: &[usize]) -> Result<MergeStep, CheckpointError> {
        // One entry per distinct hash: the first copy, the OLDEST timestamp.
        let mut chosen: HashKeyed<(usize, IndexEntry, u64)> = HashKeyed::default();
        for &pack_index in group {
            for entry in &set.packs()[pack_index].index.entries {
                chosen
                    .entry(entry.hash)
                    .and_modify(|c| c.2 = c.2.min(entry.written_at_ms))
                    .or_insert((pack_index, *entry, entry.written_at_ms));
            }
        }
        let mut order: Vec<(usize, IndexEntry, u64)> = chosen.into_values().collect();
        order.sort_unstable_by_key(|(pack_index, entry, _)| (*pack_index, entry.offset));

        let mut writer = PackWriter::new(self, u64::MAX);
        for (pack_index, entry, written_at_ms) in order {
            let pack = &set.packs()[pack_index];
            let bytes = pack
                .read_entry(&entry)
                .map_err(|e| checkpoint_fs::error::io(e, "read pack entry", &pack.name))?;
            let digest: RawHash = Sha256::digest(&bytes);
            if digest != entry.hash {
                // Never propagate a corrupt entry. The writer's staged file
                // is swept by its Drop; every input stays untouched.
                return Ok(MergeStep::Corrupt {
                    pack: pack.name.clone(),
                    hash: hex_from_raw(&entry.hash),
                });
            }
            writer.append(&entry.hash, &bytes, written_at_ms)?;
        }
        let Some(finished) = writer.finish()? else {
            return Ok(MergeStep::Merged { removed: 0 });
        };
        let mut state = PackDirState::default();
        let replacement = self
            .finalize_pack(finished, &mut state, false)
            .and_then(|output| {
                self.sync_pack_dirs(&state)?;
                Ok(output)
            });
        #[cfg(target_os = "macos")]
        let replacement = replacement.map_err(|error| {
            consolidation_not_durable(
                error,
                "make the replacement pack durable",
                "the input packs were preserved",
            )
        });
        let output = replacement?;
        crate::seam::crash_point("pack:merged-inputs-present");
        let mut removed = 0;
        for &pack_index in group {
            let name = &set.packs()[pack_index].name;
            if *name == output {
                continue;
            }
            // Best effort: a leftover input is a harmless duplicate that the
            // next merge removes.
            if self
                .root
                .remove_entry(&format!("{PACK_DIR}/{name}.pack"))
                .is_ok()
            {
                removed += 1;
            }
        }
        crate::seam::crash_point("pack:merged-inputs-removed-dir-unsynced");
        #[cfg(target_os = "macos")]
        self.root.sync_directory(PACK_DIR).map_err(|error| {
            consolidation_not_durable(
                error,
                "sync the pack directory after removing the input packs",
                "the replacement pack is durable and redundant input packs may reappear",
            )
        })?;
        #[cfg(not(target_os = "macos"))]
        let _ = self.root.sync_directory(PACK_DIR);
        Ok(MergeStep::Merged { removed })
    }
}

/// The outcome of rewriting a pack without some of its objects.
pub(crate) enum Rewrite {
    /// A durable replacement pack holding the survivors.
    Replaced,
    /// Nothing survives: no replacement was written.
    Emptied,
    /// A SURVIVING entry failed its rehash (raw hash, hex): nothing was
    /// written. Callers refuse rather than copy damage forward.
    Corrupt(String),
}

impl Publisher {
    /// GC's pack rewrite: write the entries of `pack` that are not in
    /// `drop` into a replacement pack, REHASHING each on the way (timestamps
    /// carried), and make it durable. The old pack is untouched; removing
    /// it is the caller's witnessed, staged, recoverable step.
    pub(crate) fn rewrite_pack_without(
        &self,
        pack: &checkpoint_cas::pack::PackFile,
        drop: &HashSet<RawHash>,
    ) -> Result<Rewrite, CheckpointError> {
        let mut survivors: Vec<&IndexEntry> = pack
            .index
            .entries
            .iter()
            .filter(|entry| !drop.contains(&entry.hash))
            .collect();
        if survivors.is_empty() {
            return Ok(Rewrite::Emptied);
        }
        survivors.sort_unstable_by_key(|entry| entry.offset);
        let mut writer = PackWriter::new(self, u64::MAX);
        for entry in survivors {
            let bytes = pack
                .read_entry(entry)
                .map_err(|e| checkpoint_fs::error::io(e, "read pack entry", &pack.name))?;
            let digest: RawHash = Sha256::digest(&bytes);
            if digest != entry.hash {
                return Ok(Rewrite::Corrupt(hex_from_raw(&entry.hash)));
            }
            writer.append(&entry.hash, &bytes, entry.written_at_ms)?;
        }
        let Some(finished) = writer.finish()? else {
            return Ok(Rewrite::Emptied);
        };
        let mut state = PackDirState::default();
        self.finalize_pack(finished, &mut state, false)?;
        self.sync_pack_dirs(&state)?;
        Ok(Rewrite::Replaced)
    }
}

fn is_promote_collision(error: &CheckpointError) -> bool {
    error.kind == checkpoint_format::ErrorKind::Io
        && matches!(
            error.code,
            "EEXIST" | "AlreadyExists" | "ERROR_FILE_EXISTS" | "ERROR_ALREADY_EXISTS"
        )
        && error.detail.get("op").and_then(JsonValue::as_str) == Some("promote")
}

enum MergeStep {
    Merged { removed: usize },
    Corrupt { pack: String, hash: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    mod macos;

    #[test]
    fn plan_merges_the_two_smallest_then_geometric_peers() {
        let m = 1024 * 1024;
        let sizes: Vec<(usize, u64)> = vec![(0, m), (1, m), (2, 40 * m), (3, m), (4, 2 * m)];
        let group = plan_merge(&sizes).unwrap();
        // 1+1+1+2 = 5 MiB; 40 MiB > 2 * 5 MiB so the big one stays out.
        assert_eq!(group.len(), 4);
        assert!(!group.contains(&2));
    }

    #[test]
    fn plan_never_exceeds_the_target_and_needs_two() {
        assert_eq!(plan_merge(&[(0, 10)]), None);
        assert_eq!(plan_merge(&[]), None);
        let big = PACK_TARGET_BYTES / 2 + 1;
        assert_eq!(plan_merge(&[(0, big), (1, big)]), None);
        let ok = PACK_TARGET_BYTES / 2;
        assert_eq!(plan_merge(&[(0, ok), (1, ok)]).map(|g| g.len()), Some(2));
    }

    #[test]
    fn plan_skips_peers_that_are_too_large_to_be_geometric() {
        let sizes = [(0usize, 1u64), (1, 1), (2, 1000)];
        assert_eq!(plan_merge(&sizes).unwrap().len(), 2);
    }

    #[test]
    fn promote_pack_verifies_existing_and_racing_entries() {
        use crate::publish::tests::TempRoot;
        use checkpoint_fs::PublishOptions;

        let root = TempRoot::new();
        let publisher = Publisher::open(&root.0).unwrap();
        let make_pack = |payload: &[u8]| {
            let mut writer = PackWriter::new(&publisher, u64::MAX);
            writer.append(&Sha256::digest(payload), payload, 1).unwrap();
            let pack = writer.finish().unwrap().unwrap();
            pack.staged.sync_file().unwrap();
            pack
        };

        // 1. Racing collision with truncated bytes refuses instead of reusing.
        let p1 = make_pack(b"race truncated");
        let dest1 = root.0.join(PACK_DIR).join(format!("{}.pack", p1.name));
        let race_truncated = || {
            std::fs::write(&dest1, b"CKPTPACK\x01\x00").unwrap();
        };
        let err = publisher
            .promote_pack(
                p1.staged,
                &p1.name,
                &p1.required,
                PublishOptions {
                    on_pre_promote: Some(&race_truncated),
                    ..PublishOptions::ATOMIC_ONLY
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "pack/existing-unverified", "{err}");
        assert_eq!(
            err.detail.get("reason").and_then(JsonValue::as_str),
            Some("invalid-pack"),
            "{err}"
        );

        // 2. Racing collision with a valid pack succeeds.
        std::fs::remove_file(&dest1).unwrap();
        let p2 = make_pack(b"race truncated");
        let source = root.0.join("tmp").join(p2.staged.staging_name());
        let race_valid = || {
            std::fs::copy(&source, &dest1).unwrap();
        };
        publisher
            .promote_pack(
                p2.staged,
                &p2.name,
                &p2.required,
                PublishOptions {
                    on_pre_promote: Some(&race_valid),
                    ..PublishOptions::ATOMIC_ONLY
                },
            )
            .unwrap();
        assert!(dest1.is_file());

        // 3. Existing valid pack missing a required object refuses.
        let p3 = make_pack(b"race truncated");
        let mut extra_required = p3.required.clone();
        extra_required.push(Sha256::digest(b"not in this pack"));
        let err = publisher
            .promote_pack(
                p3.staged,
                &p3.name,
                &extra_required,
                PublishOptions::ATOMIC_ONLY,
            )
            .unwrap_err();
        assert_eq!(err.code, "pack/existing-unverified", "{err}");
        assert_eq!(
            err.detail.get("reason").and_then(JsonValue::as_str),
            Some("missing-object"),
            "{err}"
        );

        // 4. Post-rename verification failure refuses on every platform (not swallowed as collision).
        let p4 = make_pack(b"post rename verify");
        let dest4 = root.0.join(PACK_DIR).join(format!("{}.pack", p4.name));
        let interfere = |point: &str| {
            if point == "save:promoted" {
                std::fs::rename(&dest4, dest4.with_extension("moved")).unwrap();
                std::fs::write(&dest4, b"impostor").unwrap();
            }
        };
        let err = publisher
            .promote_pack(
                p4.staged,
                &p4.name,
                &p4.required,
                PublishOptions {
                    on_boundary: Some(&interfere),
                    ..PublishOptions::ATOMIC_ONLY
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "fs/promote-unverified", "{err}");
    }
}

//! Moving a store's small loose objects into packs (`ckpt upgrade --repack`).
//!
//! A 1.x store keeps every object as its own file; a 2.x store packs the
//! small ones. [`Publisher::repack_loose`] converts what is already there,
//! under the store lock, in an order in which a crash at ANY step leaves a
//! store every object of which is still readable:
//!
//! 1. every loose object smaller than [`PACK_OBJECT_LIMIT`] is read and
//!    hashed against its name (a mismatch is damage: the object is reported
//!    and left exactly where it is, never copied or removed) and appended to
//!    a pack streamed under `tmp/`;
//! 2. each pack is fsynced and renamed no-replace into `objects/pack/`, and
//!    `objects/pack/` is fsynced: from here the objects are in two places;
//! 3. every packed object is read back FROM ITS PACK and re-hashed, and every
//!    object of step 1 must be accounted for: an object the pack cannot
//!    return is a refusal with the loose files untouched;
//! 4. only then are the loose files removed, and the shard directories
//!    fsynced once each.
//!
//! Between 2 and 4 duplicates exist, which readers and the collector already
//! tolerate (a loose copy and a packed copy of one object). Before 2 the pack
//! is an unreferenced staging file. After 4 the loose copies are gone and the
//! pack is durable. The crash seams are `upgrade:packs-durable-loose-present`
//! (end of 2), `upgrade:verified-loose-present` (end of 3),
//! `upgrade:loose-mid-removal` (after the first removal of 4) and
//! `upgrade:loose-removed-dirs-unsynced` (end of 4), beside the pack seams
//! `finalize_pack` fires.

use std::collections::{BTreeSet, HashSet};

use checkpoint_cas::pack::{raw_from_hex, RawHash, PACK_OBJECT_LIMIT, PACK_TARGET_BYTES};
use checkpoint_format::error::refusal;
use checkpoint_format::Sha256;
use checkpoint_fs::{ByteBudget, EntryKind};

use super::packs::{now_ms, PackDirState, PackWriter};
use super::*;

/// What a repack found and did, for the report.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RepackReport {
    /// Loose object files seen, of any size.
    pub loose_total: usize,
    /// Of those, smaller than [`PACK_OBJECT_LIMIT`]: the ones that belong in
    /// a pack.
    pub small: usize,
    pub small_bytes: u64,
    /// Loose objects at or above the limit, which stay loose by design.
    pub large: usize,
    /// Names of the packs the small objects went into (empty on a dry run).
    pub packs: Vec<String>,
    /// Objects now read back from a pack.
    pub repacked: usize,
    /// Loose files removed after the read-back.
    pub removed: usize,
    /// Objects whose bytes do not hash to their name: left in place, unread.
    pub damaged: Vec<String>,
    /// Entries under `objects/` that are not objects: left alone.
    pub unrecognised: Vec<String>,
}

/// One small loose object chosen for packing.
struct Chosen {
    raw: RawHash,
    rel: String,
    shard: String,
}

fn is_shard_name(name: &str) -> bool {
    name.len() == 2
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Publisher {
    /// Count the loose objects without reading any of them: what
    /// [`Self::repack_loose`] would do, by name and size alone.
    pub(crate) fn repack_inventory(&self) -> Result<RepackReport, CheckpointError> {
        let mut report = RepackReport::default();
        self.walk_loose(&mut report, |_, _, _| Ok(()))?;
        Ok(report)
    }

    /// Visit every loose object under `objects/` (shard, name, size, mtime in
    /// ms) in name order, counting small and large into `report`. Anything
    /// that is not a well-formed object is listed as unrecognised and not
    /// visited.
    fn walk_loose(
        &self,
        report: &mut RepackReport,
        mut visit: impl FnMut(&str, &str, (u64, u64)) -> Result<(), CheckpointError>,
    ) -> Result<(), CheckpointError> {
        let Some(mut shards) = self
            .root
            .read_dir_bounded("objects", ByteBudget::DIR_ENTRIES)?
        else {
            return Ok(());
        };
        shards.sort_by(|a, b| a.name.cmp(&b.name));
        for shard_entry in shards {
            let shard = shard_entry.name.to_string_lossy().into_owned();
            if shard == "pack" && shard_entry.kind == EntryKind::Dir {
                continue;
            }
            if !is_shard_name(&shard) || shard_entry.kind != EntryKind::Dir {
                report.unrecognised.push(format!("objects/{shard}"));
                continue;
            }
            let shard_rel = format!("objects/{shard}");
            let Some(mut entries) = self
                .root
                .read_dir_bounded(&shard_rel, ByteBudget::DIR_ENTRIES)?
            else {
                continue;
            };
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            for entry in entries {
                let name = entry.name.to_string_lossy().into_owned();
                let rel = format!("{shard_rel}/{name}");
                let well_formed = entry.kind == EntryKind::File
                    && ContentHash::new(name.clone()).is_ok()
                    && name.starts_with(&shard);
                let meta = if well_formed {
                    self.root.metadata(&rel)?
                } else {
                    None
                };
                let Some(meta) = meta.filter(|m| m.kind == EntryKind::File) else {
                    report.unrecognised.push(rel);
                    continue;
                };
                report.loose_total += 1;
                if meta.len >= PACK_OBJECT_LIMIT {
                    report.large += 1;
                    continue;
                }
                report.small += 1;
                report.small_bytes += meta.len;
                let mtime_ms = meta
                    .facts
                    .map(|f| f.mtime_ns.max(0) as u64 / 1_000_000)
                    .unwrap_or_else(now_ms)
                    .min(now_ms());
                visit(&shard, &name, (meta.len, mtime_ms))?;
            }
        }
        Ok(())
    }

    /// Move every small loose object into packs. Call with the store lock
    /// held (the argument is that proof) and on a store whose schema allows
    /// packs. See the module doc for the order and why it is crash-safe.
    pub(crate) fn repack_loose(
        &self,
        _held: &crate::lock::StoreLock,
    ) -> Result<RepackReport, CheckpointError> {
        let mut report = RepackReport::default();
        let mut chosen: Vec<Chosen> = Vec::new();
        let mut writer = PackWriter::new(self, PACK_TARGET_BYTES);
        let mut state = PackDirState::default();
        let mut pack_names: BTreeSet<String> = BTreeSet::new();

        // 1. Read, verify and stream into packs.
        let mut failure: Option<CheckpointError> = None;
        let mut damaged: Vec<String> = Vec::new();
        {
            let publisher = self;
            let mut stage = |shard: &str, name: &str, (len, mtime_ms): (u64, u64)| {
                let rel = format!("objects/{shard}/{name}");
                let bytes = publisher
                    .root
                    .read_file_bounded(
                        &rel,
                        ByteBudget {
                            role: "repack-source",
                            bytes: len,
                        },
                    )
                    .ok()
                    .flatten();
                let raw: RawHash = raw_from_hex(name).expect("a validated object name");
                match bytes {
                    Some(bytes) if Sha256::digest(&bytes).as_slice() == raw.as_slice() => {
                        if let Some(full) = writer.append(&raw, &bytes, mtime_ms)? {
                            pack_names.insert(publisher.finalize_pack(full, &mut state, true)?);
                        }
                        chosen.push(Chosen {
                            raw,
                            rel,
                            shard: shard.to_string(),
                        });
                    }
                    // Unreadable, vanished or not what its name says: leave
                    // it exactly where it is and say so.
                    _ => damaged.push(rel),
                }
                Ok(())
            };
            if let Err(error) = self.walk_loose(&mut report, &mut stage) {
                failure = Some(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        report.damaged = damaged;

        // 2. The packs become durable and visible.
        if let Some(last) = writer.finish()? {
            pack_names.insert(self.finalize_pack(last, &mut state, true)?);
        }
        #[cfg(target_os = "linux")]
        self.sync_pack_destination(&state)?;
        #[cfg(not(target_os = "linux"))]
        self.sync_pack_dirs(&state)?;
        if !pack_names.is_empty() {
            self.root.sync_directory("objects")?;
            #[cfg(target_os = "macos")]
            self.root.sync_directory("")?;
        }
        #[cfg(target_os = "linux")]
        state.sync_staging_parents()?;
        crate::seam::crash_point("upgrade:packs-durable-loose-present");

        // 3. Read every packed object back from its pack and re-hash it.
        let set = self.blob_reader()?.refresh_pack_set()?;
        let mut pending: HashSet<RawHash> = chosen.iter().map(|c| c.raw).collect();
        for name in &pack_names {
            let Some(pack) = set.packs().iter().find(|p| &p.name == name) else {
                return Err(self.upgrade_refusal(
                    "a pack written for the upgrade cannot be found again",
                    name,
                ));
            };
            for entry in &pack.index.entries {
                let bytes = pack.read_entry(entry).map_err(|e| {
                    self.upgrade_refusal(&format!("pack entry unreadable: {e}"), name)
                })?;
                let digest: RawHash = Sha256::digest(&bytes);
                if digest != entry.hash {
                    return Err(
                        self.upgrade_refusal("a packed object does not hash to its address", name)
                    );
                }
                pending.remove(&entry.hash);
            }
        }
        if !pending.is_empty() {
            return Err(self.upgrade_refusal(
                &format!(
                    "{} object(s) are not in the packs just written",
                    pending.len()
                ),
                "objects",
            ));
        }
        report.repacked = chosen.len();
        report.packs = pack_names.into_iter().collect();
        crate::seam::crash_point("upgrade:verified-loose-present");

        // 4. Only now do the loose copies go.
        let mut touched: BTreeSet<String> = BTreeSet::new();
        for object in &chosen {
            self.root.remove_entry(&object.rel)?;
            touched.insert(object.shard.clone());
            report.removed += 1;
            if report.removed == 1 {
                crate::seam::crash_point("upgrade:loose-mid-removal");
            }
        }
        crate::seam::crash_point("upgrade:loose-removed-dirs-unsynced");
        for shard in touched {
            self.root.sync_directory(&format!("objects/{shard}"))?;
        }
        Ok(report)
    }

    fn upgrade_refusal(&self, what: &str, which: &str) -> CheckpointError {
        refusal(
            "upgrade/readback-failed",
            format!("{what}; no loose object was removed"),
            JsonObject::from([("at", JsonValue::from(which))]),
        )
    }
}

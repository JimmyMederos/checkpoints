use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use checkpoint_cas::pack::{hex_from_raw, pack_stem, PackFile};
use checkpoint_format::error::refusal;
use checkpoint_format::{ApiNumber, CheckpointError, ContentHash, JsonObject, JsonValue, RecordId};
use checkpoint_fs::{ByteBudget, EntryKind, FileObservation, PlatformRootedDir, RemovalWitness};
use checkpoint_history::{render_journal_horizon, ObjectKind, ReachableSet, Root};

use super::DEFAULT_GRACE_MS;

pub(crate) struct Candidate {
    pub kind: ObjectKind,
    pub id: String,
    pub rel: String,
    pub file: String,
    pub bytes: u64,
    pub age_ms: f64,
    /// What the inventory saw of the loose file (no descriptor is held: a
    /// store may have tens of thousands of loose objects). The sweep turns
    /// it back into a live removal witness one file at a time and refuses
    /// if the name no longer denotes this exact file. `None` for an object
    /// that only exists inside packs.
    pub observed: Option<FileObservation>,
    /// When the youngest copy entered the store (loose: mtime; packed: the
    /// index's `written_at_ms`). GC's grace window reads this, never a
    /// pack file's mtime.
    pub modified_ms: f64,
    /// Indexes into [`CollectionPlan::packs`] of every pack holding a copy.
    pub packed: Vec<usize>,
}

/// A pack found by the inventory: its path, the witness that is the only
/// authority to remove it, and its index loaded FROM THE WITNESSED INODE
/// (what the plan decided about is exactly what a rewrite copies from and
/// what a removal deletes).
pub(crate) struct PlannedPack {
    pub name: String,
    pub rel: String,
    pub witness: RemovalWitness,
    pub file: PackFile,
}

pub(crate) struct Withheld {
    pub kind: ObjectKind,
    pub id: String,
    pub bytes: u64,
    pub age_ms: f64,
}

pub(crate) struct CollectionPlan {
    pub collectable: Vec<Candidate>,
    pub collectable_bytes: f64,
    pub withheld: Vec<Withheld>,
    pub withheld_bytes: f64,
    pub kept_bytes: f64,
    pub kept_objects: usize,
    pub missing: Vec<String>,
    pub roots: Vec<Root>,
    pub records_walked: i64,
    pub grace_ms: f64,
    pub journal: JsonObject,
    pub swept: bool,
    pub packs: Vec<PlannedPack>,
}

fn number(value: f64) -> JsonValue {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if value.fract() == 0.0 && (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) {
        JsonValue::Int(value as i64)
    } else {
        JsonValue::ApiNumber(ApiNumber::finite(value).expect("finite GC number"))
    }
}

/// Age in whole milliseconds, clamped at zero for a future timestamp.
pub(crate) fn age_ms(now: f64, modified_ms: f64) -> Option<f64> {
    let elapsed = now - modified_ms;
    elapsed.is_finite().then(|| elapsed.floor().max(0.0))
}

fn bytes_number(value: u64) -> JsonValue {
    number(value as f64)
}

fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

pub(crate) fn resolve_entry_kind(
    authority: &PlatformRootedDir,
    rel: &str,
    kind: EntryKind,
) -> Result<Option<EntryKind>, CheckpointError> {
    match kind {
        EntryKind::Unknown => Ok(authority.metadata(rel)?.map(|meta| meta.kind)),
        other => Ok(Some(other)),
    }
}

fn bad_inventory(path: &str, found: &str) -> CheckpointError {
    refusal(
        "gc/cannot-assess",
        format!("refusing to collect an unrecognized store entry at {path:?}"),
        JsonObject::from([
            ("reason", JsonValue::from("candidate-inventory-malformed")),
            ("detail", JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(path)),
                ("found", JsonValue::from(found)),
            ]))),
            (
                "recover",
                JsonValue::from("inspect the unexpected store entry; GC never guesses that hostile bytes are garbage"),
            ),
        ]),
    )
}

fn inventory_kind(
    authority: &PlatformRootedDir,
    root: &Path,
    dir: &str,
    kind: ObjectKind,
) -> Result<Vec<Candidate>, CheckpointError> {
    let mut found = Vec::new();
    let Some(mut shards) = authority.read_dir_bounded(dir, ByteBudget::DIR_ENTRIES)? else {
        return Ok(found);
    };
    shards.sort_by(|a, b| a.name.cmp(&b.name));
    for shard_entry in shards {
        let shard = shard_entry
            .name
            .to_str()
            .ok_or_else(|| bad_inventory(dir, "non-UTF-8 shard"))?;
        let shard_rel = format!("{dir}/{shard}");
        let shard_kind = resolve_entry_kind(authority, &shard_rel, shard_entry.kind)?
            .ok_or_else(|| bad_inventory(&shard_rel, "vanished shard"))?;
        // Packs are inventoried by `inventory_packs`, not as a shard.
        if dir == "objects" && shard == "pack" && shard_kind == EntryKind::Dir {
            continue;
        }
        if shard.len() != 2
            || !shard
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || shard_kind != EntryKind::Dir
        {
            return Err(bad_inventory(&shard_rel, shard_kind.describe()));
        }
        let Some(mut entries) = authority.read_dir_bounded(&shard_rel, ByteBudget::DIR_ENTRIES)?
        else {
            return Err(bad_inventory(&shard_rel, "vanished shard"));
        };
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        for entry in entries {
            let name = entry
                .name
                .to_str()
                .ok_or_else(|| bad_inventory(&shard_rel, "non-UTF-8 name"))?;
            let rel = format!("{shard_rel}/{name}");
            let entry_kind = resolve_entry_kind(authority, &rel, entry.kind)?
                .ok_or_else(|| bad_inventory(&rel, "vanished candidate"))?;
            if entry_kind != EntryKind::File {
                return Err(bad_inventory(&rel, entry_kind.describe()));
            }
            let id = match kind {
                ObjectKind::Record => {
                    let Some(id) = name.strip_suffix(".json") else {
                        return Err(bad_inventory(
                            &format!("{shard_rel}/{name}"),
                            "bad record suffix",
                        ));
                    };
                    RecordId::new(id)
                        .map_err(|_| {
                            bad_inventory(&format!("{shard_rel}/{name}"), "bad record id")
                        })?
                        .into_string()
                }
                ObjectKind::Blob => ContentHash::new(name)
                    .map_err(|_| bad_inventory(&format!("{shard_rel}/{name}"), "bad blob id"))?
                    .into_string(),
            };
            if &id[..2] != shard {
                return Err(bad_inventory(&rel, "wrong shard"));
            }
            // Opened and closed again right here: an inventory of N loose
            // files must not hold N descriptors.
            let Some(witness) = authority.witness_regular_file(&rel)? else {
                return Err(bad_inventory(&rel, "vanished candidate"));
            };
            let modified_ms = witness.modified_ms();
            if !modified_ms.is_finite() {
                return Err(bad_inventory(&rel, "non-finite modification time"));
            }
            let file = root.join(&rel).to_string_lossy().into_owned();
            found.push(Candidate {
                kind,
                id,
                rel,
                file,
                bytes: witness.len(),
                age_ms: 0.0,
                modified_ms,
                observed: Some(witness.observation()),
                packed: Vec::new(),
            });
        }
    }
    Ok(found)
}

/// Inventory `objects/pack/`: every entry must be a `<64 hex>.pack` regular
/// file whose index loads strictly. Anything else, or an unreadable pack
/// (whose objects would be invisible to the plan), refuses the whole
/// assessment: GC never guesses that what it cannot read is garbage.
fn inventory_packs(authority: &PlatformRootedDir) -> Result<Vec<PlannedPack>, CheckpointError> {
    let dir = checkpoint_cas::pack::PACK_DIR;
    let Some(mut entries) = authority.read_dir_bounded(dir, ByteBudget::DIR_ENTRIES)? else {
        return Ok(Vec::new());
    };
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let mut packs = Vec::new();
    for entry in entries {
        let name = entry
            .name
            .to_str()
            .ok_or_else(|| bad_inventory(dir, "non-UTF-8 pack name"))?;
        let rel = format!("{dir}/{name}");
        let Some(stem) = pack_stem(name).map(str::to_string) else {
            return Err(bad_inventory(&rel, "not a pack file name"));
        };
        let entry_kind = resolve_entry_kind(authority, &rel, entry.kind)?
            .ok_or_else(|| bad_inventory(&rel, "vanished pack"))?;
        if entry_kind != EntryKind::File {
            return Err(bad_inventory(&rel, entry_kind.describe()));
        }
        let Some(witness) = authority.witness_regular_file(&rel)? else {
            return Err(bad_inventory(&rel, "vanished pack"));
        };
        let file = PackFile::open(stem.clone(), witness.reader()?)
            .map_err(|error| bad_inventory(&rel, &format!("unreadable pack: {error}")))?;
        packs.push(PlannedPack {
            name: stem,
            rel,
            witness,
            file,
        });
    }
    Ok(packs)
}

pub(crate) fn build(
    authority: &PlatformRootedDir,
    root: &Path,
    marked: &ReachableSet,
    journal: JsonObject,
    now: f64,
) -> Result<CollectionPlan, CheckpointError> {
    authority.revalidate_binding()?;
    let mut present = inventory_kind(authority, root, "records", ObjectKind::Record)?;
    let blobs = inventory_kind(authority, root, "objects", ObjectKind::Blob)?;
    present.extend(blobs);
    // Packed objects join the loose ones by hash: one candidate per object,
    // carrying every copy (loose and each pack).
    let packs = inventory_packs(authority)?;
    let mut blob_index: HashMap<String, usize> = present
        .iter()
        .enumerate()
        .filter(|(_, row)| row.kind == ObjectKind::Blob)
        .map(|(i, row)| (row.id.clone(), i))
        .collect();
    for (pack_index, pack) in packs.iter().enumerate() {
        for entry in &pack.file.index.entries {
            let id = hex_from_raw(&entry.hash);
            let written = entry.written_at_ms as f64;
            if let Some(&i) = blob_index.get(&id) {
                let row = &mut present[i];
                row.packed.push(pack_index);
                row.modified_ms = row.modified_ms.max(written);
                continue;
            }
            blob_index.insert(id.clone(), present.len());
            present.push(Candidate {
                kind: ObjectKind::Blob,
                file: root.join(&pack.rel).to_string_lossy().into_owned(),
                rel: pack.rel.clone(),
                id,
                bytes: entry.len,
                age_ms: 0.0,
                observed: None,
                modified_ms: written,
                packed: vec![pack_index],
            });
        }
    }
    let marked_keys: Vec<String> = marked
        .objects
        .iter()
        .map(|row| format!("{}:{}", row.kind.as_str(), row.id))
        .collect();
    let marked_set: HashSet<&str> = marked_keys.iter().map(String::as_str).collect();
    let cutoff = now - DEFAULT_GRACE_MS;
    let mut collectable = Vec::new();
    let mut withheld = Vec::new();
    let mut kept_bytes = 0.0_f64;
    let present_keys: HashSet<String> = present
        .iter()
        .map(|row| format!("{}:{}", row.kind.as_str(), row.id))
        .collect();
    for mut row in present {
        let key = format!("{}:{}", row.kind.as_str(), row.id);
        if marked_set.contains(key.as_str()) {
            kept_bytes += row.bytes as f64;
            continue;
        }
        row.age_ms = age_ms(now, row.modified_ms)
            .ok_or_else(|| bad_inventory(&row.rel, "non-finite age"))?;
        if row.modified_ms > cutoff {
            withheld.push(Withheld {
                kind: row.kind,
                id: row.id,
                bytes: row.bytes,
                age_ms: row.age_ms,
            });
        } else {
            collectable.push(row);
        }
    }
    collectable.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| utf16_cmp(&a.id, &b.id)));
    let collectable_bytes = collectable.iter().map(|row| row.bytes as f64).sum();
    let withheld_bytes = withheld.iter().map(|row| row.bytes as f64).sum();
    let missing = marked_keys
        .iter()
        .filter(|key| !present_keys.contains(*key))
        .cloned()
        .collect();
    Ok(CollectionPlan {
        collectable,
        collectable_bytes,
        withheld,
        withheld_bytes,
        kept_bytes,
        kept_objects: marked.objects.len(),
        missing,
        roots: marked.roots.clone(),
        records_walked: marked.records,
        grace_ms: DEFAULT_GRACE_MS,
        journal,
        swept: false,
        packs,
    })
}

impl CollectionPlan {
    pub(crate) fn payload(&self) -> JsonObject {
        JsonObject::from([
            ("complete", JsonValue::Bool(true)),
            ("swept", JsonValue::Bool(self.swept)),
            (
                "collectable",
                JsonValue::Array(
                    self.collectable
                        .iter()
                        .map(|row| {
                            JsonValue::Object(JsonObject::from([
                                ("kind", JsonValue::from(row.kind.as_str())),
                                ("id", JsonValue::from(row.id.as_str())),
                                ("bytes", bytes_number(row.bytes)),
                                ("file", JsonValue::from(row.file.as_str())),
                                ("age_ms", number(row.age_ms)),
                            ]))
                        })
                        .collect(),
                ),
            ),
            ("collectable_bytes", number(self.collectable_bytes)),
            (
                "withheld_young",
                JsonValue::Array(
                    self.withheld
                        .iter()
                        .map(|row| {
                            JsonValue::Object(JsonObject::from([
                                ("kind", JsonValue::from(row.kind.as_str())),
                                ("id", JsonValue::from(row.id.as_str())),
                                ("bytes", bytes_number(row.bytes)),
                                ("age_ms", number(row.age_ms)),
                            ]))
                        })
                        .collect(),
                ),
            ),
            ("withheld_young_bytes", number(self.withheld_bytes)),
            ("kept_bytes", number(self.kept_bytes)),
            ("kept_objects", number(self.kept_objects as f64)),
            (
                "missing_but_reachable",
                JsonValue::Array(
                    self.missing
                        .iter()
                        .map(|key| JsonValue::from(key.as_str()))
                        .collect(),
                ),
            ),
            (
                "roots",
                JsonValue::Array(self.roots.iter().map(Root::to_json).collect()),
            ),
            ("records_walked", JsonValue::Int(self.records_walked)),
            ("grace_ms", number(self.grace_ms)),
            ("journal_horizon", JsonValue::Object(self.journal.clone())),
        ])
    }

    pub(crate) fn horizon_lines(&self) -> Vec<String> {
        render_journal_horizon(&self.journal)
    }
}

#[cfg(test)]
mod tests {
    use super::age_ms;

    #[test]
    fn age_is_whole_milliseconds_clamped_at_zero() {
        assert_eq!(age_ms(10_000.0, 4_000.0), Some(6_000.0));
        assert_eq!(age_ms(10_000.0, 4_000.4), Some(5_999.0));
        assert_eq!(age_ms(1_000.0, 5_000.0), Some(0.0));
        assert_eq!(age_ms(1_000.0, 1_000.3), Some(0.0));
    }

    #[test]
    fn age_rejects_non_finite_values_and_overflow() {
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(age_ms(invalid, 5_000.0), None);
            assert_eq!(age_ms(5_000.0, invalid), None);
        }
        assert_eq!(age_ms(f64::MAX, -f64::MAX), None);
    }
}

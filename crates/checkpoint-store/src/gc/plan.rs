use std::cmp::Ordering;
use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::{ApiNumber, CheckpointError, ContentHash, JsonObject, JsonValue, RecordId};
use checkpoint_fs::{ByteBudget, EntryKind, PlatformRootedDir, RemovalWitness};
use checkpoint_history::{render_journal_horizon, ObjectKind, ReachableSet, Root};

pub(crate) struct Candidate {
    pub kind: ObjectKind,
    pub id: String,
    pub rel: String,
    pub file: String,
    pub bytes: u64,
    pub age_ms: f64,
    pub witness: RemovalWitness,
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
}

fn number(value: f64) -> JsonValue {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if value.fract() == 0.0 && (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) {
        JsonValue::Int(value as i64)
    } else {
        JsonValue::ApiNumber(ApiNumber::finite(value).expect("finite GC number"))
    }
}

/// Age of a file in whole milliseconds, never negative. A raw
/// `now - mtime` is fractional on filesystems with sub-millisecond mtimes
/// and negative when the file is stamped in the future (clock skew, a
/// restored backup); neither is an age a receipt should carry. A NaN clock
/// clamps to 0 as well (`f64::max` ignores NaN).
pub(crate) fn age_ms(now: f64, modified_ms: f64) -> f64 {
    (now - modified_ms).floor().max(0.0)
}

fn bytes_number(value: u64) -> JsonValue {
    number(value as f64)
}

fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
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
        if shard.len() != 2
            || !shard
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || shard_entry.kind != EntryKind::Dir
        {
            return Err(bad_inventory(
                &format!("{dir}/{shard}"),
                shard_entry.kind.describe(),
            ));
        }
        let shard_rel = format!("{dir}/{shard}");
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
            if entry.kind != EntryKind::File {
                return Err(bad_inventory(
                    &format!("{shard_rel}/{name}"),
                    entry.kind.describe(),
                ));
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
                return Err(bad_inventory(&format!("{shard_rel}/{name}"), "wrong shard"));
            }
            let rel = format!("{shard_rel}/{name}");
            let Some(witness) = authority.witness_regular_file(&rel)? else {
                return Err(bad_inventory(&rel, "vanished candidate"));
            };
            let file = root.join(&rel).to_string_lossy().into_owned();
            found.push(Candidate {
                kind,
                id,
                rel,
                file,
                bytes: witness.len(),
                age_ms: 0.0,
                witness,
            });
        }
    }
    Ok(found)
}

pub(crate) fn build(
    authority: &PlatformRootedDir,
    root: &Path,
    marked: &ReachableSet,
    journal: JsonObject,
    now: fn() -> f64,
    grace_ms: f64,
) -> Result<CollectionPlan, CheckpointError> {
    authority.revalidate_binding()?;
    let mut present = inventory_kind(authority, root, "records", ObjectKind::Record)?;
    let blobs = inventory_kind(authority, root, "objects", ObjectKind::Blob)?;
    present.extend(blobs);
    let marked_keys: Vec<String> = marked
        .objects
        .iter()
        .map(|row| format!("{}:{}", row.kind.as_str(), row.id))
        .collect();
    let cutoff = now() - grace_ms;
    let mut collectable = Vec::new();
    let mut withheld = Vec::new();
    let mut kept_bytes = 0.0_f64;
    let present_keys: Vec<String> = present
        .iter()
        .map(|row| format!("{}:{}", row.kind.as_str(), row.id))
        .collect();
    for mut row in present {
        let key = format!("{}:{}", row.kind.as_str(), row.id);
        if marked_keys.contains(&key) {
            kept_bytes += row.bytes as f64;
        } else if row.witness.modified_ms() > cutoff {
            withheld.push(Withheld {
                kind: row.kind,
                id: row.id,
                bytes: row.bytes,
                age_ms: age_ms(now(), row.witness.modified_ms()),
            });
        } else {
            row.age_ms = age_ms(now(), row.witness.modified_ms());
            collectable.push(row);
        }
    }
    collectable.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| utf16_cmp(&a.id, &b.id)));
    let collectable_bytes = collectable.iter().map(|row| row.bytes as f64).sum();
    let withheld_bytes = withheld.iter().map(|row| row.bytes as f64).sum();
    let missing = marked_keys
        .iter()
        .filter(|key| !present_keys.contains(key))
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
        grace_ms,
        journal,
        swept: false,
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
        assert_eq!(age_ms(10_000.0, 4_000.0), 6_000.0);
        assert_eq!(age_ms(10_000.0, 4_000.4), 5_999.0, "fraction floors");
        assert_eq!(
            age_ms(1_000.0, 5_000.0),
            0.0,
            "future mtime is not negative"
        );
        assert_eq!(age_ms(1_000.0, 1_000.3), 0.0, "sub-millisecond future too");
        assert_eq!(
            age_ms(f64::NAN, 5_000.0),
            0.0,
            "an unreadable clock is 0, not NaN"
        );
    }
}

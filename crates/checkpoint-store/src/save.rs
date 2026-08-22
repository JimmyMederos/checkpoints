//! The save prefix — the Gate-2 slice of `CheckpointStore.checkpoint`
//! (`src/store.mjs:162-235`): lane manifests published → record written.
//! Head movement, rescue heads and the journal are Gate 3 and stay
//! UNREACHABLE here (GATE2-INTERFACES.md, "Save ordering law").
//!
//! Seams sit at the exact store.mjs analogs:
//! - `save:manifests-written-record-unwritten` after every manifest is in
//!   the CAS, before the record write (`store.mjs:186`);
//! - `save:record-written-head-unmoved` immediately after the record's
//!   durable write (`store.mjs:197`).
//!
//! Receipts are lightweight data (GATE2-INTERFACES.md §Plans and receipts
//! posture): the verified record plus the record-facing lane entries.

use checkpoint_format::records::CheckpointRecord;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::lanes::LaneRegistryReader;
use checkpoint_history::records::RecordStoreReader;

use crate::manifest::{write_manifest, LaneSpec};
use crate::publish::Publisher;
use crate::record::{flatten, MintArgs, RecordWriter};
use crate::seam::crash_point;

/// Everything `checkpoint({lanes, ts, parent})` carries in the Gate-2 prefix.
/// `parent` is an explicit id: head lookup is Gate-3 scope, so the caller
/// names the parent directly (None = root save).
pub struct SaveArgs<'a> {
    pub lanes: Vec<(String, JsonValue)>,
    pub producer_app: &'a str,
    pub producer_version: &'a str,
    pub ts: &'a str,
    pub parent: Option<&'a str>,
}

impl<'a> SaveArgs<'a> {
    /// A root save of `lanes` at `ts` by the default producer.
    pub fn new(lanes: Vec<(String, JsonValue)>, ts: &'a str) -> Self {
        SaveArgs {
            lanes,
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
        }
    }
}

/// The save-prefix receipt: `{record, entries}`.
#[derive(Debug, Clone)]
pub struct SaveReceipt {
    /// The minted record as stored (verified decode of the written bytes).
    pub record: CheckpointRecord,
    /// Whether THIS call wrote the record (`false` = identical content was
    /// already stored; the existing read came back).
    pub created: bool,
    /// Lane name → `{codec_version, manifest_hash}`, insertion order.
    pub entries: JsonObject,
}

/// Publish lane manifests then mint the record (`store.mjs:178-198`,
/// minus everything past the record write).
pub fn save_prefix(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    args: &SaveArgs<'_>,
) -> Result<SaveReceipt, CheckpointError> {
    // THE SAVE IS A WRITE: it holds the single-writer guard like init does.
    // In-process stand-in for the JS file lock — Gate-3 divergence, see
    // `crate::init`.
    let _guard = crate::init::writer_guard();

    let registry = LaneRegistryReader::engine_lanes();
    let reader = RecordStoreReader::new(&publisher.paths().records_dir);

    // The parent record is read BEFORE anything is published (store.mjs:177):
    // a bad parent refuses before the first manifest lands.
    let parent_record = match args.parent {
        Some(parent) => {
            let parent_id = RecordId::new(parent)?;
            Some(reader.read(&parent_id).map_err(flatten)?)
        }
        None => None,
    };

    let mut captured = JsonObject::new();
    for (name, payload) in &args.lanes {
        // writeManifest resolves the lane through the registry: an unknown
        // name refuses `lane/unknown`, and the codec version is the
        // REGISTERED one — callers never supply it (`lanes.mjs:99-108`).
        let lane = registry.get(name).map_err(flatten)?;
        let spec = LaneSpec {
            name: lane.name.to_string(),
            codec_version: lane.codec_version,
        };
        let publication = write_manifest(publisher, &spec, payload)?;
        captured.set(name, JsonValue::Object(publication.entry));
    }

    crash_point("save:manifests-written-record-unwritten");

    // carryLanesForward (lanes.mjs:187-194): unknown or newer-codec parent
    // lanes ride along verbatim; captured entries overlay them.
    let lanes = carry_lanes_forward(
        parent_record.as_ref().and_then(|record| record.lanes()),
        &captured,
        &registry,
    );

    let writer = RecordWriter::new(publisher);
    let minted = writer.mint(&MintArgs {
        project_id,
        root_id,
        producer_app: args.producer_app,
        producer_version: args.producer_version,
        ts: args.ts,
        parents: args.parent.iter().map(|p| p.to_string()).collect(),
        timeline_id: None,
        lanes,
    })?;

    crash_point("save:record-written-head-unmoved");

    Ok(SaveReceipt {
        record: minted.record,
        created: minted.created,
        entries: captured,
    })
}

/// `carryLanesForward` (`src/lanes.mjs:187-194`). A parent lane entry is
/// preserved iff this engine does not know the lane OR its codec_version is
/// newer than the registered one. Comparison is the Int-only fast path of
/// the JS `>` (entries written by engines always carry integer versions; a
/// non-integer version compares false in JS and is not preserved here).
fn carry_lanes_forward(
    parent_lanes: Option<&JsonObject>,
    captured: &JsonObject,
    registry: &LaneRegistryReader,
) -> JsonObject {
    let mut carried = JsonObject::new();
    if let Some(parent_lanes) = parent_lanes {
        for (name, entry) in parent_lanes.iter() {
            let speaks = registry.get(name).ok().map(|lane| lane.codec_version);
            let preserve = match speaks {
                None => true, // unknown lane: preserved untouched
                Some(speaks) => {
                    // entry.codec_version > registry.get(name).codec_version
                    matches!(
                        entry
                            .as_object()
                            .and_then(|entry| entry.get("codec_version"))
                            .and_then(JsonValue::as_int),
                        Some(wrote) if wrote > speaks
                    )
                }
            };
            if preserve {
                carried.set(name, entry.clone());
            }
        }
    }
    for (name, entry) in captured.iter() {
        carried.set(name, entry.clone());
    }
    carried
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::{init_store, InitializedStore};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-store-save-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            TempRoot(path)
        }

        fn path(&self) -> &PathBuf {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const FIXED_MS: u64 = 1_787_000_000_000;

    fn open(root: &Path) -> InitializedStore {
        init_store(root, "proj", "root", || FIXED_MS).unwrap().store
    }

    fn files_payload() -> JsonValue {
        JsonValue::Object(JsonObject::from([(
            "entries",
            JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from("a.txt")),
                ("digest", JsonValue::from("deadbeef")),
            ]))]),
        )]))
    }

    /// Full prefix on a fresh store: two manifests in the CAS, one record
    /// carrying their entries, receipt fields consistent with disk.
    #[test]
    fn save_prefix_publishes_manifests_then_the_record() {
        let root = TempRoot::new("happy");
        let store = open(root.path());
        let publisher = store.publisher();
        let receipt = save_prefix(
            publisher,
            "proj",
            "root",
            &SaveArgs::new(
                vec![
                    ("files".into(), files_payload()),
                    ("state".into(), JsonValue::Null),
                ],
                "2026-08-17T20:53:20.000Z",
            ),
        )
        .unwrap();

        assert!(receipt.created);
        // Entries face the record exactly as lanes.mjs pins them.
        assert_eq!(receipt.entries.len(), 2);
        for (name, entry) in receipt.entries.iter() {
            let entry = entry.as_object().unwrap();
            assert!(matches!(
                entry.get("codec_version"),
                Some(&JsonValue::Int(1))
            ));
            let hash = entry
                .get("manifest_hash")
                .and_then(JsonValue::as_str)
                .unwrap();
            // Each manifest blob really sits in the CAS at that address.
            let path = root.path().join(format!("objects/{}/{}", &hash[..2], hash));
            assert!(path.is_file(), "manifest for {name} missing from CAS");
        }
        // The record's lanes equal the captured entries.
        assert_eq!(receipt.record.lanes(), Some(&receipt.entries));

        // Parent chain: no parent, so parents is [].
        assert_eq!(receipt.record.parents(), Some(&[][..]));
        assert_eq!(receipt.record.project_id(), Some("proj"));
    }

    /// Second save with a DIFFERENT payload parents onto the first via the
    /// explicit parent argument, and the unknown-lane carry-forward rides
    /// verbatim through the child record.
    #[test]
    fn explicit_parent_and_lane_carry_forward() {
        let root = TempRoot::new("carry");
        let store = open(root.path());
        let publisher = store.publisher();
        let first = save_prefix(
            publisher,
            "proj",
            "root",
            &SaveArgs::new(vec![("files".into(), files_payload())], "t1"),
        )
        .unwrap();

        // Forge a parent-side future-lane entry by hand-editing nothing:
        // instead simulate the carry logic directly — a parent whose lanes
        // contain an engine-known lane plus an unknown one. We build the
        // second save against the REAL first record (known lanes only), and
        // unit-check the carry predicate below with synthetic values.
        let second = save_prefix(
            publisher,
            "proj",
            "root",
            &SaveArgs {
                lanes: vec![("state".into(), JsonValue::Int(7))],
                producer_app: "checkpoint",
                producer_version: "0.0.0",
                ts: "t2",
                parent: Some(first.record.id().as_str()),
            },
        )
        .unwrap();

        let lanes = second.record.lanes().unwrap();
        // state captured now…
        assert!(lanes.contains_key("state"));
        // …and files is GONE: carryLanesForward preserves only unknown or
        // newer-codec parent lanes; a known same-version lane that this save
        // did not recapture is dropped, exactly like `{...carried,
        // ...capturedLanes}` with carried lacking it (lanes.mjs:187-194).
        assert!(!lanes.contains_key("files"));
        assert_eq!(
            second.record.parents(),
            Some(&[JsonValue::from(first.record.id().as_str())][..])
        );

        // Carry predicate matrix, driven directly (lanes.mjs:189-193):
        // unknown lanes preserved; newer codec preserved; stale codec
        // superseded by the capture.
        let registry = LaneRegistryReader::engine_lanes();
        let mut parent_lanes = JsonObject::new();
        parent_lanes.set(
            "future",
            JsonValue::Object(JsonObject::from([
                ("codec_version", JsonValue::Int(9)),
                ("manifest_hash", JsonValue::from("f".repeat(64))),
            ])),
        );
        parent_lanes.set(
            "files",
            JsonValue::Object(JsonObject::from([
                ("codec_version", JsonValue::Int(5)), // newer than registered 1
                ("manifest_hash", JsonValue::from("a".repeat(64))),
            ])),
        );
        parent_lanes.set(
            "state",
            JsonValue::Object(JsonObject::from([
                ("codec_version", JsonValue::Int(1)), // stale vs capture
                ("manifest_hash", JsonValue::from("b".repeat(64))),
            ])),
        );
        let mut captured = JsonObject::new();
        captured.set(
            "state",
            JsonValue::Object(JsonObject::from([
                ("codec_version", JsonValue::Int(1)),
                ("manifest_hash", JsonValue::from("c".repeat(64))),
            ])),
        );
        let carried = carry_lanes_forward(Some(&parent_lanes), &captured, &registry);
        assert_eq!(
            carried.get("future"),
            parent_lanes.get("future"),
            "unknown lane rides verbatim"
        );
        assert_eq!(
            carried.get("files"),
            parent_lanes.get("files"),
            "newer-codec known lane rides verbatim"
        );
        assert_eq!(
            carried.get("state"),
            captured.get("state"),
            "stale known lane is superseded by the capture"
        );
        // An empty capture keeps only the carried entries.
        let carried_empty = carry_lanes_forward(Some(&parent_lanes), &JsonObject::new(), &registry);
        assert!(carried_empty.contains_key("future"));
        assert!(carried_empty.contains_key("files"));
        assert!(!carried_empty.contains_key("state"));
    }

    /// Unknown lane refusal from the registry gate. With the unknown lane
    /// FIRST nothing lands; JS parity also means a refusal MID-LOOP leaves
    /// earlier manifests already published (unreferenced CAS blobs) — both
    /// facts pinned here, never papered over.
    #[test]
    fn unknown_lane_refusal_and_mid_loop_partial_publication() {
        let root = TempRoot::new("unknown-lane-first");
        let store = open(root.path());
        let err = save_prefix(
            store.publisher(),
            "proj",
            "root",
            &SaveArgs::new(
                vec![
                    ("mystery".into(), JsonValue::Null),
                    ("files".into(), files_payload()),
                ],
                "t",
            ),
        )
        .unwrap_err();
        assert_eq!(err.code, "lane/unknown");
        assert_eq!(err.message, "this engine does not know the mystery lane");
        // Nothing was published: no objects, no records.
        let objects_empty = std::fs::read_dir(root.path().join("objects"))
            .unwrap()
            .next()
            .is_none();
        assert!(objects_empty);

        // Mid-loop: files first, then the refusal — files' manifest stays
        // published exactly as the JS loop leaves it (store.mjs:178-185).
        let root = TempRoot::new("unknown-lane-mid");
        let store = open(root.path());
        let err = save_prefix(
            store.publisher(),
            "proj",
            "root",
            &SaveArgs::new(
                vec![
                    ("files".into(), files_payload()),
                    ("mystery".into(), JsonValue::Null),
                ],
                "t",
            ),
        )
        .unwrap_err();
        assert_eq!(err.code, "lane/unknown");
        let published = std::fs::read_dir(root.path().join("objects"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .flat_map(|entry| std::fs::read_dir(entry.path()))
            .count();
        assert_eq!(published, 1, "the first manifest remains in the CAS");
    }

    /// A bad parent refuses BEFORE any manifest is published (store.mjs:177
    /// ordering: parentRecord read precedes the manifest loop).
    #[test]
    fn missing_parent_refuses_before_manifests() {
        let root = TempRoot::new("bad-parent");
        let store = open(root.path());
        let err = save_prefix(
            store.publisher(),
            "proj",
            "root",
            &SaveArgs {
                lanes: vec![("files".into(), files_payload())],
                producer_app: "checkpoint",
                producer_version: "0.0.0",
                ts: "t",
                parent: Some(&"a".repeat(64)),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "record/missing");
        let objects_empty = std::fs::read_dir(root.path().join("objects"))
            .unwrap()
            .next()
            .is_none();
        assert!(objects_empty);
    }
}

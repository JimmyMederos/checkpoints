#![cfg(test)]

use super::*;
use crate::init::{init_store, InitializedStore};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::lanes::LaneRegistryReader;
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
            source_tree: None,
            message: None,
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
    assert_eq!(
        err.message,
        "this version of ckpt does not know the mystery lane"
    );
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
            source_tree: None,
            message: None,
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

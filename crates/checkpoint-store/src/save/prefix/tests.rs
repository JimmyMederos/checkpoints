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
        let _ = checkpoint_testdir::remove_tree(&self.0);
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
            ("kind", JsonValue::from("link")),
            ("target", JsonValue::from("to")),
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
    // Entries face the record exactly as pinned.
    assert_eq!(receipt.entries.len(), 2);
    for (name, entry) in receipt.entries.iter() {
        let entry = entry.as_object().unwrap();
        let codec = if name == "files" { 2 } else { 1 };
        assert_eq!(entry.get("codec_version"), Some(&JsonValue::Int(codec)));
        let hash = entry
            .get("manifest_hash")
            .and_then(JsonValue::as_str)
            .unwrap();
        // Each manifest blob really is in the store.
        let hash = checkpoint_format::ContentHash::new(hash).unwrap();
        let blobs = publisher.blob_reader().unwrap();
        blobs
            .read_bytes(&hash)
            .unwrap_or_else(|err| panic!("manifest for {name}: {err}"));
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
    // capturedLanes}` with carried lacking it.
    assert!(!lanes.contains_key("files"));
    assert_eq!(
        second.record.parents(),
        Some(&[JsonValue::from(first.record.id().as_str())][..])
    );

    // Carry predicate matrix, driven directly:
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

/// Unknown lane refusal from the registry gate: nothing lands, wherever in
/// the list of lanes it is.
#[test]
fn an_unknown_lane_refuses_and_publishes_nothing() {
    for (tag, unknown_first) in [("first", true), ("last", false)] {
        let root = TempRoot::new(&format!("unknown-lane-{tag}"));
        let store = open(root.path());
        let mut lanes = vec![
            ("files".into(), files_payload()),
            ("mystery".into(), JsonValue::Null),
        ];
        if unknown_first {
            lanes.reverse();
        }
        let args = SaveArgs::new(lanes, "t");
        let err = save_prefix(store.publisher(), "proj", "root", &args).unwrap_err();
        assert_eq!(err.code, "lane/unknown");
        assert_eq!(
            err.message,
            "this version of ckpt does not know the mystery lane"
        );
        for dir in ["objects", "records", "tmp"] {
            let mut left = std::fs::read_dir(root.path().join(dir)).unwrap();
            assert!(left.next().is_none(), "{tag}: {dir}");
        }
    }
}

/// A bad parent refuses BEFORE any manifest is published (the parent
/// record read precedes the manifest loop).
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

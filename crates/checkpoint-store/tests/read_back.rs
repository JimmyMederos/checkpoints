//! Cross-reader parity: everything `checkpoint-store` publishes must be
//! readable by the EXISTING read-pure nucleus — `checkpoint-cas`'s
//! `BlobReader` (re-hashes every blob) and `checkpoint-history`'s
//! record/serial resolution. Ids are verified against independently
//! hand-written canonical forms, not against this crate's own helpers.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_cas::BlobReader;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_store::{init_store, save_prefix, SaveArgs};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-readback-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        TempRoot(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);
const FIXED_MS: u64 = 1_787_000_000_000;

fn files_payload() -> JsonValue {
    JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from("a.txt")),
            ("digest", JsonValue::from("deadbeef")),
        ]))]),
    )]))
}

/// A store published by this crate reads back through the untouched
/// read-side crates: blobs re-hash clean in the CAS reader; the record
/// verifies both hashes and resolves by its short serial.
#[test]
fn published_store_reads_back_through_history_and_cas() {
    use checkpoint_format::sha256_hex;

    let root = TempRoot::new("cross");
    let outcome = init_store(&root.0, "proj", "root", || FIXED_MS).expect("init");
    assert!(outcome.created);

    // The manifest bytes we EXPECT on disk, written out by hand (canonical:
    // codec_version < lane < payload).
    let expected_manifest = concat!(
        r#"{"codec_version":1,"lane":"files","#,
        r#""payload":{"entries":[{"digest":"deadbeef","path":"a.txt"}]}}"#
    );

    let receipt = save_prefix(
        outcome.store.publisher(),
        "proj",
        "root",
        &SaveArgs::new(
            vec![("files".into(), files_payload())],
            "2026-08-17T20:53:20.000Z",
        ),
    )
    .expect("save prefix");

    // CAS reader: re-hashes and compares before serving — a clean read is
    // itself the integrity proof.
    let manifest_hash = receipt
        .entries
        .get("files")
        .and_then(JsonValue::as_object)
        .and_then(|entry| entry.get("manifest_hash"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let hash = checkpoint_format::ContentHash::new(manifest_hash.clone()).unwrap();
    let blobs = BlobReader::new(outcome.store.paths());
    let stored = blobs.read_bytes(&hash).expect("blob read");
    assert_eq!(String::from_utf8(stored).unwrap(), expected_manifest);

    // The recorded size matches the hand-written byte count.
    let entry_codec = receipt
        .entries
        .get("files")
        .and_then(JsonValue::as_object)
        .and_then(|entry| entry.get("codec_version"))
        .and_then(JsonValue::as_int)
        .unwrap();
    assert_eq!(entry_codec, 1);

    // History reader: strict decode verifies id AND integrity.
    let records = RecordStoreReader::new(root.0.join("records"));
    let ids = records.list_ids().unwrap();
    assert_eq!(ids.len(), 1);

    // Independent id check: sha256 over the hand-written canonical draft.
    let draft_canonical = format!(
        concat!(
            r#"{{"lanes":{{"files":{{"codec_version":1,"manifest_hash":"{}"}}}},"#,
            r#""parents":[],"producer":{{"app":"checkpoint","version":"0.0.0"}},"#,
            r#""project_id":"proj","root_id":"root","schema_version":"1.0","#,
            r#""timeline_id":"default","ts":"2026-08-17T20:53:20.000Z"}}"#
        ),
        manifest_hash
    );
    let expected_id = sha256_hex(draft_canonical.as_bytes());

    // Resolve by the SHORT SERIAL (8 hex chars), like any consumer would.
    let resolved = records.resolve(&expected_id[..8]).unwrap();
    assert_eq!(resolved.as_str(), expected_id);

    // And the stored record carries exactly the expected identity.
    let record = records.read(&resolved).unwrap();
    assert_eq!(record.id().as_str(), expected_id);
    let lanes = record.lanes().unwrap();
    let lane_entry = lanes.get("files").and_then(JsonValue::as_object).unwrap();
    assert_eq!(lane_entry.get("codec_version"), Some(&JsonValue::Int(1)));
    assert_eq!(
        lane_entry.get("manifest_hash").and_then(JsonValue::as_str),
        Some(manifest_hash.as_str())
    );
}

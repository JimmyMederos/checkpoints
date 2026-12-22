//! What a save does with the lanes of a record: the ones it is given, the ones
//! an older or newer ckpt wrote, and a parent that is not there.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{JsonObject, JsonValue, RecordId};
use checkpoint_history::lanes::read_manifest;
use checkpoint_history::store::StoreReader;
use checkpoint_store::{save_prefix, SaveArgs};
use checkpoint_testdir::TestDir;

const TS: &str = "2026-01-05T00:00:00.000Z";

/// A store at `<scratch>/store`; the scratch directory goes when this drops.
struct Store {
    root: PathBuf,
    _scratch: TestDir,
}

impl Store {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-lanes-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        let scratch = TestDir::adopt(path);
        let root = scratch.join("store");
        checkpoint_store::init_store(
            &root,
            "journey-project",
            "journey-root",
            || 1_767_225_600_000, // 2026-01-01T00:00:00Z
        )
        .unwrap();
        Store {
            root,
            _scratch: scratch,
        }
    }
    fn publisher(&self) -> checkpoint_store::Publisher {
        checkpoint_store::Publisher::open(&self.root).unwrap()
    }
}

/// The payload of an empty tree.
fn files_lane() -> Vec<(String, JsonValue)> {
    let payload = checkpoint_format::parse_json(r#"{"entries":[],"ignore":{"patterns":[]}}"#);
    vec![("files".to_string(), payload.unwrap())]
}

/// A store an older ckpt wrote, with one sealed environment value: the
/// checkpoint and its env manifest are still read, and `verify` says once that
/// it holds a value nothing is claimed about.
#[test]
fn an_old_store_with_sealed_values_still_reads() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/env-v1");
    let config = std::fs::read_to_string(root.join("store.json")).unwrap();
    checkpoint_format::config::decode_config(&config, "env-v1").unwrap();
    let store = StoreReader::new(root);
    let id = "ad2db1401c0923595a85f18b90c5fc4ba8df7de7de9c1e8f18cb0fa1fa31f353";
    let record = store.records.read(&RecordId::new(id).unwrap()).unwrap();
    let payload = read_manifest(&store.blobs, &store.registry, &record, "env").unwrap();
    assert!(payload.as_object().unwrap().contains_key("providers"));

    let verdict = checkpoint_integrity::verify_store(&store, true, || 0.0).unwrap();
    let verdict = verdict.as_object().unwrap();
    assert_eq!(verdict.get("state"), Some(&JsonValue::from("cannot-tell")));
    let findings = verdict.get("findings").unwrap().as_array().unwrap();
    assert_eq!(findings.len(), 1, "{findings:?}");
    let row = findings[0].as_object().unwrap();
    assert_eq!(row.get("id"), Some(&JsonValue::from(id)));
    assert_eq!(row.get("sealed"), Some(&JsonValue::Int(1)));
}

#[test]
fn unknown_parent_lane_is_carried_forward_verbatim() {
    use checkpoint_store::record::{MintArgs, RecordWriter};

    let store = Store::new("carry-forward");
    // Mint a parent record carrying an UNKNOWN lane whose manifest blob sits
    // in the CAS (carried VERBATIM by {codec_version,
    // manifest_hash} without parsing).
    let unknown_manifest = br#"{"codec_version":9,"future":"stuff"}"#;
    let pubr = store.publisher();
    let published = pubr
        .publish_bytes("unknown-lane", unknown_manifest)
        .unwrap();
    let parent = {
        let writer = RecordWriter::new(&pubr);
        writer
            .mint(&MintArgs {
                project_id: "journey-project",
                root_id: "journey-root",
                producer_app: "checkpoint",
                producer_version: "0.0.0",
                ts: TS,
                parents: vec![],
                timeline_id: None,
                message: None,
                lanes: JsonObject::from([(
                    "future-lane",
                    JsonValue::Object(JsonObject::from([
                        ("codec_version", JsonValue::Int(9)),
                        ("manifest_hash", JsonValue::from(published.hash.as_str())),
                    ])),
                )]),
            })
            .unwrap()
    };

    let parent_id = parent.record.id().as_str().to_string();
    let receipt = save_prefix(
        &pubr,
        "journey-project",
        "journey-root",
        &SaveArgs {
            parent: Some(&parent_id),
            ..SaveArgs::new(files_lane(), TS)
        },
    )
    .unwrap();
    let lanes_obj = receipt.record.lanes().expect("record carries lanes");
    assert!(lanes_obj.contains_key("files"));
    let carried = lanes_obj
        .get("future-lane")
        .expect("unknown lane carried verbatim")
        .as_object()
        .unwrap();
    assert_eq!(carried.get("codec_version"), Some(&JsonValue::Int(9)));
    assert_eq!(
        carried.get("manifest_hash").and_then(JsonValue::as_str),
        Some(published.hash.as_str())
    );
}

#[test]
fn unknown_explicit_parent_refuses_before_anything_publishes() {
    let store = Store::new("bad-parent");
    let missing = "a".repeat(64);
    let err = save_prefix(
        &store.publisher(),
        "journey-project",
        "journey-root",
        &SaveArgs {
            parent: Some(&missing),
            ..SaveArgs::new(files_lane(), TS)
        },
    )
    .expect_err("a parent that is not in the store refuses");
    assert_eq!(err.code, "record/missing");
    for dir in ["objects", "records"] {
        let published = walk(&store.root.join(dir));
        assert!(published.is_empty(), "{dir}: {published:?}");
    }
}

/// Every file below `dir`.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path);
        }
    }
    files
}

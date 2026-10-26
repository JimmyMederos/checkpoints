use super::*;
use crate::{garbage_collect, init_store, GcRequest, LaneSpec, MintArgs, RecordWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "linked/tests.rs"]
mod linked_protocol;

#[cfg(target_os = "linux")]
#[path = "retention_tests.rs"]
mod retention_cohort;

struct Fixture {
    base: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-broker-pins-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&base).unwrap();
        init_store(&base.join("store"), "project", "root", || 1_787_000_000_000).unwrap();
        Self { base }
    }
    fn root(&self) -> PathBuf {
        self.base.join("store")
    }
    fn publisher(&self) -> Publisher {
        Publisher::open(&self.root()).unwrap()
    }
    fn gc(&self, consented: bool) -> Result<crate::GcOutcome, CheckpointError> {
        garbage_collect(GcRequest {
            root: self.root(),
            consented,
            project_id: Some("project".to_string()),
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn record(publisher: &Publisher, content: &[u8]) -> (String, PathBuf) {
    let blob = publisher.publish_bytes("blob", content).unwrap();
    // A complete FILES payload, including its capture-time authority. A
    // missing ignore set is intentionally refused by the real lane decoder.
    let payload = JsonValue::Object(JsonObject::from([
        ("root_id", JsonValue::from("root")),
        ("captured_at", JsonValue::from("2026-01-01T00:00:00.000Z")),
        (
            "ignore",
            JsonValue::Object(JsonObject::from([
                ("source", JsonValue::Null),
                ("patterns", JsonValue::Array(Vec::new())),
            ])),
        ),
        (
            "entries",
            JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from("saved.txt")),
                ("kind", JsonValue::from("file")),
                ("hash", JsonValue::from(blob.hash.as_str())),
                ("size", JsonValue::Int(content.len() as i64)),
                ("mode", JsonValue::Int(0o640)),
            ]))]),
        ),
        ("skipped", JsonValue::Array(Vec::new())),
    ]));
    let manifest = crate::write_manifest(publisher, &LaneSpec::new("files", 1), &payload).unwrap();
    let mut args = MintArgs::new("project", "root", "2026-01-01T00:00:00.000Z");
    args.lanes.set("files", JsonValue::Object(manifest.entry));
    let record = RecordWriter::new(publisher).mint(&args).unwrap().record;
    let object = publisher
        .paths()
        .objects_dir
        .join(blob.hash.shard())
        .join(blob.hash.as_str());
    (record.id().as_str().to_string(), object)
}

fn record_path(root: &Path, id: &str) -> PathBuf {
    root.join("records")
        .join(&id[..2])
        .join(format!("{id}.json"))
}

fn age_objects(root: &Path) {
    for dir in ["records", "objects"] {
        for shard in std::fs::read_dir(root.join(dir)).unwrap() {
            let shard = shard.unwrap();
            if !shard.file_type().unwrap().is_dir() {
                continue;
            }
            for file in std::fs::read_dir(shard.path()).unwrap() {
                let file = file.unwrap();
                if file.file_type().unwrap().is_file() {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(file.path())
                        .unwrap()
                        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000))
                        .unwrap();
                }
            }
        }
    }
}

fn terminal(publisher: &Publisher, receipt: &PinGeneration, disposition: &str) {
    publisher.rooted().ensure_dir_all("broker-ops").unwrap();
    let observed = |device: u64, inode: u64| {
        JsonValue::Object(JsonObject::from([
            ("device", JsonValue::from(device.to_string())),
            ("inode", JsonValue::from(inode.to_string())),
        ]))
    };
    let store = publisher.rooted().identity();
    let mut object = JsonObject::from([
        ("version", JsonValue::Int(1)),
        ("instance_id", JsonValue::from("instance")),
        ("project_id", JsonValue::from("project")),
        ("source_identity", observed(1, 2)),
        ("store_identity", observed(store.device, store.inode)),
        ("protected_identity", observed(1, 3)),
        ("project_uid", JsonValue::Int(1000)),
        ("mount_id", JsonValue::from("1")),
        (
            "operation_id",
            JsonValue::from(receipt.operation_id.as_str()),
        ),
        ("pin_generation", JsonValue::Int(receipt.generation as i64)),
        (
            "checkpoint_ids",
            JsonValue::Array(
                receipt
                    .checkpoint_ids
                    .iter()
                    .map(|id| JsonValue::from(id.as_str()))
                    .collect(),
            ),
        ),
        ("state", JsonValue::from("complete")),
        (
            "leaves",
            JsonValue::Array(vec![
                JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from("one.txt")),
                    ("slot_id", JsonValue::from("slot-one")),
                    ("identity", observed(1, 4)),
                    ("disposition", JsonValue::from(disposition)),
                ])),
                JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from("sub/two.txt")),
                    ("slot_id", JsonValue::from("slot-two")),
                    ("identity", observed(1, 5)),
                    ("disposition", JsonValue::from(disposition)),
                ])),
            ]),
        ),
    ]);
    object.set(
        "plan_digest",
        JsonValue::from(plan_digest(&object).unwrap()),
    );
    let plan_rel = format!("broker-ops/{}.plan.json", receipt.operation_id);
    if publisher.rooted().metadata(&plan_rel).unwrap().is_none() {
        let mut plan = object.clone();
        plan.set("state", JsonValue::from("active"));
        durable_write_via_tmp_verified(
            publisher,
            &plan_rel,
            &canonical_bytes(&JsonValue::Object(stamp_config(&plan).unwrap())).unwrap(),
            TERMINAL_BUDGET,
        )
        .unwrap();
    }
    let bytes = canonical_bytes(&JsonValue::Object(stamp_config(&object).unwrap())).unwrap();
    durable_write_via_tmp_verified(
        publisher,
        &format!("broker-ops/{}.json", receipt.operation_id),
        &bytes,
        TERMINAL_BUDGET,
    )
    .unwrap();
}

#[test]
fn ordinary_gc_uses_persisted_immutable_pin_union_across_restart_and_release() {
    let fixture = Fixture::new();
    let (a, b, blob_a, blob_b, second) = {
        let publisher = fixture.publisher();
        let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
        let (a, blob_a) = record(&publisher, b"first rescued bytes");
        let first = pins.begin("operation", std::slice::from_ref(&a)).unwrap();
        assert_eq!(first.generation, 1);
        let (b, blob_b) = record(&publisher, b"later rescued bytes");
        let second = pins
            .extend("operation", 1, std::slice::from_ref(&b))
            .unwrap();
        assert_eq!(second.generation, 2);
        assert_eq!(second.checkpoint_ids.len(), 2);
        assert_eq!(
            pins.extend("operation", 1, std::slice::from_ref(&b))
                .unwrap(),
            second
        );
        age_objects(&fixture.root());
        (a, b, blob_a, blob_b, second)
    };

    // Reopen with no head and no in-memory pin object: both public GC routes
    // must discover the real registry. These records have no parent relation.
    let reopened = fixture.publisher();
    let pins = BrokerPins::open(&reopened, "instance").unwrap();
    assert_eq!(pins.snapshot("operation").unwrap(), second);
    for consented in [false, true] {
        let outcome = fixture.gc(consented).unwrap();
        let roots = outcome
            .payload
            .get("roots")
            .and_then(JsonValue::as_array)
            .unwrap();
        for id in [&a, &b] {
            assert!(roots
                .iter()
                .any(|root| root.as_object().is_some_and(|root| {
                    root.get("kind") == Some(&JsonValue::from("broker-pin"))
                        && root.get("checkpoint_id") == Some(&JsonValue::from(id.as_str()))
                })));
            assert!(record_path(&fixture.root(), id).is_file());
        }
        assert_eq!(std::fs::read(&blob_a).unwrap(), b"first rescued bytes");
        assert_eq!(std::fs::read(&blob_b).unwrap(), b"later rescued bytes");
    }
    terminal(&reopened, &second, "removed");
    assert_eq!(pins.finish("operation").unwrap(), second);
    assert_eq!(pins.finish("operation").unwrap(), second);
    assert!(pins.begin("operation", std::slice::from_ref(&a)).is_err());
    assert!(pins.snapshot("operation").is_err());
    fixture.gc(true).unwrap();
    assert!(!record_path(&fixture.root(), &a).exists());
    assert!(!record_path(&fixture.root(), &b).exists());
    assert!(!blob_a.exists());
    assert!(!blob_b.exists());
}

#[test]
fn missing_or_corrupt_closure_never_registers_an_actionable_generation() {
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
    let (a, object) = record(&publisher, b"rescue");
    let registry = std::fs::read(fixture.root().join(REGISTRY_FILE)).unwrap();
    std::fs::write(&object, b"wrong!").unwrap();
    assert!(pins.begin("bad", std::slice::from_ref(&a)).is_err());
    assert_eq!(
        std::fs::read(fixture.root().join(REGISTRY_FILE)).unwrap(),
        registry
    );
    std::fs::write(&object, b"rescue").unwrap();
    pins.begin("good", std::slice::from_ref(&a)).unwrap();
    let (b, object_b) = record(&publisher, b"later");
    let active = std::fs::read(fixture.root().join(REGISTRY_FILE)).unwrap();
    std::fs::remove_file(object_b).unwrap();
    assert!(pins.extend("good", 1, &[b]).is_err());
    assert_eq!(
        std::fs::read(fixture.root().join(REGISTRY_FILE)).unwrap(),
        active
    );
    assert_eq!(pins.snapshot("good").unwrap().checkpoint_ids, vec![a]);
}

#[test]
fn release_requires_exact_current_terminal_receipt_and_all_terminal_leaves() {
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
    let (a, _) = record(&publisher, b"old rescue");
    let first = pins.begin("operation", &[a]).unwrap();
    assert!(pins.finish("operation").is_err());
    for disposition in ["retained", "unknown", "prepared"] {
        terminal(&publisher, &first, disposition);
        assert!(pins.finish("operation").is_err());
        assert_eq!(pins.snapshot("operation").unwrap(), first);
    }
    let (b, _) = record(&publisher, b"new rescue");
    let second = pins.extend("operation", 1, &[b]).unwrap();
    terminal(&publisher, &first, "removed");
    assert!(
        pins.finish("operation").is_err(),
        "old terminal generation cannot release new pins"
    );
    let mut wrong = second.clone();
    wrong.checkpoint_ids.pop();
    terminal(&publisher, &wrong, "removed");
    assert!(
        pins.finish("operation").is_err(),
        "terminal receipt must bind the complete union"
    );
    terminal(&publisher, &second, "removed");
    let terminal_rel = "broker-ops/operation.json";
    let mut omitted = read_stamped(publisher.rooted(), terminal_rel, TERMINAL_BUDGET).unwrap();
    let mut leaves = omitted
        .get("leaves")
        .and_then(JsonValue::as_array)
        .unwrap()
        .to_vec();
    leaves.pop();
    omitted.set("leaves", JsonValue::Array(leaves));
    durable_write_via_tmp_verified(
        &publisher,
        terminal_rel,
        &canonical_bytes(&JsonValue::Object(stamp_config(&omitted).unwrap())).unwrap(),
        TERMINAL_BUDGET,
    )
    .unwrap();
    assert!(
        pins.finish("operation").is_err(),
        "omitted planned leaf cannot release pins"
    );
    let plan_path = fixture.root().join("broker-ops/operation.plan.json");
    let plan = std::fs::read(&plan_path).unwrap();
    std::fs::remove_file(&plan_path).unwrap();
    terminal(&publisher, &second, "returned");
    // The test helper recreates a plan only while absent; remove it again to
    // exercise the missing immutable authority, then restore the original.
    std::fs::remove_file(&plan_path).unwrap();
    assert!(
        pins.finish("operation").is_err(),
        "missing immutable plan cannot release pins"
    );
    std::fs::write(plan_path, plan).unwrap();
    pins.finish("operation").unwrap();
}

#[test]
fn damaged_or_missing_required_registry_and_stripped_marker_refuse_collection() {
    for mode in ["missing", "corrupt", "version", "stripped"] {
        let fixture = Fixture::new();
        let publisher = fixture.publisher();
        let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
        let (id, object) = record(&publisher, b"pinned");
        pins.begin("operation", &[id]).unwrap();
        let registry = fixture.root().join(REGISTRY_FILE);
        match mode {
            "missing" => std::fs::remove_file(registry).unwrap(),
            "corrupt" => std::fs::write(registry, b"{torn").unwrap(),
            "version" => {
                let mut object =
                    read_stamped(publisher.rooted(), REGISTRY_FILE, REGISTRY_BUDGET).unwrap();
                object.set("version", JsonValue::Int(2));
                std::fs::write(
                    registry,
                    canonical_bytes(&JsonValue::Object(stamp_config(&object).unwrap())).unwrap(),
                )
                .unwrap();
            }
            "stripped" => {
                let config = read_config(&fixture.root(), publisher.rooted()).unwrap();
                let object = checkpoint_format::omit(config.value(), &[CONFIG_KEY]);
                std::fs::write(
                    fixture.root().join(STORE_FILE),
                    canonical_bytes(&JsonValue::Object(stamp_config(&object).unwrap())).unwrap(),
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        let before = std::fs::read(&object).unwrap();
        for consented in [false, true] {
            assert!(
                fixture.gc(consented).is_err(),
                "{mode}, consented={consented}"
            );
            assert_eq!(std::fs::read(&object).unwrap(), before);
            assert!(!fixture.root().join("gc").exists());
        }
        assert!(BrokerPins::open(&publisher, "instance").is_err());
    }
}

#[test]
fn enrollment_cannot_reset_content_or_bypass_expected_instance() {
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
    assert!(BrokerPins::open(&publisher, "different").is_err());
    assert!(BrokerPins::enable_fresh(&publisher, "instance").is_err());
    let (a, _) = record(&publisher, b"one");
    pins.begin("operation", std::slice::from_ref(&a)).unwrap();
    assert!(pins.begin("../outside", &[a]).is_err());
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    record(&publisher, b"already published");
    assert!(BrokerPins::enable_fresh(&publisher, "instance").is_err());
    assert!(!fixture.root().join(REGISTRY_FILE).exists());
}

#[test]
fn pinned_rescue_heads_are_exempt_from_the_actual_retention_limit() {
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
    let (a, _) = record(&publisher, b"pinned rescue");
    let (b, _) = record(&publisher, b"old unpinned rescue");
    let (c, _) = record(&publisher, b"new unpinned rescue");
    pins.begin("operation", std::slice::from_ref(&a)).unwrap();
    let mut config = read_config(&fixture.root(), publisher.rooted())
        .unwrap()
        .value()
        .clone();
    config.set(
        "retention",
        JsonValue::Object(JsonObject::from([("max_rescue_heads", JsonValue::Int(1))])),
    );
    durable_write_via_tmp_verified(
        &publisher,
        STORE_FILE,
        &canonical_bytes(&JsonValue::Object(stamp_config(&config).unwrap())).unwrap(),
        ByteBudget::STORE_CONFIG,
    )
    .unwrap();
    crate::lock::with_lock(&fixture.root(), "test-heads", |_| {
        for (name, id, now) in [
            ("pinned", &a, 1_000),
            ("old", &b, 2_000),
            ("new", &c, 3_000),
        ] {
            crate::HeadStore::new(&publisher)
                .with_now_epoch_ms(move || now)
                .create(
                    name,
                    id,
                    &crate::CreateOptions {
                        rescue: true,
                        ..Default::default()
                    },
                )?;
        }
        Ok(())
    })
    .unwrap();
    for consented in [false, true] {
        let result = fixture.gc(consented).unwrap();
        let rescue = result
            .payload
            .get("rescue_heads")
            .and_then(JsonValue::as_object)
            .unwrap();
        assert_eq!(rescue.get("counted"), Some(&JsonValue::Int(2)));
    }
    let heads = checkpoint_history::HeadStoreReader::new(
        &publisher.paths().heads_dir,
        &publisher.paths().current_file,
    );
    assert!(heads.exists("pinned").unwrap());
    assert!(!heads.exists("old").unwrap());
    assert!(heads.exists("new").unwrap());
}

#[test]
fn retained_membership_checks_generation_and_release_without_claiming_blob_integrity() {
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
    let (a, blob) = record(&publisher, b"rescue");
    let first = pins.begin("operation", std::slice::from_ref(&a)).unwrap();
    let verified = pins.snapshot("operation").unwrap();
    pins.retained_membership(&verified).unwrap();
    // Membership is deliberately NOT a substitute for initial closure or
    // affected-leaf verification: corruption must still fail those reads.
    std::fs::write(&blob, b"corrupt").unwrap();
    pins.retained_membership(&verified).unwrap();
    assert!(pins.snapshot("operation").is_err());
    std::fs::write(&blob, b"rescue").unwrap();
    let (b, _) = record(&publisher, b"more rescue");
    let second = pins.extend("operation", 1, &[b]).unwrap();
    assert!(pins.retained_membership(&first).is_err());
    pins.retained_membership(&second).unwrap();
    terminal(&publisher, &second, "removed");
    pins.finish("operation").unwrap();
    assert!(pins.retained_membership(&second).is_err());
    let mut forged = second;
    forged.operation_id = "absent".into();
    assert!(pins.retained_membership(&forged).is_err());
}

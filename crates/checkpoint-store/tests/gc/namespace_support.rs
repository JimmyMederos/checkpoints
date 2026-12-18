//! Standalone test fixture shared with the compiled CLI namespace witnesses.
//! No compatibility-helper dependency: these files also overlay pre-fix GC.

use checkpoint_format::{canonicalize, parse_json, stamp_config, JsonObject, JsonValue};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const PROJECT: &str = "conformance/project";
// All restored loose files have current mtimes, newer than this fixed clock.
// Pack entries use this same clock, so neither form is swept after recovery.
pub const NOW: &str = "1577836800000";
const PACK_TIME: u64 = 1_577_836_800_000;

#[derive(Clone, Copy, Debug)]
pub enum Case {
    Sibling,
    InsideGc,
    VersionedRun,
    VersionedRows,
    ReadableDone,
}

type Inventory = BTreeMap<PathBuf, Option<Vec<u8>>>;

fn inventory(root: &Path) -> Inventory {
    assert!(
        std::fs::symlink_metadata(root).unwrap().is_dir(),
        "inventory root must be a real directory"
    );
    fn visit(root: &Path, at: &Path, rows: &mut Inventory) {
        for entry in std::fs::read_dir(at).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if entry.file_type().unwrap().is_dir() {
                rows.insert(relative, None);
                visit(root, &path, rows);
            } else {
                assert!(
                    entry.file_type().unwrap().is_file(),
                    "unexpected fixture link/type"
                );
                rows.insert(relative, Some(std::fs::read(path).unwrap()));
            }
        }
    }
    let mut rows = Inventory::new();
    visit(root, root, &mut rows);
    rows
}

fn assert_absent(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        result => panic!(
            "canonical name must be absent: {}: {result:?}",
            path.display()
        ),
    }
}

struct OwnedTree(PathBuf);

impl Drop for OwnedTree {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn copy_tree(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            copy_tree(&entry.path(), &destination.join(entry.file_name()));
        } else {
            assert!(kind.is_file(), "fixture copy refuses links/special files");
            std::fs::copy(entry.path(), destination.join(entry.file_name())).unwrap();
        }
    }
}

struct Artifact {
    kind: &'static str,
    id: String,
    canonical: PathBuf,
    bytes: Vec<u8>,
}

pub struct Fixture {
    _owned: OwnedTree,
    pub root: PathBuf,
    sidecar: PathBuf,
    run: PathBuf,
    run_name: &'static str,
    case: Case,
    artifacts: Vec<Artifact>,
    sidecar_before: Inventory,
    run_before: Inventory,
    base_before: Inventory,
}

impl Fixture {
    fn new(case: Case) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent_path = std::env::temp_dir().join(format!(
            "ckpt-gc-namespace-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&parent_path).unwrap();
        // Install cleanup only after exclusive creation proved ownership.
        let parent = OwnedTree(parent_path);
        assert!(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
                >= u128::from(PACK_TIME)
        );
        let root = parent.0.join("store");
        let sidecar = parent.0.join("candidate-sidecar");
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../checkpoint-conformance/fixtures/full-lanes"),
            &root,
        );
        std::fs::create_dir(&sidecar).unwrap();
        std::fs::write(
            sidecar.join("owner-sentinel"),
            b"owned sibling, not a deployed broker\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::write(root.join("lock.guard"), b"").unwrap();
        let mut config = parse_json(&std::fs::read_to_string(root.join("store.json")).unwrap())
            .unwrap()
            .into_object()
            .unwrap();
        config.set("schema_version", JsonValue::from("2.0"));
        std::fs::write(
            root.join("store.json"),
            canonicalize(&JsonValue::Object(stamp_config(&config).unwrap())).unwrap(),
        )
        .unwrap();
        let base_before = inventory(&root);

        // Keep all existing live roots complete. These are distinct orphan
        // objects, so sidecar non-recovery can still yield a successful mark.
        let source = root.join(
            "records/98/98415d06c14e0ee2492f8dfb17c09761fbac2a82542db4609cabba0c30b84d5d.json",
        );
        let mut record = parse_json(&std::fs::read_to_string(source).unwrap())
            .unwrap()
            .into_object()
            .unwrap();
        record.remove("id");
        record.remove("integrity");
        record.set("parents", JsonValue::Array(Vec::new()));
        record.set(
            "namespace_witness",
            JsonValue::from("distinct orphan record"),
        );
        let record_id = checkpoint_format::records::compute_id(&record).unwrap();
        record.set("id", JsonValue::from(record_id.clone()));
        record.set("short_serial", JsonValue::from(&record_id.as_str()[..8]));
        record.set(
            "integrity",
            JsonValue::from(checkpoint_format::records::compute_integrity(&record).unwrap()),
        );
        let record_bytes = canonicalize(&JsonValue::Object(record))
            .unwrap()
            .into_bytes();
        assert_eq!(
            checkpoint_format::records::decode_record(std::str::from_utf8(&record_bytes).unwrap())
                .unwrap()
                .id()
                .as_str(),
            record_id.as_str()
        );
        let blob = b"distinct GC namespace orphan blob; never a live fixture root\n".to_vec();
        let blob_id = checkpoint_format::sha256_hex(&blob);
        let (pack, pack_id) = checkpoint_cas::pack::encode_pack(&[(&blob, PACK_TIME)]);
        let artifacts = vec![
            Artifact {
                kind: "record",
                id: record_id.to_string(),
                canonical: root.join(format!("records/{}/{}.json", record_id.shard(), record_id)),
                bytes: record_bytes,
            },
            Artifact {
                kind: "blob",
                id: blob_id.clone(),
                canonical: root.join(format!("objects/{}/{}", &blob_id[..2], blob_id)),
                bytes: blob,
            },
            Artifact {
                kind: "pack",
                id: pack_id.clone(),
                canonical: root.join(format!("objects/pack/{pack_id}.pack")),
                bytes: pack,
            },
        ];
        let run_name = if matches!(case, Case::VersionedRun) {
            "v999-future-run"
        } else {
            "namespace-pending"
        };
        let run = if matches!(case, Case::Sibling) {
            sidecar.join(run_name)
        } else {
            root.join("gc").join(run_name)
        };
        std::fs::create_dir_all(run.join("removals")).unwrap();
        let mut decisions = String::new();
        for artifact in &artifacts {
            assert_absent(&artifact.canonical);
            std::fs::write(
                run.join(format!("removals/{}-{}", artifact.kind, artifact.id)),
                &artifact.bytes,
            )
            .unwrap();
            if artifact.kind != "pack" {
                let mut row = JsonObject::from([
                    ("verdict", JsonValue::from("collectable")),
                    ("kind", JsonValue::from(artifact.kind)),
                    ("id", JsonValue::from(artifact.id.as_str())),
                ]);
                if matches!(case, Case::VersionedRows) {
                    row.set("record_type", JsonValue::from("future-format-not-legacy"));
                    row.set("schema_version", JsonValue::from("999.0"));
                    row.set("version", JsonValue::Int(999));
                }
                decisions.push_str(&canonicalize(&JsonValue::Object(row)).unwrap());
                decisions.push('\n');
            }
        }
        std::fs::write(run.join("decisions.jsonl"), decisions).unwrap();
        let mut pack_row = JsonObject::from([("pack", JsonValue::from(pack_id.as_str()))]);
        if matches!(case, Case::VersionedRows) {
            pack_row.set("record_type", JsonValue::from("future-pack-not-legacy"));
            pack_row.set("schema_version", JsonValue::from("999.0"));
            pack_row.set("version", JsonValue::Int(999));
        }
        std::fs::write(
            run.join("packs.jsonl"),
            format!("{}\n", canonicalize(&JsonValue::Object(pack_row)).unwrap()),
        )
        .unwrap();
        // Readable is sufficient for pending_runs: it does not parse this file.
        if matches!(case, Case::ReadableDone) {
            std::fs::write(
                run.join("done.json"),
                b"readable but deliberately not JSON\n",
            )
            .unwrap();
        }
        let pack_path = run.join(format!("removals/pack-{pack_id}"));
        checkpoint_cas::pack::PackFile::open(pack_id, std::fs::File::open(pack_path).unwrap())
            .unwrap();
        let run_before = inventory(&run);
        let sidecar_before = inventory(&sidecar);
        Self {
            _owned: parent,
            root,
            sidecar,
            run,
            run_name,
            case,
            artifacts,
            sidecar_before,
            run_before,
            base_before,
        }
    }

    fn assert_outcome(&self, outcome: &JsonObject) {
        assert_eq!(outcome.get("consented"), Some(&JsonValue::Bool(true)));
        assert_eq!(outcome.get("swept"), Some(&JsonValue::Bool(true)));
        assert!(
            outcome
                .get("records_walked")
                .and_then(JsonValue::as_int)
                .unwrap()
                > 0
        );
        assert!(!outcome
            .get("roots")
            .and_then(JsonValue::as_array)
            .unwrap()
            .is_empty());
        assert!(outcome
            .get("missing_but_reachable")
            .and_then(JsonValue::as_array)
            .unwrap()
            .is_empty());
        let sweep = outcome.get("sweep").and_then(JsonValue::as_object).unwrap();
        assert_eq!(sweep.get("armed"), Some(&JsonValue::Bool(true)));
        assert_eq!(sweep.get("swept"), Some(&JsonValue::Bool(true)));
        assert_eq!(
            sweep.get("swept_objects").and_then(JsonValue::as_int),
            Some(0)
        );
        let new_run = sweep.get("run").and_then(JsonValue::as_str).unwrap();
        assert_ne!(new_run, self.run_name);
        let done = parse_json(
            &std::fs::read_to_string(self.root.join(format!("gc/{new_run}/done.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            done.as_object().unwrap().get("swept"),
            Some(&JsonValue::Bool(true))
        );

        assert_eq!(
            inventory(&self.sidecar),
            self.sidecar_before,
            "sidecar paths/bytes changed"
        );
        let after_store = inventory(&self.root);
        for (path, before) in &self.base_before {
            assert_eq!(
                after_store.get(path),
                Some(before),
                "live store entry changed: {}",
                path.display()
            );
        }
        let recovered = matches!(
            self.case,
            Case::InsideGc | Case::VersionedRun | Case::VersionedRows
        );
        for artifact in &self.artifacts {
            if recovered {
                assert!(std::fs::symlink_metadata(&artifact.canonical)
                    .unwrap()
                    .is_file());
                assert_eq!(
                    std::fs::read(&artifact.canonical).unwrap(),
                    artifact.bytes,
                    "{} not recovered",
                    artifact.kind
                );
            } else {
                assert_absent(&artifact.canonical);
            }
        }
        let mut after_run = inventory(&self.run);
        if recovered {
            let finished = after_run.remove(Path::new("done.json")).unwrap().unwrap();
            let value = parse_json(std::str::from_utf8(&finished).unwrap()).unwrap();
            assert_eq!(
                value
                    .as_object()
                    .unwrap()
                    .get("superseded_by")
                    .and_then(JsonValue::as_str),
                Some(new_run)
            );
        }
        assert_eq!(
            after_run, self.run_before,
            "old receipts/transitions changed"
        );
    }
}

pub fn run_case(case: Case, collect: impl FnOnce(&Fixture) -> JsonObject) {
    let fixture = Fixture::new(case);
    assert!(!fixture.sidecar.starts_with(&fixture.root));
    let outcome = collect(&fixture);
    fixture.assert_outcome(&outcome);
}

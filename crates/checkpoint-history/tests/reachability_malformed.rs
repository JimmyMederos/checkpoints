//! Conservative reachability evidence for malformed persisted graph edges.

mod common;

use checkpoint_format::canonical::canonical_bytes;
use checkpoint_format::heads::head_filename;
use checkpoint_format::records::{compute_id, compute_integrity};
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::{Root, RootKind, StoreReader, WalkOutcome};

use common::{mint_record, paths_of, temp_store, write_head, write_journal};

const T0: &str = "2026-08-01T00:00:00.000Z";

fn assert_keys(detail: &JsonObject, expected: &[&str]) {
    assert_eq!(
        detail.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        expected
    );
}

fn write_head_value(root: &std::path::Path, name: &str, checkpoint_id: Option<JsonValue>) {
    let paths = paths_of(root);
    let mut head = JsonObject::from([
        ("name", JsonValue::from(name)),
        ("promoted", JsonValue::Bool(false)),
        ("forked_from", JsonValue::Null),
        ("created_at", JsonValue::from(T0)),
        ("updated_at", JsonValue::from(T0)),
    ]);
    if let Some(checkpoint_id) = checkpoint_id {
        head.set("checkpoint_id", checkpoint_id);
    }
    std::fs::write(
        paths.heads_dir.join(head_filename(name).unwrap()),
        canonical_bytes(&JsonValue::Object(head)).unwrap(),
    )
    .unwrap();
}

fn write_record_with_parents(root: &std::path::Path, parents: Vec<JsonValue>) -> String {
    let paths = paths_of(root);
    let draft = JsonObject::from([
        ("schema_version", JsonValue::from("1.0")),
        ("project_id", JsonValue::from("test-project")),
        ("root_id", JsonValue::from("test-root")),
        (
            "producer",
            JsonValue::Object(JsonObject::from([
                ("app", JsonValue::from("checkpoint-history-tests")),
                ("version", JsonValue::from("malformed-parent")),
            ])),
        ),
        ("ts", JsonValue::from(T0)),
        ("parents", JsonValue::Array(parents)),
        ("timeline_id", JsonValue::from("default")),
        ("lanes", JsonValue::Object(JsonObject::new())),
    ]);
    let id = compute_id(&draft).unwrap().to_string();
    let mut record = draft;
    record.set("id", JsonValue::from(id.as_str()));
    record.set("short_serial", JsonValue::from(&id[..8]));
    let integrity = compute_integrity(&record).unwrap().to_string();
    record.set("integrity", JsonValue::from(integrity));
    let shard = paths.records_dir.join(&id[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(
        shard.join(format!("{id}.json")),
        canonical_bytes(&JsonValue::Object(record)).unwrap(),
    )
    .unwrap();
    id
}

fn assert_root_malformed(value: Option<JsonValue>, expected: JsonValue) {
    let root = temp_store("malformed-root");
    let paths = paths_of(&root);
    let valid = mint_record(&paths, T0, &[], JsonObject::new(), "valid-first");
    write_head(&paths, "a-valid", &valid.id, false, None, T0);
    write_head_value(&root, "z-malformed", value);

    let outcome = StoreReader::new(&root).roots(0.0).unwrap();
    let WalkOutcome::CannotTell { reason, detail } = outcome else {
        panic!("a late malformed head must invalidate the complete root set");
    };
    assert_eq!(reason, "root-checkpoint-id-malformed");
    assert_keys(&detail, &["kind", "name", "checkpoint_id"]);
    assert_eq!(detail.get("kind"), Some(&JsonValue::from("head")));
    assert_eq!(detail.get("name"), Some(&JsonValue::from("z-malformed")));
    assert_eq!(detail.get("checkpoint_id"), Some(&expected));
}

#[test]
fn every_silently_shortened_head_target_class_is_cannot_tell() {
    let cases = [
        (None, JsonValue::Null),
        (Some(JsonValue::Null), JsonValue::Null),
        (Some(JsonValue::Int(7)), JsonValue::Int(7)),
        (Some(JsonValue::Bool(false)), JsonValue::Bool(false)),
        (
            Some(JsonValue::Array(vec![JsonValue::from("x")])),
            JsonValue::Array(vec![JsonValue::from("x")]),
        ),
        (
            Some(JsonValue::Object(JsonObject::from([(
                "id",
                JsonValue::from("x"),
            )]))),
            JsonValue::Object(JsonObject::from([("id", JsonValue::from("x"))])),
        ),
        (Some(JsonValue::from("")), JsonValue::from("")),
    ];
    for (value, expected) in cases {
        assert_root_malformed(value, expected);
    }
}

#[test]
fn journal_deletion_and_null_restore_rescue_remain_valid_absences() {
    let root = temp_store("valid-null-root-state");
    let snapshot = JsonValue::Object(JsonObject::from([(
        "heads",
        JsonValue::Object(JsonObject::from([("deleted", JsonValue::Null)])),
    )]));
    write_journal(
        &root,
        &[JsonValue::Object(JsonObject::from([
            ("seq", JsonValue::Int(1)),
            ("kind", JsonValue::from("command")),
            ("command", JsonValue::from("delete")),
            ("inverse", snapshot),
            ("forward", JsonValue::Null),
        ]))],
    );
    std::fs::create_dir_all(root.join("restore")).unwrap();
    std::fs::write(
        root.join("restore/restore-intent.json"),
        canonical_bytes(&JsonValue::Object(JsonObject::from([(
            "rescue_head",
            JsonValue::Null,
        )])))
        .unwrap(),
    )
    .unwrap();
    let store = StoreReader::new(&root);
    let outcome = store.roots(0.0).unwrap();
    let WalkOutcome::Complete(roots) = outcome else {
        panic!("valid null deletion/rescue states must remain complete");
    };
    assert!(roots.roots.is_empty());
}

#[test]
fn collect_roots_reports_the_invalid_restore_intent_field() {
    use checkpoint_history::{collect_roots, WalkStores};

    let root = temp_store("invalid-restore-intent-field");
    let store = StoreReader::new(&root);
    let stores = WalkStores {
        records: &store.records,
        heads: &store.heads,
        journal: &store.journal,
        blobs: &store.blobs,
        registry: &store.registry,
        records_dir: store.paths.records_dir.clone(),
    };
    let read_intent = || {
        Ok(Some(JsonValue::Object(JsonObject::from([
            ("rescue_head", JsonValue::Null),
            ("lineage", JsonValue::Object(JsonObject::new())),
        ]))))
    };
    let outcome = collect_roots(&stores, Some(&read_intent), None, &[]).unwrap();
    let WalkOutcome::CannotTell { reason, detail } = outcome else {
        panic!("invalid lineage must prevent root collection");
    };
    assert_eq!(reason, "restore-intent-unreadable");
    assert_eq!(
        detail.get("field"),
        Some(&JsonValue::from("lineage.target_id"))
    );
}

#[test]
fn malformed_journal_target_has_exact_root_reason_and_detail() {
    let root = temp_store("malformed-journal-root");
    write_journal(
        &root,
        &[JsonValue::Object(JsonObject::from([
            ("seq", JsonValue::Int(9)),
            ("kind", JsonValue::from("command")),
            ("command", JsonValue::from("overwrite")),
            (
                "inverse",
                JsonValue::Object(JsonObject::from([(
                    "heads",
                    JsonValue::Object(JsonObject::from([(
                        "side",
                        JsonValue::Object(JsonObject::from([(
                            "checkpoint_id",
                            JsonValue::Bool(true),
                        )])),
                    )])),
                )])),
            ),
            ("forward", JsonValue::Null),
        ]))],
    );
    let outcome = StoreReader::new(&root).roots(0.0).unwrap();
    let WalkOutcome::CannotTell { reason, detail } = outcome else {
        panic!("malformed journal target must invalidate root collection");
    };
    assert_eq!(reason, "root-checkpoint-id-malformed");
    assert_keys(&detail, &["kind", "name", "checkpoint_id"]);
    assert_eq!(detail.get("kind"), Some(&JsonValue::from("journal")));
    assert_eq!(detail.get("name"), Some(&JsonValue::from("overwrite:side")));
    assert_eq!(detail.get("checkpoint_id"), Some(&JsonValue::Bool(true)));
}

#[test]
fn every_silently_shortened_parent_class_blocks_a_compound_walk() {
    let malformed = [
        JsonValue::Null,
        JsonValue::Int(7),
        JsonValue::Bool(false),
        JsonValue::Array(vec![JsonValue::from("x")]),
        JsonValue::Object(JsonObject::from([("id", JsonValue::from("x"))])),
        JsonValue::from(""),
    ];
    for parent in malformed {
        let root = temp_store("malformed-parent");
        let paths = paths_of(&root);
        let valid = mint_record(&paths, T0, &[], JsonObject::new(), "valid-parent");
        let child = write_record_with_parents(
            &root,
            vec![JsonValue::from(valid.id.as_str()), parent.clone()],
        );
        write_head(&paths, "main", &child, false, None, T0);
        let store = StoreReader::new(&root);
        let WalkOutcome::Complete(roots) = store.roots(0.0).unwrap() else {
            panic!("the root itself is valid");
        };
        let outcome = store.reachable(&roots.roots).unwrap();
        let WalkOutcome::CannotTell { reason, detail } = outcome else {
            panic!("a late malformed parent must invalidate the entire mark");
        };
        assert_eq!(reason, "record-parent-malformed");
        assert_keys(&detail, &["id", "index", "parent"]);
        assert_eq!(detail.get("id"), Some(&JsonValue::from(child.as_str())));
        assert_eq!(detail.get("index"), Some(&JsonValue::Int(1)));
        assert_eq!(detail.get("parent"), Some(&parent));
    }
}

#[test]
fn noncanonical_string_parent_retains_existing_fail_closed_reason() {
    let root = temp_store("noncanonical-parent");
    let paths = paths_of(&root);
    let child = write_record_with_parents(&root, vec![JsonValue::from("NOT-A-RECORD-ID")]);
    write_head(&paths, "main", &child, false, None, T0);
    let store = StoreReader::new(&root);
    let WalkOutcome::Complete(roots) = store.roots(0.0).unwrap() else {
        panic!("the root itself is valid");
    };
    let outcome = store.reachable(&roots.roots).unwrap();
    let WalkOutcome::CannotTell { reason, detail } = outcome else {
        panic!("a malformed string parent must still fail closed");
    };
    assert_eq!(reason, "record-unreadable");
    assert_eq!(detail.get("id"), Some(&JsonValue::from("NOT-A-RECORD-ID")));
    assert_eq!(detail.get("code"), Some(&JsonValue::from("record/bad-id")));
}

#[test]
fn noncanonical_string_root_retains_existing_fail_closed_reason() {
    let root = temp_store("noncanonical-root");
    write_head_value(&root, "main", Some(JsonValue::from("NOT-A-RECORD-ID")));
    let store = StoreReader::new(&root);
    let WalkOutcome::Complete(roots) = store.roots(0.0).unwrap() else {
        panic!("a nonempty string root retains downstream validation");
    };
    let outcome = store.reachable(&roots.roots).unwrap();
    let WalkOutcome::CannotTell { reason, detail } = outcome else {
        panic!("a noncanonical string root must still fail closed");
    };
    assert_eq!(reason, "record-unreadable");
    assert_keys(&detail, &["id", "code"]);
    assert_eq!(detail.get("id"), Some(&JsonValue::from("NOT-A-RECORD-ID")));
    assert_eq!(detail.get("code"), Some(&JsonValue::from("record/bad-id")));
}

#[test]
fn public_empty_root_cannot_bypass_conservative_marking() {
    let root = temp_store("public-empty-root");
    let store = StoreReader::new(&root);
    let roots = [
        Root {
            kind: RootKind::Head,
            name: "valid-first".to_string(),
            checkpoint_id: "f".repeat(64),
        },
        Root {
            kind: RootKind::Journal,
            name: "late-empty".to_string(),
            checkpoint_id: String::new(),
        },
    ];
    let outcome = store.reachable(&roots).unwrap();
    let WalkOutcome::CannotTell { reason, detail } = outcome else {
        panic!("an empty public root must invalidate the whole mark");
    };
    assert_eq!(reason, "root-checkpoint-id-malformed");
    assert_keys(&detail, &["kind", "name", "checkpoint_id"]);
    assert_eq!(detail.get("kind"), Some(&JsonValue::from("journal")));
    assert_eq!(detail.get("name"), Some(&JsonValue::from("late-empty")));
    assert_eq!(detail.get("checkpoint_id"), Some(&JsonValue::from("")));
}

#[test]
fn a_file_entry_without_a_hash_invalidates_the_mark() {
    let root = temp_store("missing-file-hash");
    let paths = paths_of(&root);
    let payload = checkpoint_format::parse_json(
        r#"{"entries":[{"path":"file.txt","kind":"file"}],"ignore":{"patterns":[]}}"#,
    )
    .unwrap();
    let manifest = common::write_manifest(&paths, "files", 1, payload);
    let record = mint_record(
        &paths,
        T0,
        &[],
        JsonObject::from([("files", manifest)]),
        "missing-file-hash",
    );
    let store = StoreReader::new(&root);
    let result = store
        .reachable(&[Root {
            kind: RootKind::Head,
            name: "main".to_string(),
            checkpoint_id: record.id,
        }])
        .unwrap();
    let WalkOutcome::CannotTell { reason, detail } = result else {
        panic!("missing file hash must invalidate the mark");
    };
    assert_eq!(reason, "lane-cannot-enumerate");
    assert_eq!(
        detail.get("lane").and_then(JsonValue::as_str),
        Some("files")
    );
}

/// A long chain, a diamond and a parent that is not there: the walk marks each
/// record once and ends, and says what it could not read.
#[test]
fn deep_chains_diamonds_and_dangling_parents_terminate() {
    let root = temp_store("walks");
    let paths = paths_of(&root);
    let mut tip: Option<String> = None;
    for i in 0..1500 {
        let parents: Vec<&str> = tip.as_deref().into_iter().collect();
        let record = mint_record(
            &paths,
            T0,
            &parents,
            JsonObject::new(),
            &format!("deep-{i}"),
        );
        tip = Some(record.id);
    }
    let tip = &tip.unwrap();
    let left = mint_record(&paths, T0, &[tip], JsonObject::new(), "left");
    let right = mint_record(&paths, T0, &[tip], JsonObject::new(), "right");
    let join = mint_record(
        &paths,
        T0,
        &[&left.id, &right.id],
        JsonObject::new(),
        "join",
    );
    write_head(&paths, "main", &join.id, false, None, T0);
    let store = StoreReader::new(&root);
    let walk = |store: &StoreReader| match store.roots(0.0).unwrap() {
        WalkOutcome::Complete(roots) => store.reachable(&roots.roots).unwrap(),
        WalkOutcome::CannotTell { reason, .. } => panic!("roots: {reason}"),
    };
    match walk(&store) {
        WalkOutcome::Complete(set) => assert_eq!(set.records, 1503),
        WalkOutcome::CannotTell { reason, .. } => panic!("{reason}"),
    }

    let absent = "f".repeat(64);
    let dangling = mint_record(&paths, T0, &[&absent], JsonObject::new(), "dangling");
    write_head(&paths, "side", &dangling.id, false, None, T0);
    match walk(&store) {
        WalkOutcome::Complete(_) => panic!("a missing parent cannot be a complete walk"),
        WalkOutcome::CannotTell { reason, .. } => assert_eq!(reason, "record-pruned-or-absent"),
    }
}

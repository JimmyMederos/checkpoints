//! Wave-3 ruling: malformed persisted head targets converge on the canonical
//! `record/bad-id` owner before either file engine can write anything.

use std::path::{Path, PathBuf};

use checkpoint_format::{canonical_bytes, JsonObject, JsonValue};
use checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_verbs::load::load_save_file;
use checkpoint_verbs::take::take_files;

use super::common::{
    capture_files, epoch_ms, name_head, open_store, seed_tree, set_current, FileRow, StoreFixture,
    TempDir,
};

fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn visit(base: &Path, at: &Path, rows: &mut Vec<(PathBuf, Vec<u8>)>) {
        let mut entries: Vec<_> = std::fs::read_dir(at)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                visit(base, &path, rows);
            } else {
                rows.push((
                    path.strip_prefix(base).unwrap().to_path_buf(),
                    std::fs::read(&path).unwrap(),
                ));
            }
        }
    }
    let mut rows = Vec::new();
    visit(root, root, &mut rows);
    rows
}

fn malformed_cases() -> Vec<(&'static str, Option<JsonValue>, &'static str)> {
    vec![
        ("missing", None, "undefined"),
        ("null", Some(JsonValue::Null), "null"),
        ("boolean", Some(JsonValue::Bool(true)), "true"),
        ("number", Some(JsonValue::Int(42)), "42"),
        (
            "array",
            Some(JsonValue::Array(vec![JsonValue::Int(1), JsonValue::Null])),
            "1,",
        ),
        (
            "object",
            Some(JsonValue::Object(JsonObject::new())),
            "[object Object]",
        ),
        ("empty", Some(JsonValue::from("")), ""),
        ("short", Some(JsonValue::from("abc")), "abc"),
        (
            "uppercase",
            Some(JsonValue::from("A".repeat(64))),
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        ),
    ]
}

fn assert_bad_id(
    error: checkpoint_format::CheckpointError,
    value: Option<&JsonValue>,
    rendered: &str,
) {
    assert_eq!(error.code, "record/bad-id");
    assert_eq!(error.message, format!("not a checkpoint id: {rendered}"));
    assert_eq!(
        error.detail,
        JsonObject::from([("id", value.cloned().unwrap_or(JsonValue::Null))])
    );
}

fn write_malformed_head(store: &StoreFixture, value: Option<&JsonValue>) {
    let mut head = JsonObject::from([("name", JsonValue::from("bad"))]);
    if let Some(value) = value {
        head.set("checkpoint_id", value.clone());
    }
    let path = store.publisher.paths().heads_dir.join("bad.json");
    std::fs::write(path, canonical_bytes(&JsonValue::Object(head)).unwrap()).unwrap();
}

#[test]
fn load_malformed_head_targets_refuse_exactly_without_writes() {
    let base = TempDir::new("load-malformed-head");
    let project = base.0.join("project");
    seed_tree(&project, &[FileRow::File("kept.txt", b"kept\n")]);
    let store = open_store(&base.0);
    let record = capture_files(&store, &project);
    name_head(&store, "main", &record);
    name_head(&store, "bad", &record);
    set_current(&store, "main");

    for (label, value, rendered) in malformed_cases() {
        write_malformed_head(&store, value.as_ref());
        let store_before = snapshot(&store.store_root);
        let tree_before = snapshot(&project);
        let error = load_save_file(
            &store.publisher,
            epoch_ms,
            "bad",
            Some(&project),
            None,
            true,
            true,
            false,
            false,
            DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap_err();
        assert_bad_id(error, value.as_ref(), rendered);
        assert_eq!(snapshot(&store.store_root), store_before, "case {label}");
        assert_eq!(snapshot(&project), tree_before, "case {label}");
    }
}

#[test]
fn take_malformed_head_targets_refuse_exactly_without_writes() {
    let base = TempDir::new("take-malformed-head");
    let project = base.0.join("project");
    seed_tree(&project, &[FileRow::File("kept.txt", b"kept\n")]);
    let store = open_store(&base.0);
    let record = capture_files(&store, &project);
    name_head(&store, "main", &record);
    name_head(&store, "bad", &record);
    set_current(&store, "main");

    for (label, value, rendered) in malformed_cases() {
        write_malformed_head(&store, value.as_ref());
        let store_before = snapshot(&store.store_root);
        let tree_before = snapshot(&project);
        let error = take_files(
            &store.publisher,
            "bad",
            Some(&project),
            &["kept.txt"],
            true,
            true,
            false,
            false,
            DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap_err();
        assert_bad_id(error, value.as_ref(), rendered);
        assert_eq!(snapshot(&store.store_root), store_before, "case {label}");
        assert_eq!(snapshot(&project), tree_before, "case {label}");
    }
}

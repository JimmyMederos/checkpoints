use checkpoint_format::{canonicalize, parse_json, JsonValue};
use checkpoint_store::{garbage_collect, GcRequest};

use super::support::{add_orphans, fixture, with_clock};

#[test]
fn malformed_late_root_projects_gc_cannot_assess_before_receipts_or_deletion() {
    let root = fixture();
    let (record, blob) = add_orphans(&root);
    let head_path = std::fs::read_dir(root.join("heads"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    let mut head = parse_json(&std::fs::read_to_string(&head_path).unwrap()).unwrap();
    let JsonValue::Object(object) = &mut head else {
        panic!("head must be an object")
    };
    object.set("checkpoint_id", JsonValue::Null);
    std::fs::write(&head_path, canonicalize(&head).unwrap()).unwrap();
    let record_before = std::fs::read(&record).unwrap();
    let blob_before = std::fs::read(&blob).unwrap();
    for consented in [false, true] {
        let error = with_clock("4102444800000", || {
            garbage_collect(GcRequest {
                root: root.clone(),
                consented,
                project_id: None,
            })
            .unwrap_err()
        });
        assert_eq!(error.code, "gc/cannot-assess");
        assert_eq!(
            error.detail.get("reason").and_then(JsonValue::as_str),
            Some("root-checkpoint-id-malformed")
        );
        assert!(!root.join("gc").exists());
        assert_eq!(std::fs::read(&record).unwrap(), record_before);
        assert_eq!(std::fs::read(&blob).unwrap(), blob_before);
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn symlink_candidate_refuses_instead_of_becoming_garbage() {
    use std::os::unix::fs::symlink;

    let root = fixture();
    std::fs::create_dir_all(root.join("objects/aa")).unwrap();
    let name = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    symlink(root.join("store.json"), root.join("objects/aa").join(name)).unwrap();
    let error = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: false,
            project_id: None,
        })
        .unwrap_err()
    });
    assert_eq!(error.code, "gc/cannot-assess");
    assert!(root
        .join("objects/aa")
        .join(name)
        .symlink_metadata()
        .is_ok());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn malformed_record_and_blob_names_use_the_candidate_inventory_refusal() {
    for (relative, found) in [
        (
            "records/aa/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaag.json",
            "bad record id",
        ),
        (
            "objects/aa/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaag",
            "bad blob id",
        ),
    ] {
        let root = fixture();
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"hostile").unwrap();
        let error = with_clock("4102444800000", || {
            garbage_collect(GcRequest {
                root: root.clone(),
                consented: true,
                project_id: None,
            })
            .unwrap_err()
        });
        assert_eq!(error.code, "gc/cannot-assess");
        assert_eq!(
            error.detail.get("reason").and_then(JsonValue::as_str),
            Some("candidate-inventory-malformed")
        );
        let detail = error.detail.get("detail").unwrap().as_object().unwrap();
        assert_eq!(detail.keys().collect::<Vec<_>>(), vec!["path", "found"]);
        assert_eq!(
            detail.get("path").and_then(JsonValue::as_str),
            Some(relative)
        );
        assert_eq!(detail.get("found").and_then(JsonValue::as_str), Some(found));
        assert_eq!(std::fs::read(path).unwrap(), b"hostile");
        assert!(!root.join("gc").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn missing_or_malformed_store_config_refuses_before_gc_receipts() {
    for (contents, expected) in [
        (None, "gc/cannot-assess"),
        (Some(b"not json\n".as_slice()), "store/config-unreadable"),
    ] {
        let root = fixture();
        let (record, blob) = add_orphans(&root);
        let record_before = std::fs::read(&record).unwrap();
        let blob_before = std::fs::read(&blob).unwrap();
        match contents {
            None => std::fs::remove_file(root.join("store.json")).unwrap(),
            Some(bytes) => std::fs::write(root.join("store.json"), bytes).unwrap(),
        }
        let error = with_clock("4102444800000", || {
            garbage_collect(GcRequest {
                root: root.clone(),
                consented: true,
                project_id: None,
            })
            .unwrap_err()
        });
        assert_eq!(error.code, expected);
        assert!(!root.join("gc").exists());
        assert_eq!(std::fs::read(record).unwrap(), record_before);
        assert_eq!(std::fs::read(blob).unwrap(), blob_before);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn explicit_foreign_project_refuses_before_gc_receipts_or_deletion() {
    let root = fixture();
    let (record, blob) = add_orphans(&root);
    let record_before = std::fs::read(&record).unwrap();
    let blob_before = std::fs::read(&blob).unwrap();
    let error = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: Some("foreign/project".to_string()),
        })
        .unwrap_err()
    });
    assert_eq!(error.code, "store/foreign-store");
    assert!(!root.join("gc").exists());
    assert_eq!(std::fs::read(record).unwrap(), record_before);
    assert_eq!(std::fs::read(blob).unwrap(), blob_before);
    std::fs::remove_dir_all(root).unwrap();
}

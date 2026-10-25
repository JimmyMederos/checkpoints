#![cfg(all(feature = "linked-archive-prototype", target_os = "linux"))]
mod common;
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::{recover, recover_linked_archive};
use common::{mode_of, put_blob, put_record, record_json, TempDir};
const ID: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555ffff6666aaaa1111bbbb2222";
fn fixture(directories: &str, path: &str) -> TempDir {
    let temp = TempDir::new("linked-archive");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = temp.path().join("store");
    let hash = put_blob(&store, b"rescued\n");
    let manifest = format!(
        r#"{{"payload":{{"entries":[{{"kind":"file","path":"{path}","hash":"{hash}","size":8,"mode":493}}],"skipped":[],"linked_archive":{{"version":1,"root_mode":448,"directories":{directories}}}}}}}"#
    );
    let manifest_hash = put_blob(&store, manifest.as_bytes());
    put_record(&store, ID, &record_json(&manifest_hash));
    temp
}
#[test]
fn explicit_reader_recovers_empty_directories_and_modes_independently() {
    let temp = fixture(
        r#"[{"path":"nested","mode":493},{"path":"empty","mode":1512}]"#,
        "nested/a.txt",
    );
    let out = temp.path().join("out");
    let result =
        recover_linked_archive(&temp.path().join("store"), ID, &out, &BudgetPolicy::new()).unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(
        std::fs::read(out.join("nested/a.txt")).unwrap(),
        b"rescued\n"
    );
    assert!(out.join("empty").is_dir());
    assert_eq!(mode_of(&out), 0o700);
    assert_eq!(mode_of(&out.join("nested")), 0o755);
    assert_eq!(mode_of(&out.join("empty")), 0o750);
    assert_eq!(result.receipt.privileged_modes_stripped, 1);
    assert!(result.receipt_json.contains("\"directories\":3"));
}
#[test]
fn malformed_directory_shape_refuses_before_creating_output() {
    for (dirs, path) in [
        (r#"[]"#, "nested/a.txt"),
        (r#"[{"path":"../outside","mode":493}]"#, "a.txt"),
        (
            r#"[{"path":"empty","mode":493},{"path":"empty","mode":493}]"#,
            "a.txt",
        ),
        (r#"[{"path":"a.txt","mode":493}]"#, "a.txt"),
        (r#"[{"path":"empty","mode":65535}]"#, "a.txt"),
    ] {
        let temp = fixture(dirs, path);
        let out = temp.path().join("out");
        assert!(
            recover_linked_archive(&temp.path().join("store"), ID, &out, &BudgetPolicy::new())
                .is_err()
        );
        assert!(!out.exists());
    }
}
#[test]
fn ordinary_recovery_keeps_its_existing_file_only_contract() {
    let temp = fixture(r#"[{"path":"empty","mode":493}]"#, "a.txt");
    let out = temp.path().join("ordinary");
    let result = recover(
        &temp.path().join("store"),
        ID,
        Some(&out),
        false,
        &BudgetPolicy::new(),
        false,
    )
    .unwrap();
    assert_eq!(result.exit_code, 0);
    assert!(!out.join("empty").exists());
    assert!(!result.receipt_json.contains("linked_archive"));
}

#[test]
fn linked_recovery_refuses_existing_output_and_store_descendants_without_effects() {
    let temp = fixture(r#"[]"#, "a.txt");
    let store = temp.path().join("store");
    let existing = temp.path().join("existing");
    std::fs::create_dir(&existing).unwrap();
    std::fs::write(existing.join("sentinel"), b"unchanged").unwrap();
    let before_mode = mode_of(&existing);
    for out in [&existing, &store.join("records/new-output")] {
        assert!(recover_linked_archive(&store, ID, out, &BudgetPolicy::new()).is_err());
    }
    assert_eq!(
        std::fs::read(existing.join("sentinel")).unwrap(),
        b"unchanged"
    );
    assert_eq!(mode_of(&existing), before_mode);
    assert!(!store.join("records/new-output").exists());
}

#[test]
fn actual_blob_bounds_and_size_mismatch_do_not_write_the_file() {
    for (label, data) in [
        ("mismatch", vec![1u8; 9]),
        ("oversized", vec![2u8; 16 * 1024 * 1024 + 1]),
    ] {
        let temp = fixture(r#"[]"#, "a.txt");
        let store = temp.path().join("store");
        let hash = put_blob(&store, &data);
        let manifest = format!(
            r#"{{"payload":{{"entries":[{{"kind":"file","path":"a.txt","hash":"{hash}","size":8,"mode":420}}],"skipped":[],"linked_archive":{{"version":1,"root_mode":448,"directories":[]}}}}}}"#
        );
        let manifest = put_blob(&store, manifest.as_bytes());
        put_record(&store, ID, &record_json(&manifest));
        let out = temp.path().join(label);
        let raised = BudgetPolicy::new().with_override("files-content", 1024 * 1024 * 1024);
        let result = recover_linked_archive(&store, ID, &out, &raised).unwrap();
        assert_eq!(result.exit_code, 1);
        assert_eq!(result.receipt.bad.len(), 1);
        assert!(!out.join("a.txt").exists());
    }
}

//! Public recovery claims a new output root and never replaces an occupied leaf.
mod common;

use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::recover;
use common::{put_blob, put_manifest, put_record, record_json, TempDir};
use std::process::Command;

const ID: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555ffff6666aaaa1111bbbb2222";

fn fixture(entries: Option<&str>) -> TempDir {
    let dir = TempDir::new("fresh-output");
    let store = dir.path().join("store");
    let hash = put_blob(&store, b"checkpoint bytes\n");
    let default = format!(
        "[{{\"path\":\"saved\",\"kind\":\"file\",\"size\":17,\"hash\":\"{hash}\",\"mode\":420}}]"
    );
    let manifest = put_manifest(&store, entries.unwrap_or(&default));
    put_record(&store, ID, &record_json(&manifest));
    dir
}

#[test]
fn existing_outputs_preserve_data_and_refuse_without_a_receipt() {
    let dir = fixture(None);
    let store = dir.path().join("store");
    let store_before = common::tree_snapshot(&store);
    let empty = dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let populated = dir.path().join("populated");
    std::fs::create_dir(&populated).unwrap();
    std::fs::write(populated.join("saved"), b"irreplaceable user data\n").unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"user file\n").unwrap();
    for out in [&empty, &populated, &file] {
        let result = Command::new(env!("CARGO_BIN_EXE_checkpoint-recover"))
            .args([
                "--store",
                store.to_str().unwrap(),
                "--ref",
                ID,
                "--out",
                out.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty(), "refusal cannot issue a receipt");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains("recover/out-exists"), "{stderr}");
    }
    assert!(std::fs::read_dir(&empty).unwrap().next().is_none());
    assert_eq!(
        std::fs::read(populated.join("saved")).unwrap(),
        b"irreplaceable user data\n"
    );
    assert_eq!(std::fs::read_dir(&populated).unwrap().count(), 1);
    assert_eq!(std::fs::read(&file).unwrap(), b"user file\n");
    assert_eq!(common::tree_snapshot(&store), store_before);
}

#[test]
fn empty_recovery_reserves_a_fresh_directory_and_verify_only_has_no_effect() {
    let dir = fixture(Some("[]"));
    let store = dir.path().join("store");
    let out = dir.path().join("parents/not-yet-created/output");
    let result = recover(&store, ID, Some(&out), true, &BudgetPolicy::new(), false).unwrap();
    assert_eq!(result.exit_code, 0);
    assert!(result.receipt.out.is_none());
    assert!(!out.parent().unwrap().exists());
    let result = recover(&store, ID, Some(&out), false, &BudgetPolicy::new(), false).unwrap();
    assert_eq!(result.exit_code, 0);
    assert!(out.is_dir());
    assert!(std::fs::read_dir(&out).unwrap().next().is_none());
    let err = recover(&store, ID, Some(&out), false, &BudgetPolicy::new(), false).unwrap_err();
    assert!(err.message.contains("recover/out-exists"), "{err}");
    // Verification is read-only even when an output already exists.
    assert_eq!(
        recover(&store, ID, Some(&out), true, &BudgetPolicy::new(), false)
            .unwrap()
            .exit_code,
        0
    );
}

#[test]
fn duplicate_manifest_paths_are_counted_without_replacing_the_first_file() {
    let dir = fixture(None);
    let store = dir.path().join("store");
    let first = put_blob(&store, b"first\n");
    let second = put_blob(&store, b"second\n");
    let manifest = put_manifest(&store, &format!(
        "[{{\"path\":\"same\",\"hash\":\"{first}\",\"size\":6}},{{\"path\":\"same\",\"hash\":\"{second}\",\"size\":7}},{{\"path\":\"healthy\",\"hash\":\"{second}\",\"size\":7}}]"
    ));
    put_record(&store, ID, &record_json(&manifest));
    let out = dir.path().join("recovered");
    let result = recover(&store, ID, Some(&out), false, &BudgetPolicy::new(), false).unwrap();
    assert_eq!(result.exit_code, 1);
    assert_eq!(result.receipt.bad.len(), 1);
    assert_eq!(result.receipt.bad[0].path, "same");
    assert!(result.receipt.bad[0].error.contains("EEXIST"));
    assert_eq!(std::fs::read(out.join("same")).unwrap(), b"first\n");
    assert_eq!(std::fs::read(out.join("healthy")).unwrap(), b"second\n");
    assert_eq!(
        std::fs::read_dir(&out).unwrap().count(),
        2,
        "failed staging must be swept"
    );
    assert!(
        recover(&store, ID, Some(&out), false, &BudgetPolicy::new(), false)
            .unwrap_err()
            .message
            .contains("recover/out-exists")
    );
    assert_eq!(std::fs::read(out.join("same")).unwrap(), b"first\n");
}

#[test]
fn two_concurrent_recoveries_cannot_share_the_output_claim() {
    let dir = fixture(None);
    let store = dir.path().join("store");
    let out = dir.path().join("recovered");
    let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let (store, out, ready) = (store.clone(), out.clone(), ready.clone());
        workers.push(std::thread::spawn(move || {
            ready.wait();
            recover(&store, ID, Some(&out), false, &BudgetPolicy::new(), false)
        }));
    }
    let outcomes = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
    let refused = outcomes
        .iter()
        .find_map(|result| result.as_ref().err())
        .unwrap();
    assert!(refused.message.contains("recover/out-exists"), "{refused}");
    let recovered = outcomes
        .iter()
        .find_map(|result| result.as_ref().ok())
        .unwrap();
    assert_eq!(recovered.exit_code, 0);
    assert!(recovered.receipt.bad.is_empty());
    assert_eq!(
        std::fs::read(out.join("saved")).unwrap(),
        b"checkpoint bytes\n"
    );
}

#[cfg(unix)]
#[test]
fn final_symlink_is_preserved_and_missing_parent_symlinks_are_not_followed() {
    use std::os::unix::fs::symlink;
    let dir = fixture(None);
    let store = dir.path().join("store");
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("saved"), b"outside data").unwrap();
    let before = common::tree_snapshot(&outside);
    let out = dir.path().join("out-link");
    symlink(&outside, &out).unwrap();
    let err = recover(&store, ID, Some(&out), false, &BudgetPolicy::new(), false).unwrap_err();
    assert!(err.message.contains("recover/out-exists"), "{err}");
    assert!(std::fs::symlink_metadata(&out)
        .unwrap()
        .file_type()
        .is_symlink());
    let link_parent = dir.path().join("missing");
    symlink(outside.join("not-created"), &link_parent).unwrap();
    assert!(recover(
        &store,
        ID,
        Some(&link_parent.join("output")),
        false,
        &BudgetPolicy::new(),
        false
    )
    .is_err());
    assert_eq!(common::tree_snapshot(&outside), before);
}

#[test]
fn source_store_existing_descendants_refuse_before_creating_any_output() {
    let dir = fixture(None);
    let store = dir.path().join("store");
    std::fs::create_dir_all(store.join("already/inside")).unwrap();
    let before = common::tree_snapshot(&store);
    for out in [
        store.join("new"),
        store.join("already/inside/new-parent/output"),
    ] {
        let err = recover(&store, ID, Some(&out), false, &BudgetPolicy::new(), false).unwrap_err();
        assert!(err.message.contains("recover/out-inside-store"), "{err}");
        assert!(!out.exists());
    }
    assert!(!store.join("already/inside/new-parent").exists());
    assert_eq!(common::tree_snapshot(&store), before);
}

#[test]
fn relative_output_path_recovers_into_missing_parents() {
    let dir = fixture(None);
    // Keep the output on the cwd's drive: Windows temp fixtures can live
    // on a different drive, which cannot be expressed as a relative path.
    let name = format!(
        "ckpt-relative-output-{}",
        dir.path().file_name().unwrap().to_string_lossy()
    );
    let out_relative = std::path::Path::new(".").join(&name).join("parents/output");
    let result = recover(
        &dir.path().join("store"),
        ID,
        Some(&out_relative),
        false,
        &BudgetPolicy::new(),
        false,
    )
    .unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(
        std::fs::read(out_relative.join("saved")).unwrap(),
        b"checkpoint bytes\n"
    );
    std::fs::remove_dir_all(name).unwrap();
}

#[cfg(unix)]
#[test]
fn non_utf8_output_parent_refuses_without_touching_the_replacement_character_sibling() {
    use std::os::unix::ffi::OsStringExt;
    let dir = fixture(None);
    let store = dir.path().join("store");
    let invalid = dir
        .path()
        .join(std::ffi::OsString::from_vec(b"parent-\xff".to_vec()));
    let replacement = dir.path().join("parent-\u{fffd}");
    std::fs::create_dir(&invalid).unwrap();
    std::fs::create_dir(&replacement).unwrap();
    std::fs::write(replacement.join("sentinel"), b"user sibling data").unwrap();
    let err = recover(
        &store,
        ID,
        Some(&invalid.join("output")),
        false,
        &BudgetPolicy::new(),
        false,
    )
    .unwrap_err();
    assert!(err.message.contains("recover/out-invalid"), "{err}");
    assert!(std::fs::read_dir(&invalid).unwrap().next().is_none());
    assert_eq!(
        std::fs::read(replacement.join("sentinel")).unwrap(),
        b"user sibling data"
    );
    assert_eq!(std::fs::read_dir(&replacement).unwrap().count(), 1);
    assert!(!replacement.join("output").exists());
    let invalid_leaf = dir
        .path()
        .join(std::ffi::OsString::from_vec(b"output-\xff".to_vec()));
    let replacement_leaf = dir.path().join("output-\u{fffd}");
    let err = recover(
        &store,
        ID,
        Some(&invalid_leaf),
        false,
        &BudgetPolicy::new(),
        false,
    )
    .unwrap_err();
    assert!(err.message.contains("recover/out-invalid"), "{err}");
    assert!(!invalid_leaf.exists());
    assert!(
        !replacement_leaf.exists(),
        "no lossy output name may be created"
    );
}

#[cfg(unix)]
#[test]
fn non_utf8_cwd_refuses_relative_cli_output_without_touching_a_utf8_sibling() {
    use std::os::unix::ffi::OsStringExt;
    let dir = fixture(None);
    let store = dir.path().join("store");
    let invalid_cwd = dir
        .path()
        .join(std::ffi::OsString::from_vec(b"cwd-\xff".to_vec()));
    let replacement = dir.path().join("cwd-\u{fffd}");
    std::fs::create_dir(&invalid_cwd).unwrap();
    std::fs::create_dir(&replacement).unwrap();
    std::fs::write(replacement.join("sentinel"), b"user cwd sibling data").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_checkpoint-recover"))
        .args([
            "--store",
            store.to_str().unwrap(),
            "--ref",
            ID,
            "--out",
            "rescued",
        ])
        .current_dir(&invalid_cwd)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stdout.is_empty(), "refusal must not issue a receipt");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("recover/out-invalid"), "{stderr}");
    assert!(std::fs::read_dir(&invalid_cwd).unwrap().next().is_none());
    assert_eq!(
        std::fs::read(replacement.join("sentinel")).unwrap(),
        b"user cwd sibling data"
    );
    assert_eq!(std::fs::read_dir(&replacement).unwrap().count(), 1);
    assert!(!replacement.join("rescued").exists());
}

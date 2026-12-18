use std::path::Path;

use checkpoint_format::{JsonValue, RecordId};
use checkpoint_history::error::Error;
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::store::StoreReader;
#[cfg(unix)]
use checkpoint_integrity::prove::PROVED;
use checkpoint_integrity::prove::{
    prove_checkpoint, prove_checkpoint_for_testing, NOT_PROVED, PROVE_CANNOT_TELL,
};

use super::support::{copy_dir, corpus_dir, field, plant_symlink, tempdir};

#[test]
fn prove_refuses_a_non_empty_into() {
    let corpus = corpus_dir();
    let work = tempdir("non-empty-into");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let into = work.join("occupied");
    std::fs::create_dir_all(&into).expect("mkdir");
    std::fs::write(into.join("already-here.txt"), b"mine").expect("plant");

    let store = StoreReader::new(&store_copy);
    let error =
        prove_checkpoint(&store, None, Some(&into), false, None, || 0.0).expect_err("must refuse");
    let Error::Checkpoint(error) = error else {
        panic!("a typed refusal, not raw I/O");
    };
    assert_eq!(error.code, "prove/target-not-empty");
    assert_eq!(
        error.message,
        format!(
            "refusing to rehearse into {}: it holds 1 entry already",
            into.display()
        )
    );
    assert_eq!(
        error.detail.get("holds"),
        Some(&JsonValue::Array(vec![JsonValue::from("already-here.txt")]))
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_refuses_a_target_inside_the_store() {
    let corpus = corpus_dir();
    let work = tempdir("inside-store");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);

    let store = StoreReader::new(&store_copy);
    for into in [store_copy.clone(), store_copy.join("objects")] {
        let error = prove_checkpoint(&store, None, Some(&into), false, None, || 0.0)
            .expect_err("must refuse");
        let Error::Checkpoint(error) = error else {
            panic!("a typed refusal, not raw I/O");
        };
        assert_eq!(error.code, "prove/target-inside-store");
        assert!(error.message.ends_with("that is inside the store itself"));
    }
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_refuses_a_symlinked_alias_of_the_store() {
    // regression: the inside-store check must see through a symlinked
    // alias — `--into alias/scratch` is lexically OUTSIDE the store and
    // physically INSIDE it, and a rehearsal there would write into the
    // store being proved.
    let corpus = corpus_dir();
    let work = tempdir("alias-into");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let alias = work.join("alias");
    plant_symlink(&store_copy, &alias);

    let store = StoreReader::new(&store_copy);
    let into = alias.join("scratch");
    let error =
        prove_checkpoint(&store, None, Some(&into), false, None, || 0.0).expect_err("must refuse");
    let Error::Checkpoint(error) = error else {
        panic!("a typed refusal, not raw I/O");
    };
    assert_eq!(error.code, "prove/target-inside-store");
    assert!(error.message.ends_with("that is inside the store itself"));
    assert!(
        !store_copy.join("scratch").exists(),
        "nothing was written into the store"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_temporary_scratch_goes_unless_kept() {
    let corpus = corpus_dir();
    let work = tempdir("temporary-scratch");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);

    // Default: minted under the OS temp dir and removed after the run.
    let result = prove_checkpoint(&store, None, None, false, None, || 0.0).expect("prove");
    assert_eq!(field(&result, "temporary"), Some(&JsonValue::Bool(true)));
    let target = field(&result, "target")
        .and_then(JsonValue::as_str)
        .expect("target")
        .to_string();
    assert!(
        !Path::new(&target).exists(),
        "a temporary scratch is removed after the run"
    );

    // --keep: the scratch stays, and it is a clean copy of the checkpoint.
    let result = prove_checkpoint(&store, None, None, true, None, || 0.0).expect("prove");
    assert_eq!(field(&result, "kept"), Some(&JsonValue::Bool(true)));
    let target = field(&result, "target")
        .and_then(JsonValue::as_str)
        .expect("target")
        .to_string();
    let _kept = checkpoint_testdir::TestDir::adopt(&target);
    assert!(Path::new(&target).is_dir(), "--keep keeps the scratch");

    let _ = std::fs::remove_dir_all(&work);
}

#[cfg(unix)]
#[test]
fn prove_temporary_scratch_is_created_with_mode_0700() {
    use std::os::unix::fs::PermissionsExt;

    let corpus = corpus_dir();
    let work = tempdir("temporary-scratch-mode");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);

    let first = prove_checkpoint(&store, None, None, true, None, || 0.0).expect("prove 1");
    let first_target = field(&first, "target")
        .and_then(JsonValue::as_str)
        .expect("target 1")
        .to_string();
    let first_mode = std::fs::symlink_metadata(&first_target)
        .expect("stat 1")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        first_mode, 0o700,
        "temporary prove scratch must be owner-only (0700), got {first_mode:#o}"
    );

    let second = prove_checkpoint(&store, None, None, true, None, || 0.0).expect("prove 2");
    let second_target = field(&second, "target")
        .and_then(JsonValue::as_str)
        .expect("target 2")
        .to_string();
    assert_ne!(
        first_target, second_target,
        "each temporary scratch must be freshly and uniquely created"
    );
    let second_mode = std::fs::symlink_metadata(&second_target)
        .expect("stat 2")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(second_mode, 0o700);

    let _ = std::fs::remove_dir_all(&first_target);
    let _ = std::fs::remove_dir_all(&second_target);
    let _ = std::fs::remove_dir_all(&work);
}

/// The first manifest file path of a fixture store (for sabotage).
fn first_file_path(store: &StoreReader) -> String {
    let head = store.heads.read("main").expect("head");
    let id = field(&head, "checkpoint_id")
        .and_then(JsonValue::as_str)
        .expect("checkpoint_id")
        .to_string();
    let record = store
        .records
        .read(&RecordId::new(&id).expect("record id"))
        .expect("record");
    let payload =
        read_manifest(&store.blobs, &store.registry, &record, FILES_LANE).expect("files manifest");
    field(&payload, "entries")
        .and_then(JsonValue::as_array)
        .expect("entries")
        .iter()
        .filter(|entry| field(entry, "kind").and_then(JsonValue::as_str) == Some("file"))
        .filter_map(|entry| field(entry, "path").and_then(JsonValue::as_str))
        .next()
        .expect("a file entry")
        .to_string()
}

#[test]
fn prove_sabotage_deleted_file_is_not_proved() {
    let corpus = corpus_dir();
    let work = tempdir("sabotage-delete");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);
    let path = first_file_path(&store);
    let into = work.join("into");

    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&|scratch: &Path| {
            std::fs::remove_file(scratch.join(&path)).expect("sabotage delete");
        }),
    )
    .expect("sabotage is a verdict, never a crash");
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(NOT_PROVED)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(
        findings.iter().any(|finding| {
            field(finding, "state").and_then(JsonValue::as_str) == Some("missing")
                && field(finding, "detail").and_then(JsonValue::as_str)
                    == Some("the restore did not produce this file")
        }),
        "the deleted file is the missing row: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

// POSIX-only: manufactures EACCES via mode 0o000 permission bits.
#[cfg(unix)]
#[test]
fn prove_sabotage_unreadable_file_is_cannot_tell() {
    let corpus = corpus_dir();
    let work = tempdir("sabotage-chmod");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);
    let path = first_file_path(&store);
    let into = work.join("into");

    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&|scratch: &Path| {
            use std::os::unix::fs::PermissionsExt;
            let file = scratch.join(&path);
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))
                .expect("sabotage chmod");
        }),
    )
    .expect("sabotage is a verdict, never a crash");
    // Root reads straight through a 000 file; then this environment cannot
    // express the sabotage and the test says so rather than passing vacuously.
    if field(&result, "state").and_then(JsonValue::as_str) == Some(PROVED) {
        eprintln!(
            "SKIP-LOUD: running with a uid that ignores file modes; cannot-tell row not exercised"
        );
        let _ = std::fs::remove_dir_all(&work);
        return;
    }
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(PROVE_CANNOT_TELL)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(
        findings.iter().any(|finding| {
            field(finding, "state").and_then(JsonValue::as_str) == Some("cannot-tell")
                && field(finding, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d == "EACCES reading the restored file")
        }),
        "the unreadable file is the cannot-tell row: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_sabotage_directory_at_a_files_path_is_cannot_tell_eisdir() {
    let corpus = corpus_dir();
    let work = tempdir("sabotage-dir");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);
    let path = first_file_path(&store);
    let into = work.join("into");

    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&|scratch: &Path| {
            let file = scratch.join(&path);
            std::fs::remove_file(&file).expect("sabotage delete");
            std::fs::create_dir(&file).expect("sabotage mkdir");
        }),
    )
    .expect("sabotage is a verdict, never a crash");
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(PROVE_CANNOT_TELL)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(
        findings.iter().any(|finding| {
            field(finding, "state").and_then(JsonValue::as_str) == Some("cannot-tell")
                && field(finding, "detail").and_then(JsonValue::as_str)
                    == Some("EISDIR reading the restored file")
        }),
        "the planted directory is the EISDIR row: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A scratch removal that FAILS must be said out loud: the proof's verdict
/// is untouched, but the result names the leftover copy of the project and
/// the text receipt warns about it. (Seam: the removal itself is injected;
/// forcing a real EACCES would make the test depend on not running as root.)
#[test]
fn prove_reports_a_failed_scratch_cleanup_without_changing_the_verdict() {
    use checkpoint_integrity::prove::{
        prove_checkpoint_with_cleanup_for_testing, render_prove, PROVED,
    };

    let corpus = corpus_dir();
    let work = tempdir("cleanup-failed");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);

    let refuse_cleanup = |_: &Path| -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "simulated: directory is busy",
        ))
    };
    let result = prove_checkpoint_with_cleanup_for_testing(
        &store,
        None,
        None,
        false,
        None,
        || 0.0,
        &refuse_cleanup,
    )
    .expect("a cleanup failure never turns a proof into a refusal");
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(PROVED),
        "the proof's own verdict is unchanged"
    );
    let target = field(&result, "target")
        .and_then(JsonValue::as_str)
        .expect("target")
        .to_string();
    let failed = field(&result, "cleanup_failed")
        .and_then(JsonValue::as_object)
        .expect("cleanup_failed is reported");
    assert_eq!(
        failed.get("path").and_then(JsonValue::as_str),
        Some(target.as_str())
    );
    assert!(failed
        .get("error")
        .and_then(JsonValue::as_str)
        .is_some_and(|e| e.contains("directory is busy")));
    assert!(
        Path::new(&target).is_dir(),
        "the injected failure really left the scratch behind"
    );
    let text = render_prove(&result).join("\n");
    assert!(
        text.contains("WARNING") && text.contains(&target),
        "text output warns and names the leftover path:\n{text}"
    );

    // A clean removal reports nothing (the happy-path result is unchanged).
    let result = prove_checkpoint(&store, None, None, false, None, || 0.0).expect("prove");
    assert!(field(&result, "cleanup_failed").is_none());
    assert!(!render_prove(&result).join("\n").contains("WARNING"));

    let _ = std::fs::remove_dir_all(&target);
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_reports_failed_scratch_cleanup_when_rehearsal_fails() {
    use checkpoint_integrity::prove::prove_checkpoint_with_cleanup_for_testing;

    let corpus = corpus_dir();
    let work = tempdir("cleanup-failed-on-error");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("missing-object"), &store_copy);
    let store = StoreReader::new(&store_copy);

    let refuse_cleanup = |_: &Path| -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "simulated: busy during failure cleanup",
        ))
    };
    let err = prove_checkpoint_with_cleanup_for_testing(
        &store,
        None,
        None,
        false,
        None,
        || 0.0,
        &refuse_cleanup,
    )
    .expect_err("missing object must fail prove");
    let Error::Checkpoint(refused) = err else {
        panic!("expected Checkpoint refusal carrying cleanup_failed");
    };
    assert_eq!(refused.code, "prove/restore-refused");
    let failed = refused
        .detail
        .get("cleanup_failed")
        .and_then(JsonValue::as_object)
        .expect("cleanup_failed must be attached to refusal");
    let target = failed
        .get("path")
        .and_then(JsonValue::as_str)
        .expect("cleanup_failed.path")
        .to_string();
    assert!(
        failed
            .get("error")
            .and_then(JsonValue::as_str)
            .is_some_and(|e| e.contains("busy during failure cleanup")),
        "{failed:?}"
    );
    assert!(
        refused.message.contains(&target) && refused.message.contains("could not be removed"),
        "{}",
        refused.message
    );
    let _ = std::fs::remove_dir_all(&target);
    let _ = std::fs::remove_dir_all(&work);
}

/// Every loose content object of the store's main head, excluding the FILES
/// manifest (the rehearsal must reach the restore before it fails).
#[cfg(unix)]
fn content_objects(store_root: &Path, store: &StoreReader) -> Vec<std::path::PathBuf> {
    let head = store.heads.read("main").expect("head");
    let id = field(&head, "checkpoint_id")
        .and_then(JsonValue::as_str)
        .expect("checkpoint_id")
        .to_string();
    let record = store
        .records
        .read(&RecordId::new(&id).expect("record id"))
        .expect("record");
    let manifest = record
        .value()
        .get("lanes")
        .and_then(|lanes| field(lanes, "files"))
        .and_then(|files| field(files, "manifest_hash"))
        .and_then(JsonValue::as_str)
        .expect("files manifest_hash")
        .to_string();
    let objects = store_root.join("objects");
    let mut found = Vec::new();
    for shard in std::fs::read_dir(&objects).expect("objects") {
        let shard = shard.expect("shard").path();
        if shard.file_name().is_some_and(|n| n.len() != 2) {
            continue;
        }
        for entry in std::fs::read_dir(&shard).expect("shard dir") {
            let path = entry.expect("object").path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name.len() == 64 && name != manifest {
                found.push(path);
            }
        }
    }
    assert!(!found.is_empty(), "a content object");
    found
}

/// H126: an object the restore cannot READ (EACCES) is the same fact verify
/// calls cannot-tell, so prove answers cannot-tell — a typed
/// `prove/restore-cannot-tell` carrying the cause whole — never the
/// `prove/restore-refused` (not proved, exit 1) that corrupt or missing
/// bytes earn.
#[cfg(unix)]
#[test]
fn an_object_the_restore_cannot_read_is_cannot_tell_not_refused() {
    use std::os::unix::fs::PermissionsExt;
    let corpus = corpus_dir();
    let work = tempdir("unreadable-object");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);
    let objects = content_objects(&store_copy, &store);
    for object in &objects {
        std::fs::set_permissions(object, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    }
    // Root reads straight through a 000 file; say so rather than pass.
    if std::fs::read(&objects[0]).is_ok() {
        eprintln!("SKIP-LOUD: running with a uid that ignores file modes; EACCES not exercised");
        let _ = std::fs::remove_dir_all(&work);
        return;
    }
    let into = work.join("into");

    let error =
        prove_checkpoint(&store, None, Some(&into), false, None, || 0.0).expect_err("refuses");
    let Error::Checkpoint(error) = error else {
        panic!("a typed refusal, not raw I/O");
    };
    for object in &objects {
        std::fs::set_permissions(object, std::fs::Permissions::from_mode(0o644))
            .expect("chmod back");
    }
    assert_eq!(error.code, "prove/restore-cannot-tell", "{error:?}");
    let cause = error
        .detail
        .get("cause")
        .and_then(JsonValue::as_object)
        .expect("cause");
    assert_eq!(
        cause.get("code").and_then(JsonValue::as_str),
        Some("cas/object-unreadable")
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// H126 follow-up: the materializer stops at its first failure (and the file
/// pool is parallel), so "damage outranks cannot-tell" over only the
/// ATTEMPTED entries made the answer depend on which object failed first.
/// One unreadable object plus one missing object is damage — not proved,
/// `prove/restore-refused` naming the missing one — whichever comes first in
/// the plan, every time.
#[cfg(unix)]
#[test]
fn a_missing_object_outranks_an_unreadable_one_in_any_order() {
    use std::os::unix::fs::PermissionsExt;
    let corpus = corpus_dir();
    let pairs = [(0, 1), (1, 0), (0, 2), (2, 0), (1, 2), (2, 1)];
    for (unreadable, missing) in pairs {
        for attempt in 0..3 {
            let work = tempdir(&format!("damage-outranks-{unreadable}{missing}-{attempt}"));
            let store_copy = work.join("store");
            copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
            let store = StoreReader::new(&store_copy);
            let mut objects = content_objects(&store_copy, &store);
            objects.sort();
            assert!(objects.len() >= 3, "three content objects: {objects:?}");
            std::fs::set_permissions(&objects[unreadable], std::fs::Permissions::from_mode(0o000))
                .expect("chmod");
            if std::fs::read(&objects[unreadable]).is_ok() {
                eprintln!(
                    "SKIP-LOUD: running with a uid that ignores file modes; EACCES not exercised"
                );
                let _ = std::fs::remove_dir_all(&work);
                return;
            }
            std::fs::remove_file(&objects[missing]).expect("remove");
            let missing_hash = objects[missing]
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();

            let outcome =
                prove_checkpoint(&store, None, Some(&work.join("into")), false, None, || 0.0);
            std::fs::set_permissions(&objects[unreadable], std::fs::Permissions::from_mode(0o644))
                .expect("chmod back");
            let Err(Error::Checkpoint(error)) = outcome else {
                panic!("a typed refusal: {outcome:?}");
            };
            let case = format!("unreadable {unreadable}, missing {missing}, attempt {attempt}");
            assert_eq!(error.code, "prove/restore-refused", "{case}: {error:?}");
            let cause = error
                .detail
                .get("cause")
                .and_then(JsonValue::as_object)
                .expect("cause");
            assert_eq!(
                cause.get("code").and_then(JsonValue::as_str),
                Some("cas/missing-object"),
                "{case}"
            );
            assert!(
                checkpoint_format::stringify_json(&JsonValue::Object(cause.clone()))
                    .unwrap()
                    .contains(&missing_hash),
                "{case}: the cause names the missing object: {cause:?}"
            );
            let _ = std::fs::remove_dir_all(&work);
        }
    }
}

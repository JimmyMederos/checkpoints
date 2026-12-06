//! Issue #62: `.ckptignore` matching must cross line terminators (`\n`, `\r`,
//! U+2028, U+2029) in file and directory names so capture pruning and restore
//! planning always agree.

#[cfg(target_os = "linux")]
use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::path::Path;

#[cfg(target_os = "linux")]
use checkpoint_cas::BlobReader;
#[cfg(target_os = "linux")]
use checkpoint_format::{layout, JsonValue, RecordId};
#[cfg(target_os = "linux")]
use checkpoint_history::heads::HeadStoreReader;
#[cfg(target_os = "linux")]
use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
#[cfg(target_os = "linux")]
use checkpoint_history::records::RecordStoreReader;

#[cfg(target_os = "linux")]
use super::support::{json, run, TempDir};

#[cfg(target_os = "linux")]
fn write_rel(root: &Path, rel: &str, bytes: &[u8]) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(full, bytes).unwrap();
}

#[cfg(target_os = "linux")]
fn head_manifest_paths(store_root: &Path, head: &str) -> BTreeSet<String> {
    let paths = layout(store_root);
    let heads = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    let head_doc = heads.read(head).unwrap();
    let id = head_doc
        .as_object()
        .and_then(|o| o.get("checkpoint_id"))
        .and_then(JsonValue::as_str)
        .expect("head checkpoint_id");
    let record = RecordStoreReader::new(&paths.records_dir)
        .read(&RecordId::new(id).unwrap())
        .unwrap();
    let payload = read_manifest(
        &BlobReader::new(&paths),
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .unwrap();
    payload
        .as_object()
        .and_then(|o| o.get("entries"))
        .and_then(JsonValue::as_array)
        .expect("manifest entries")
        .iter()
        .map(|row| {
            row.as_object()
                .and_then(|o| o.get("path"))
                .and_then(JsonValue::as_str)
                .expect("entry path")
                .to_string()
        })
        .collect()
}

/// Case 1 (issue #62): `.ckptignore` names `secret` and the tree holds files
/// with line terminators beneath `secret/` (including `secret/a\nb`). `save`
/// prunes `secret/`, `restore-files --dry-run` plans no delete beneath it, and
/// `restore-files --yes` completes without wedging the store.
#[cfg(target_os = "linux")]
#[test]
fn restore_files_protects_ignored_descendants_with_line_terminators() {
    let temp = TempDir::new("ignore-term-restore");
    let work = temp.0.join("work");
    let store = temp.0.join(".checkpoints");
    let ignored_files = [
        ("secret/plain", b"plain secret\n".as_slice()),
        ("secret/a\nb", b"newline secret\n".as_slice()),
        ("secret/r\rc", b"cr secret\n".as_slice()),
        ("secret/u\u{2028}v", b"ls secret\n".as_slice()),
        ("secret/p\u{2029}q", b"ps secret\n".as_slice()),
    ];

    write_rel(&work, ".ckptignore", b"secret\n");
    write_rel(&work, "keep.txt", b"original\n");
    for (rel, bytes) in ignored_files {
        write_rel(&work, rel, bytes);
    }

    let init = run(&temp.0, &["init", "--project", "ignore-term-1"]);
    assert_eq!(init.code, 0, "{}", init.stderr);

    let saved = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(saved.code, 0, "{}{}", saved.stdout, saved.stderr);
    assert_eq!(
        head_manifest_paths(&store, "main"),
        BTreeSet::from([".ckptignore".to_string(), "keep.txt".to_string()]),
        "save must prune secret/ and capture none of its descendants"
    );

    // Edit a tracked file so restore-files performs real work.
    write_rel(&work, "keep.txt", b"edited\n");

    let dry_text = run(
        &temp.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
            "--dry-run",
        ],
    );
    assert_eq!(dry_text.code, 0, "{}{}", dry_text.stdout, dry_text.stderr);
    assert!(
        !dry_text.stdout.contains("UNUSUAL") && !dry_text.stdout.contains("secret/"),
        "dry run must not plan a delete under ignored secret/:\n{}",
        dry_text.stdout
    );

    let dry_json = run(
        &temp.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(dry_json.code, 0, "{}{}", dry_json.stdout, dry_json.stderr);
    let doc = json(&dry_json);
    let announcement = doc
        .as_object()
        .and_then(|o| o.get("announcement"))
        .and_then(JsonValue::as_object)
        .expect("announcement");
    assert_eq!(
        announcement.get("count").and_then(JsonValue::as_int),
        Some(0),
        "dry-run JSON must plan zero deletes: {}",
        dry_json.stdout
    );
    assert!(
        announcement
            .get("targets")
            .and_then(JsonValue::as_array)
            .is_some_and(|rows| rows.is_empty()),
        "dry-run JSON must list zero delete targets: {}",
        dry_json.stdout
    );

    let restored = run(
        &temp.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
            "--yes",
        ],
    );
    assert_eq!(restored.code, 0, "{}{}", restored.stdout, restored.stderr);
    assert_eq!(std::fs::read(work.join("keep.txt")).unwrap(), b"original\n");
    for (rel, bytes) in ignored_files {
        assert_eq!(
            std::fs::read(work.join(rel)).unwrap(),
            bytes,
            "ignored file {rel:?} must survive restore untouched"
        );
    }

    // No interrupted restore record remains; subsequent saves work normally.
    let save_after = run(
        &temp.0,
        &[
            "save",
            "--allow-unchanged",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
        ],
    );
    assert_eq!(
        save_after.code, 0,
        "store must not be stuck after restore:\n{}{}",
        save_after.stdout, save_after.stderr
    );
}

/// Case 2 (issue #62): unanchored and globstar `.ckptignore` patterns (`*.key`,
/// `.env`, `secretname`, `**/nested_secret`) must exclude matching files inside
/// directories whose names contain line terminators (`\n`, `\r`, U+2028, U+2029).
#[cfg(target_os = "linux")]
#[test]
fn save_excludes_ignored_files_inside_directories_with_line_terminators() {
    let temp = TempDir::new("ignore-term-save");
    let work = temp.0.join("work");
    let store = temp.0.join(".checkpoints");

    write_rel(
        &work,
        ".ckptignore",
        b"*.key\n.env\nsecretname\n**/nested_secret\n",
    );
    write_rel(&work, "keep.txt", b"keep\n");
    write_rel(&work, "top.key", b"top key\n");
    write_rel(&work, "d\nx/app.key", b"key in nl dir\n");
    write_rel(&work, "d\nx/.env", b"env in nl dir\n");
    write_rel(&work, "d\nx/secretname", b"secret in nl dir\n");
    write_rel(&work, "d\nx/nested_secret/leaf", b"nested secret\n");
    write_rel(&work, "d\nx/keep.txt", b"kept in nl dir\n");
    write_rel(&work, "d\rx/app.key", b"key in cr dir\n");
    write_rel(&work, "d\u{2028}x/.env", b"env in ls dir\n");
    write_rel(&work, "d\u{2029}x/secretname", b"secret in ps dir\n");

    let init = run(&temp.0, &["init", "--project", "ignore-term-2"]);
    assert_eq!(init.code, 0, "{}", init.stderr);

    let saved = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(saved.code, 0, "{}{}", saved.stdout, saved.stderr);

    let manifest = head_manifest_paths(&store, "main");
    let expected = BTreeSet::from([
        ".ckptignore".to_string(),
        "d\nx/keep.txt".to_string(),
        "keep.txt".to_string(),
    ]);
    assert_eq!(
        manifest, expected,
        "ignored files under directories with line terminators must not enter the manifest"
    );

    // Restore dry-run agrees with capture: none of the ignored files are
    // planned as deletes.
    let dry = run(
        &temp.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
    let doc = json(&dry);
    let count = doc
        .as_object()
        .and_then(|o| o.get("announcement"))
        .and_then(JsonValue::as_object)
        .and_then(|a| a.get("count"))
        .and_then(JsonValue::as_int);
    assert_eq!(
        count,
        Some(0),
        "dry run must plan zero deletes: {}",
        dry.stdout
    );
}

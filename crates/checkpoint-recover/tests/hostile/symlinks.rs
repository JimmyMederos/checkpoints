use std::os::unix::fs::symlink;


use super::common::{put_manifest, put_record, record_json, TempDir};
use super::support::{
    assert_never_served, build_store, run_bin, sentinel_record_json, store_args,
    ID,
};

// ---------------------------------------------------------------------------
// Symlinks in the store-side path: typed refusal, never followed.
// ---------------------------------------------------------------------------

#[test]
fn symlinked_records_dir_is_refused_and_never_followed() {
    let dir = TempDir::new("records-dir-link");
    let store = dir.path().join(".checkpoints");
    std::fs::create_dir_all(&store).unwrap();
    // The only records tree lives OUTSIDE the store.
    let outside = TempDir::new("records-dir-sentinel");
    let sentinel_id = "c".repeat(64);
    put_record(outside.path(), &sentinel_id, &sentinel_record_json());
    symlink(outside.path().join("records"), store.join("records")).unwrap();

    let args = store_args(&store);
    let args: Vec<&str> = args.iter().map(String::as_str).chain(["--list"]).collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "", "a followed link would list the sentinel record");
    assert!(
        stderr.contains("fs/type-mismatch"),
        "typed refusal expected: {stderr}"
    );
    assert_never_served(&stdout, &stderr);
}

#[test]
fn symlinked_record_shard_is_refused_and_never_followed() {
    let dir = TempDir::new("record-shard-link");
    let store = dir.path().join(".checkpoints");
    // One honest record, plus a symlinked shard whose only content is the
    // outside sentinel record.
    let manifest = put_manifest(&store, "[]");
    put_record(&store, ID, &record_json(&manifest));
    let outside = TempDir::new("record-shard-sentinel");
    let sentinel_id = "e".repeat(64);
    put_record(outside.path(), &sentinel_id, &sentinel_record_json());
    symlink(
        outside.path().join("records").join("ee"),
        store.join("records").join("ee"),
    )
    .unwrap();

    let args = store_args(&store);
    let args: Vec<&str> = args.iter().map(String::as_str).chain(["--list"]).collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("fs/type-mismatch"),
        "typed refusal expected: {stderr}"
    );
    assert_never_served(&stdout, &stderr);
}

#[test]
fn symlinked_record_file_is_refused_and_never_followed() {
    let dir = TempDir::new("record-file-link");
    let store = dir.path().join(".checkpoints");
    // The record NAME sits in the store; its bytes live only outside.
    let outside = TempDir::new("record-file-sentinel");
    let sentinel_record = outside.path().join("record.json");
    std::fs::write(&sentinel_record, sentinel_record_json()).unwrap();
    let record_path = store.join("records").join("aa").join(format!("{ID}.json"));
    std::fs::create_dir_all(record_path.parent().unwrap()).unwrap();
    symlink(&sentinel_record, &record_path).unwrap();

    let args = store_args(&store);
    let args: Vec<&str> = args.iter().map(String::as_str).chain(["--list"]).collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("fs/type-mismatch"),
        "typed refusal expected: {stderr}"
    );
    assert_never_served(&stdout, &stderr);
}

#[test]
fn symlinked_objects_dir_is_refused_and_never_followed() {
    let (dir, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    // Move the WHOLE objects tree outside the store and link it back: a
    // following implementation would recover cleanly from bytes it no
    // longer owns.
    let moved = dir.path().join("objects-elsewhere");
    std::fs::rename(store.join("objects"), &moved).unwrap();
    symlink(&moved, store.join("objects")).unwrap();

    let out = dir.path().join("rebuilt");
    let args = store_args(&store);
    let out_s = out.display().to_string();
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", ID, "--out", &out_s])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    // The manifest read propagates: no receipt, no recovered files.
    assert_eq!(stdout, "", "a followed link would print a receipt");
    assert!(
        stderr.contains("fs/type-mismatch"),
        "typed refusal expected: {stderr}"
    );
    assert!(
        !out.join("readme.md").exists(),
        "bytes living only outside the store were served"
    );
}

#[test]
fn symlinked_object_shard_is_refused_and_never_followed() {
    let (dir, manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    // Move the manifest's shard outside; link it back.
    let shard = &manifest[..2];
    let moved = dir.path().join("shard-elsewhere");
    std::fs::rename(store.join("objects").join(shard), &moved).unwrap();
    symlink(&moved, store.join("objects").join(shard)).unwrap();

    let out = dir.path().join("rebuilt");
    let args = store_args(&store);
    let out_s = out.display().to_string();
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", ID, "--out", &out_s])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("fs/type-mismatch"),
        "typed refusal expected: {stderr}"
    );
    assert!(!out.join("readme.md").exists());
}

#[test]
fn symlinked_manifest_blob_is_refused_and_never_followed() {
    let (dir, manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    // The manifest NAME stays; its bytes live only outside.
    let blob = store.join("objects").join(&manifest[..2]).join(&manifest);
    let moved = dir.path().join("manifest-elsewhere");
    std::fs::rename(&blob, &moved).unwrap();
    symlink(&moved, &blob).unwrap();

    let out = dir.path().join("rebuilt");
    let args = store_args(&store);
    let out_s = out.display().to_string();
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", ID, "--out", &out_s])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("fs/type-mismatch"),
        "typed refusal expected: {stderr}"
    );
    assert!(!out.join("readme.md").exists());
}

#[test]
fn symlinked_content_blob_is_counted_typed_and_never_followed() {
    let (dir, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    // readme.md's content bytes live only outside the store.
    let readme_hash = checkpoint_format::sha256_hex(b"top level\n");
    let blob = store
        .join("objects")
        .join(&readme_hash[..2])
        .join(&readme_hash);
    let moved = dir.path().join("content-elsewhere");
    std::fs::rename(&blob, &moved).unwrap();
    symlink(&moved, &blob).unwrap();

    let out = dir.path().join("rebuilt");
    let args = store_args(&store);
    let out_s = out.display().to_string();
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", ID, "--out", &out_s])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    // Per-entry failure isolation: the typed refusal is COUNTED, the healthy
    // entry still comes back.
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.contains("\"corrupt\": 1"), "{stdout}");
    assert!(stdout.contains("fs/type-mismatch"), "{stdout}");
    assert!(
        !out.join("readme.md").exists(),
        "content living only outside the store was written"
    );
    assert_eq!(
        std::fs::read(out.join("src/nested/deep.txt")).unwrap(),
        b"deep content\n"
    );
}

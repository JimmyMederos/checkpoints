use std::os::unix::fs::symlink;

use checkpoint_format::JsonObject;

use super::common::{mint_record, mint_record_with_prefix, put_manifest, put_record, TempDir};
use super::support::{
    assert_never_served, build_store, run_bin, sentinel_valid_record, store_args, SENTINEL,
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
    let (sentinel_id, sentinel_json) = sentinel_valid_record();
    put_record(outside.path(), &sentinel_id, &sentinel_json);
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

    // Direct --ref also refuses the symlinked records/ directory.
    let args = store_args(&store);
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", &sentinel_id])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("fs/type-mismatch"), "{stderr}");
    assert_never_served(&stdout, &stderr);
}

#[test]
fn symlinked_record_shard_is_refused_and_never_followed() {
    let dir = TempDir::new("record-shard-link");
    let store = dir.path().join(".checkpoints");
    // One honest record, plus a symlinked shard whose only content is the
    // outside sentinel record.
    let manifest = put_manifest(&store, "[]");
    let honest_id = mint_record(&store, &manifest);
    let outside = TempDir::new("record-shard-sentinel");
    let sentinel_shard = if &honest_id[..2] == "ee" { "ff" } else { "ee" };
    let (sentinel_id, _) = mint_record_with_prefix(
        outside.path(),
        sentinel_shard,
        SENTINEL,
        JsonObject::new(),
        Some("9999"),
        0,
    );
    symlink(
        outside.path().join("records").join(sentinel_shard),
        store.join("records").join(sentinel_shard),
    )
    .unwrap();

    // --list refuses the symlinked shard (exit 1, fs/type-mismatch on stderr),
    // never follows it, and still lists the honest record on stdout.
    let args = store_args(&store);
    let args: Vec<&str> = args.iter().map(String::as_str).chain(["--list"]).collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.contains(&honest_id[..12]), "{stdout}");
    assert!(!stdout.contains(&sentinel_id[..12]), "{stdout}");
    assert!(
        stderr.contains("fs/type-mismatch"),
        "typed refusal expected: {stderr}"
    );
    assert_never_served(&stdout, &stderr);

    // Direct --ref to the sentinel inside the symlinked shard refuses typed.
    let args = store_args(&store);
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", &sentinel_id])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("fs/type-mismatch"), "{stderr}");
    assert_never_served(&stdout, &stderr);

    // Direct --ref to the honest record succeeds without touching the symlinked shard.
    let args = store_args(&store);
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", &honest_id])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    assert_never_served(&stdout, &stderr);
}

#[test]
fn symlinked_other_shard_refuses_full_id_fallback_and_never_follows() {
    let dir = TempDir::new("fallback-other-shard-link");
    let store = dir.path().join(".checkpoints");
    let manifest = put_manifest(&store, "[]");
    let honest_id = mint_record(&store, &manifest);

    // Mint a valid sentinel record living ONLY outside the store, and link it
    // under a DIFFERENT 2-hex shard so `--ref <sentinel_id>` misses its
    // canonical shard and enters the full-id other-shard fallback.
    let outside = TempDir::new("fallback-other-shard-sentinel");
    let (sentinel_id, sentinel_json) = sentinel_valid_record();
    let other_shard = ["00", "01", "02"]
        .into_iter()
        .find(|s| *s != &sentinel_id[..2] && *s != &honest_id[..2])
        .unwrap();
    let outside_shard = outside.path().join("outside-shard");
    std::fs::create_dir_all(&outside_shard).unwrap();
    std::fs::write(
        outside_shard.join(format!("{sentinel_id}.json")),
        &sentinel_json,
    )
    .unwrap();
    symlink(&outside_shard, store.join("records").join(other_shard)).unwrap();

    // Case 1: canonical shard absent -> full-id fallback hits symlinked other
    // shard, refuses fs/type-mismatch, and never follows the link.
    let args = store_args(&store);
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", &sentinel_id])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("fs/type-mismatch"),
        "fallback must refuse symlinked other shard typed: {stderr}"
    );
    assert_never_served(&stdout, &stderr);

    // Case 2: damaged canonical copy -> D3 fallback hits symlinked other shard,
    // refuses naming BOTH the damaged direct copy and the symlink (N4), and
    // never follows the link.
    put_record(&store, &sentinel_id, r#"{"schema_version":"1.0""#);
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("fs/type-mismatch") && stderr.contains("json/malformed"),
        "D3 fallback refusal must mention both damaged record and symlink: {stderr}"
    );
    assert_never_served(&stdout, &stderr);

    // Case 3: a symlinked non-2-hex directory (e.g. `records/backup`) must also
    // refuse fs/type-mismatch on --ref (full and prefix) and --list, never followed.
    std::fs::remove_file(store.join("records").join(other_shard)).unwrap();
    std::fs::remove_file(
        store
            .join("records")
            .join(&sentinel_id[..2])
            .join(format!("{sentinel_id}.json")),
    )
    .unwrap();
    symlink(&outside_shard, store.join("records/backup")).unwrap();
    for extra in [
        vec!["--ref", sentinel_id.as_str()],
        vec!["--ref", &sentinel_id[..4]],
        vec!["--list"],
    ] {
        let base = store_args(&store);
        let argv: Vec<&str> = base.iter().map(String::as_str).chain(extra).collect();
        let (code, stdout, stderr) = run_bin(&argv, dir.path(), &[]);
        assert_eq!(code, 1, "argv {argv:?}: stdout: {stdout} stderr: {stderr}");
        assert!(
            stderr.contains("fs/type-mismatch"),
            "symlinked non-2-hex dir must refuse typed: {stderr}"
        );
        assert_never_served(&stdout, &stderr);
    }

    // Direct --ref to the honest record still hits the fast path without
    // touching the symlinked directory.
    let args = store_args(&store);
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", &honest_id])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    assert_never_served(&stdout, &stderr);
}

#[test]
fn symlinked_record_file_is_refused_and_never_followed() {
    let dir = TempDir::new("record-file-link");
    let store = dir.path().join(".checkpoints");
    // The record NAME sits in the store; its bytes live only outside.
    let outside = TempDir::new("record-file-sentinel");
    let (sentinel_id, sentinel_json) = sentinel_valid_record();
    let sentinel_record = outside.path().join("record.json");
    std::fs::write(&sentinel_record, sentinel_json).unwrap();
    let record_path = store
        .join("records")
        .join(&sentinel_id[..2])
        .join(format!("{sentinel_id}.json"));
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

    // Direct --ref to the symlinked record file refuses typed too.
    let args = store_args(&store);
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", &sentinel_id])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("fs/type-mismatch"), "{stderr}");
    assert_never_served(&stdout, &stderr);
}

#[test]
fn symlinked_objects_dir_is_refused_and_never_followed() {
    let (dir, id, _manifest) = build_store();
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
        .chain(["--ref", &id, "--out", &out_s])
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
    let (dir, id, manifest) = build_store();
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
        .chain(["--ref", &id, "--out", &out_s])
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
    let (dir, id, manifest) = build_store();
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
        .chain(["--ref", &id, "--out", &out_s])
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
    let (dir, id, _manifest) = build_store();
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
        .chain(["--ref", &id, "--out", &out_s])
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

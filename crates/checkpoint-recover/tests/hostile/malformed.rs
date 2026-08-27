

use super::common::{put_blob, put_manifest, put_record, record_json, TempDir};
use super::support::{
    assert_never_served, run_bin, sentinel_record_json, store_args,
    ID, SENTINEL,
};

// ---------------------------------------------------------------------------
// Malformed content addresses: typed refusal BEFORE path construction.
// ---------------------------------------------------------------------------

#[test]
fn malformed_record_ids_are_refused_before_path_construction() {
    for bad_id in [
        "z".repeat(64),   // wrong charset
        "A".repeat(64),   // uppercase
        "ab".to_string(), // wrong length
        "..".to_string(), // traversal spelling
    ] {
        let dir = TempDir::new("bad-record-id");
        let store = dir.path().join(".checkpoints");
        let path = store
            .join("records")
            .join("aa")
            .join(format!("{bad_id}.json"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, sentinel_record_json()).unwrap();

        let args = store_args(&store);
        let args: Vec<&str> = args.iter().map(String::as_str).chain(["--list"]).collect();
        let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
        assert_eq!(code, 1, "id {bad_id:?}: stdout: {stdout}");
        assert_eq!(stdout, "");
        assert!(
            stderr.contains("recover/bad-content-address"),
            "id {bad_id:?}: typed refusal expected: {stderr}"
        );
        assert_never_served(&stdout, &stderr);
    }
}

#[test]
fn malformed_manifest_hash_is_refused_before_path_construction() {
    let dir = TempDir::new("bad-manifest-hash");
    let store = dir.path().join(".checkpoints");
    // A traversal-shaped "hash" whose target exists OUTSIDE the store: if a
    // path were ever built from it, the sentinel bytes would be read.
    let secret = dir.path().join("secret.txt");
    std::fs::write(&secret, SENTINEL).unwrap();
    put_record(
        &store,
        ID,
        "{\"ts\":\"2026-08-21T02:00:01.000Z\",\"lanes\":{\"files\":{\"codec_version\":1,\"manifest_hash\":\"../../secret.txt\"}},\"short_serial\":\"0042\"}",
    );
    let args = store_args(&store);
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", ID])
        .collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("recover/bad-content-address"),
        "typed refusal expected: {stderr}"
    );
    assert_never_served(&stdout, &stderr);
}

#[test]
fn malformed_entry_hash_is_counted_typed() {
    let dir = TempDir::new("bad-entry-hash");
    let store = dir.path().join(".checkpoints");
    let good = put_blob(&store, b"deep content\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"evil.bin\",\"kind\":\"file\",\"size\":6,\"hash\":\"a/b/c\"}},{{\"path\":\"deep.txt\",\"kind\":\"file\",\"size\":13,\"hash\":\"{good}\"}}]"
        ),
    );
    put_record(&store, ID, &record_json(&manifest));
    let out = dir.path().join("rebuilt");
    let args = store_args(&store);
    let out_s = out.display().to_string();
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--ref", ID, "--out", &out_s])
        .collect();
    let (code, stdout, _stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "{stdout}");
    assert!(stdout.contains("\"corrupt\": 1"), "{stdout}");
    assert!(stdout.contains("recover/bad-content-address"), "{stdout}");
    assert!(stdout.contains("\"path\": \"evil.bin\""), "{stdout}");
    assert!(!out.join("evil.bin").exists());
    assert_eq!(
        std::fs::read(out.join("deep.txt")).unwrap(),
        b"deep content\n"
    );
}

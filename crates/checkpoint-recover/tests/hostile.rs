//! Hostile-store tests for the containment + bounded-read correction (Gate 1
//! fourth-audit P0): the store is acquired once under rooted filesystem
//! authority, so a symlink ANYWHERE in the store-side path (`records/`, a
//! shard, a record file, `objects/`, an object shard, a manifest, a content
//! blob) fails typed and is NEVER followed, a malformed content address is a
//! typed refusal before any path is constructed, and every read is bounded
//! by its calibrated F-6 role budget.
//!
//! Every symlink test PROVES the containment: the real bytes live ONLY in a
//! sentinel OUTSIDE the store root, so a read that followed the symlink
//! would emit sentinel bytes (listed, receipted, or written under `--out`).
//! The assertions catch that — and confirm the process refuses/errors
//! instead. Stores are hand-built with the crate's test-support helpers; no
//! engine code participates.

#![cfg(unix)]

mod common;

use std::os::unix::fs::symlink;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use checkpoint_format::JsonValue;
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::recover;
use checkpoint_recover::store::StoreRoot;
use common::{put_blob, put_manifest, put_record, record_json, TempDir};

const ID: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555ffff6666aaaa1111bbbb2222";
/// Marker bytes that exist ONLY outside the store root. Any appearance of
/// this string in tool output proves a symlink was followed.
const SENTINEL: &str = "SENTINEL-ONLY-BYTES-OUTSIDE-STORE";

const RECORD_BUDGET: usize = 4 * 1024 * 1024;
const MANIFEST_BUDGET: usize = 256 * 1024 * 1024;
const CONTENT_BUDGET: usize = 256 * 1024 * 1024;

/// Run the real binary; the budget override env var is always scrubbed
/// unless a test hands one in, so the process environment cannot leak a
/// policy into a run.
fn run_bin(args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> (i32, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_checkpoint-recover"));
    command
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// A store with one checkpoint whose manifest lists `readme.md` and
/// `src/nested/deep.txt` (sizes and hashes real). Returns the temp dir and
/// the manifest hash.
fn build_store() -> (TempDir, String) {
    let dir = TempDir::new("hostile-store");
    let store = dir.path().join(".checkpoints");
    let readme = put_blob(&store, b"top level\n");
    let deep = put_blob(&store, b"deep content\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"readme.md\",\"kind\":\"file\",\"size\":10,\"hash\":\"{readme}\",\"mode\":420}},{{\"path\":\"src/nested/deep.txt\",\"kind\":\"file\",\"size\":13,\"hash\":\"{deep}\",\"mode\":493}}]"
        ),
    );
    put_record(&store, ID, &record_json(&manifest));
    (dir, manifest)
}

fn store_args(store: &Path) -> Vec<String> {
    vec!["--store".to_string(), store.display().to_string()]
}

/// A record JSON with the sentinel marker as its `ts`, so a followed link
/// shows up in `--list` output.
fn sentinel_record_json() -> String {
    format!("{{\"ts\":\"{SENTINEL}\",\"lanes\":{{}},\"short_serial\":\"9999\"}}")
}

/// Assert the sentinel marker appears NOWHERE in what the tool emitted.
fn assert_never_served(stdout: &str, stderr: &str) {
    assert!(
        !stdout.contains(SENTINEL) && !stderr.contains(SENTINEL),
        "sentinel bytes escaped the store root\nstdout: {stdout}\nstderr: {stderr}"
    );
}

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

// ---------------------------------------------------------------------------
// Calibrated role budgets: below and AT pass, ABOVE refuses typed and names
// the operator override (F-6).
// ---------------------------------------------------------------------------

/// A record JSON of EXACTLY `exact` bytes (the pad rides in an unknown key;
/// `--list` needs only `ts`/`lanes`).
fn sized_record_json(exact: usize) -> String {
    let prefix = "{\"ts\":\"2026-08-21T02:00:01.000Z\",\"lanes\":{},\"pad\":\"";
    let suffix = "\"}";
    let pad = exact
        .checked_sub(prefix.len() + suffix.len())
        .expect("size above the skeleton");
    format!("{prefix}{}{suffix}", "r".repeat(pad))
}

/// A files-lane manifest of EXACTLY `exact` bytes wrapping `entries_json`.
fn sized_manifest(entries_json: &str, exact: usize) -> Vec<u8> {
    let prefix = format!(
        "{{\"payload\":{{\"captured_at\":\"2026-08-21T02:00:00.000Z\",\"entries\":{entries_json},\"pad\":\""
    );
    let suffix = "\"}}";
    let pad = exact
        .checked_sub(prefix.len() + suffix.len())
        .expect("size above the skeleton");
    format!("{prefix}{}{suffix}", "p".repeat(pad)).into_bytes()
}

fn list_with_record(bytes: usize) -> (TempDir, PathBuf, String) {
    let dir = TempDir::new("budget-record");
    let store = dir.path().join(".checkpoints");
    let id = "d".repeat(64);
    put_record(&store, &id, &sized_record_json(bytes));
    (dir, store, id)
}

#[test]
fn record_budget_below_and_at_pass_above_refuses_naming_the_override() {
    for size in [RECORD_BUDGET - 1, RECORD_BUDGET] {
        let (dir, store, id) = list_with_record(size);
        let args = store_args(&store);
        let args: Vec<&str> = args.iter().map(String::as_str).chain(["--list"]).collect();
        let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
        assert_eq!(code, 0, "size {size}: stderr: {stderr}");
        assert!(stdout.contains(&id[..12]), "size {size}: {stdout}");
    }
    let (dir, store, _id) = list_with_record(RECORD_BUDGET + 1);
    let args = store_args(&store);
    let args: Vec<&str> = args.iter().map(String::as_str).chain(["--list"]).collect();
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "{stdout}");
    assert!(stderr.contains("fs/budget-exceeded"), "{stderr}");
    assert!(stderr.contains("'record'"), "{stderr}");
    assert!(
        stderr.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
        "{stderr}"
    );
    assert!(stderr.contains("--budget record="), "{stderr}");
}

/// A store whose manifest blob is EXACTLY `manifest_bytes` long, referencing
/// one small real entry.
fn store_with_sized_manifest(manifest_bytes: usize) -> (TempDir, PathBuf) {
    let dir = TempDir::new("budget-manifest");
    let store = dir.path().join(".checkpoints");
    let readme = put_blob(&store, b"top level\n");
    let manifest = sized_manifest(
        &format!(
            "[{{\"path\":\"readme.md\",\"kind\":\"file\",\"size\":10,\"hash\":\"{readme}\"}}]"
        ),
        manifest_bytes,
    );
    let manifest_hash = put_blob(&store, &manifest);
    put_record(&store, ID, &record_json(&manifest_hash));
    (dir, store)
}

#[test]
fn manifest_budget_below_and_at_pass_above_refuses_naming_the_override() {
    // Below and AT the calibrated files-manifest budget, the bounded read
    // succeeds (the read layer is the budget's boundary; parse of a small
    // manifest through the full pipeline is covered everywhere else).
    for size in [MANIFEST_BUDGET - 1, MANIFEST_BUDGET] {
        let (_dir, store) = store_with_sized_manifest(size);
        let root = StoreRoot::open(&store).expect("open store");
        // The manifest hash for a padded manifest must be recomputed: the
        // store helper wrote the blob under its real address, so look the
        // address up from the record.
        let rows = root.list_records(&BudgetPolicy::new()).expect("list");
        let manifest_hash = rows[0]
            .record
            .get("lanes")
            .and_then(JsonValue::as_object)
            .and_then(|lanes| lanes.get("files"))
            .and_then(JsonValue::as_object)
            .and_then(|files| files.get("manifest_hash"))
            .and_then(JsonValue::as_str)
            .expect("manifest_hash")
            .to_string();
        let bytes = root
            .read_manifest(&BudgetPolicy::new(), &manifest_hash)
            .unwrap_or_else(|err| panic!("size {size}: {err}"));
        assert_eq!(bytes.len(), size);
    }
    // ABOVE: typed refusal naming the operator override (F-6) — the fstat
    // gate refuses before a byte moves.
    let (_dir, store) = store_with_sized_manifest(MANIFEST_BUDGET + 1);
    let err = recover(&store, ID, None, false, &BudgetPolicy::new(), false).unwrap_err();
    assert!(
        err.message.contains("fs/budget-exceeded"),
        "{}",
        err.message
    );
    assert!(err.message.contains("'files-manifest'"), "{}", err.message);
    assert!(
        err.message.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("--budget files-manifest="),
        "{}",
        err.message
    );
}

/// A store whose one content blob is EXACTLY `content_bytes` long.
fn store_with_sized_blob(content_bytes: usize) -> (TempDir, PathBuf) {
    let dir = TempDir::new("budget-blob");
    let store = dir.path().join(".checkpoints");
    let content = vec![b'x'; content_bytes];
    let hash = put_blob(&store, &content);
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"big.bin\",\"kind\":\"file\",\"size\":{content_bytes},\"hash\":\"{hash}\"}}]"
        ),
    );
    put_record(&store, ID, &record_json(&manifest));
    (dir, store)
}

#[test]
fn content_blob_budget_below_and_at_pass_above_refuses_naming_the_override() {
    // The blob's address is the sha256 of `size` 0x78 bytes — recompute it
    // rather than trusting the fixture layout.
    let content_hash = |size: usize| checkpoint_format::sha256_hex(&vec![b'x'; size]);
    // Below and AT the calibrated files-content budget, the bounded
    // streaming read serves and verifies the bytes.
    for size in [CONTENT_BUDGET - 1, CONTENT_BUDGET] {
        let (_dir, store) = store_with_sized_blob(size);
        let root = StoreRoot::open(&store).expect("open store");
        let hash = content_hash(size);
        let bytes = root
            .read_blob(&BudgetPolicy::new(), &hash)
            .unwrap_or_else(|err| panic!("size {size}: {err}"));
        assert_eq!(bytes.len(), size);
    }
    // ABOVE: per-entry isolation counts the typed refusal (exit 1), naming
    // the files-content override path — the fstat gate refuses before a
    // byte moves.
    let (_dir, store) = store_with_sized_blob(CONTENT_BUDGET + 1);
    let outcome = recover(&store, ID, None, false, &BudgetPolicy::new(), false).unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.receipt.corrupt(), 1);
    let error = &outcome.receipt.bad[0].error;
    assert!(error.contains("fs/budget-exceeded"), "{error}");
    assert!(error.contains("files-content"), "{error}");
    assert!(error.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"), "{error}");
    assert!(error.contains("--budget files-content="), "{error}");
}

#[test]
fn operator_override_admits_the_oversized_record_and_malformed_specs_refuse() {
    let (dir, store, id) = list_with_record(RECORD_BUDGET + 1);
    let base = store_args(&store);
    let with_flag: Vec<String> = base
        .iter()
        .cloned()
        .chain([
            "--budget".to_string(),
            "record=8MiB".to_string(),
            "--list".to_string(),
        ])
        .collect();
    let refs: Vec<&str> = with_flag.iter().map(String::as_str).collect();
    let (code, stdout, stderr) = run_bin(&refs, dir.path(), &[]);
    assert_eq!(code, 0, "--budget raise: {stderr}");
    assert!(stdout.contains(&id[..12]), "{stdout}");

    let base = store_args(&store);
    let refs: Vec<&str> = base.iter().map(String::as_str).chain(["--list"]).collect();
    let (code, stdout, stderr) = run_bin(
        &refs,
        dir.path(),
        &[("CHECKPOINT_RS_BUDGET_OVERRIDES", "record=8MiB")],
    );
    assert_eq!(code, 0, "env raise: {stderr}");
    assert!(stdout.contains(&id[..12]), "{stdout}");

    // A malformed operator instruction is a loud typed usage refusal (exit
    // 2), never a silently ignored one — on both surfaces.
    let base = store_args(&store);
    let bad_flag: Vec<String> = base
        .iter()
        .cloned()
        .chain([
            "--budget".to_string(),
            "record=lots".to_string(),
            "--list".to_string(),
        ])
        .collect();
    let refs: Vec<&str> = bad_flag.iter().map(String::as_str).collect();
    let (code, _, stderr) = run_bin(&refs, dir.path(), &[]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("fs/budget-override-invalid"), "{stderr}");

    let base = store_args(&store);
    let refs: Vec<&str> = base.iter().map(String::as_str).chain(["--list"]).collect();
    let (code, _, stderr) = run_bin(
        &refs,
        dir.path(),
        &[("CHECKPOINT_RS_BUDGET_OVERRIDES", "records=8MiB")],
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("fs/budget-override-invalid"), "{stderr}");
}

// ---------------------------------------------------------------------------
// Replacement races: a store component swapped for a symlink between
// discovery and read is contained by no-follow, whichever way the
// interleaving lands.
// ---------------------------------------------------------------------------

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// Atomically place a symlink to `target` at `path` (temp name + rename).
fn place_symlink(target: &Path, path: &Path, tmp: &Path) {
    std::fs::remove_file(tmp).ok();
    if symlink(target, tmp).is_ok() {
        std::fs::rename(tmp, path).ok();
    }
}

/// The attacker: continuously move the real store component aside, plant a
/// symlink to the outside sentinel at its name, pull the real one back.
/// Every step is an atomic rename/unlink, so every intermediate state is one
/// a hostile writer could actually hold the name in.
struct Attacker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

fn spawn_swap_attacker(real: PathBuf, parked: PathBuf, sentinel: PathBuf) -> Attacker {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let tmp = real.with_file_name("swap-link");
        while !flag.load(Ordering::Relaxed) {
            std::fs::rename(&real, &parked).ok();
            place_symlink(&sentinel, &real, &tmp);
            remove_file_or_link(&real);
            std::fs::rename(&parked, &real).ok();
            // Leave the honest state in place long enough that readers
            // regularly see it — the race must prove BOTH outcomes honest,
            // not starve the read side.
            std::thread::sleep(std::time::Duration::from_millis(1));
            std::thread::yield_now();
        }
        remove_file_or_link(&tmp);
    });
    Attacker {
        stop,
        handle: Some(handle),
    }
}

fn remove_file_or_link(path: &Path) {
    if is_symlink(path) || path.is_file() {
        std::fs::remove_file(path).ok();
    }
}

impl Drop for Attacker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle.join().expect("attacker thread");
        }
    }
}

#[test]
fn record_file_symlink_swap_race_never_serves_the_sentinel() {
    let dir = TempDir::new("race-record");
    let store = dir.path().join(".checkpoints");
    let manifest = put_manifest(&store, "[]");
    put_record(&store, ID, &record_json(&manifest));
    let record_path = store.join("records").join("aa").join(format!("{ID}.json"));
    let parked = store.join("records").join("aa").join("parked.json");
    // The swapped-in record's bytes live ONLY outside the store.
    let outside = TempDir::new("race-record-sentinel");
    let sentinel = outside.path().join("record.json");
    std::fs::write(&sentinel, sentinel_record_json()).unwrap();

    let root = StoreRoot::open(&store).expect("open store");
    let policy = BudgetPolicy::new();
    let attacker = spawn_swap_attacker(record_path.clone(), parked, sentinel);
    let mut ok_runs = 0;
    for _ in 0..200 {
        // Typed refusals and vanished-member ENOENTs are both honest
        // answers to a mid-swap tree.
        if let Ok(rows) = root.list_records(&policy) {
            ok_runs += 1;
            for row in &rows {
                let ts = checkpoint_recover::store::js_display(row.ts.as_ref());
                assert_ne!(ts, SENTINEL, "the race served the sentinel record");
            }
        }
    }
    drop(attacker);
    assert!(ok_runs > 0, "the race never let an honest read through");
    // The attacker is joined: the tree is quiescent for this check.
    assert!(
        !is_symlink(&record_path),
        "the real record must be back in place"
    );
}

#[test]
fn content_blob_symlink_swap_race_never_writes_the_sentinel() {
    let (dir, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    let readme_hash = checkpoint_format::sha256_hex(b"top level\n");
    let blob = store
        .join("objects")
        .join(&readme_hash[..2])
        .join(&readme_hash);
    let parked = store.join("objects").join(&readme_hash[..2]).join("parked");
    // The swapped-in blob's bytes live ONLY outside the store.
    let outside = TempDir::new("race-blob-sentinel");
    let sentinel = outside.path().join("blob");
    std::fs::write(&sentinel, SENTINEL).unwrap();
    let sentinel_tree = common::tree_snapshot(outside.path());

    let out = dir.path().join("rebuilt");
    let policy = BudgetPolicy::new();
    let attacker = spawn_swap_attacker(blob.clone(), parked, sentinel);
    let mut ok_runs = 0;
    for _ in 0..100 {
        if let Ok(outcome) = recover(&store, ID, Some(&out), false, &policy, false) {
            ok_runs += 1;
            // Exit 0 (real blob read) or 1 (swap contained and counted)
            // are both honest; what must NEVER happen is sentinel bytes
            // on disk.
            let _ = outcome;
        }
        if let Ok(bytes) = std::fs::read(out.join("readme.md")) {
            assert_eq!(
                bytes, b"top level\n",
                "readme.md must only ever hold the real content"
            );
        }
        // Zero bytes written outside the output authority.
        assert_eq!(
            common::tree_snapshot(outside.path()),
            sentinel_tree,
            "the sentinel tree was mutated"
        );
    }
    drop(attacker);
    assert!(ok_runs > 0, "the race never let an honest read through");
    assert!(!is_symlink(&blob), "the real blob must be back in place");
    assert_eq!(
        std::fs::read(out.join("readme.md")).unwrap(),
        b"top level\n"
    );
}

// ---------------------------------------------------------------------------
// Gate 1 fifth-audit corrections: CL-17 (privileged modes), CL-18 (`--out`
// authority continuity), CL-19 (source/output relationship + store-subtree
// protection), and the bounded `dir-entries` enumeration.
// ---------------------------------------------------------------------------

/// A store with one checkpoint whose manifest carries one file entry
/// (`readme.md`, real content-addressed bytes).
fn store_with_readme() -> TempDir {
    let dir = TempDir::new("fifth-audit");
    let store = dir.path().join(".checkpoints");
    let readme = put_blob(&store, b"top level\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"readme.md\",\"kind\":\"file\",\"size\":10,\"hash\":\"{readme}\"}}]"
        ),
    );
    put_record(&store, ID, &record_json(&manifest));
    dir
}

/// Run the real binary against `dir`'s store recovering ID into `out`.
fn run_recover(dir: &TempDir, out: &Path, extra: &[&str]) -> (i32, String, String) {
    let store = dir.path().join(".checkpoints");
    let mut argv: Vec<String> = vec![
        "--store".to_string(),
        store.display().to_string(),
        "--ref".to_string(),
        ID.to_string(),
        "--out".to_string(),
        out.display().to_string(),
    ];
    argv.extend(extra.iter().map(|arg| arg.to_string()));
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    run_bin(&refs, dir.path(), &[])
}

// --- CL-18: the `--out` authority is bound by handle, never by name. -------

#[test]
fn out_final_component_symlink_is_refused_typed_and_never_followed() {
    // Case 1: the out NAME is a symlink to an outside directory.
    let dir = store_with_readme();
    let store = dir.path().join(".checkpoints");
    let store_tree = common::tree_snapshot(&store);
    let outside = TempDir::new("out-link-sentinel");
    let out = dir.path().join("rebuilt");
    symlink(outside.path(), &out).unwrap();

    let (code, stdout, stderr) = run_recover(&dir, &out, &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "", "a followed link would print a receipt");
    assert!(
        stderr.contains("fs/type-mismatch"),
        "typed refusal expected: {stderr}"
    );
    assert!(
        std::fs::read_dir(outside.path()).unwrap().next().is_none(),
        "bytes were written through the symlink"
    );
    assert_eq!(common::tree_snapshot(&store), store_tree, "store mutated");

    // Case 2: the out NAME is a symlink pointing AT the source store. The
    // CLI's spelling-independent relationship check (F1) resolves the alias
    // and refuses out-is-store as usage class (exit 2) BEFORE acquisition —
    // the write layer's no-follow never even runs, and nothing is written.
    let dir = store_with_readme();
    let store = dir.path().join(".checkpoints");
    let store_tree = common::tree_snapshot(&store);
    let out = dir.path().join("rebuilt");
    symlink(&store, &out).unwrap();

    let (code, stdout, stderr) = run_recover(&dir, &out, &[]);
    assert_eq!(code, 2, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("recover/out-is-store"),
        "spelling-independent usage refusal expected: {stderr}"
    );
    assert_eq!(
        common::tree_snapshot(&store),
        store_tree,
        "a followed link would have written readme.md INTO the store"
    );
}

#[test]
fn out_name_swap_race_never_redirects_writes() {
    let dir = store_with_readme();
    let store = dir.path().join(".checkpoints");
    let store_tree = common::tree_snapshot(&store);
    // The swapped-in symlink points OUTSIDE everything; its tree must never
    // gain a byte.
    let outside = TempDir::new("out-race-sentinel");
    let outside_tree = common::tree_snapshot(outside.path());

    let out = dir.path().join("rebuilt");
    // The attacker needs a real `out` to park: pre-create it (recovery into
    // an existing directory is the normal case).
    std::fs::create_dir(&out).unwrap();
    let parked = dir.path().join("parked");
    let attacker = spawn_swap_attacker(out.clone(), parked.clone(), outside.path().to_path_buf());

    let mut codes = std::collections::BTreeSet::new();
    for _ in 0..50 {
        let (code, _stdout, _stderr) = run_recover(&dir, &out, &[]);
        // 0: bound the real out. 1: hit the symlink window (typed refusal)
        // or a mid-swap missing name. Both are honest; 2 is not.
        assert!(code == 0 || code == 1, "unexpected exit {code}");
        codes.insert(code);
        assert_eq!(
            common::tree_snapshot(outside.path()),
            outside_tree,
            "a write escaped through the swapped name"
        );
        assert_eq!(
            common::tree_snapshot(&store),
            store_tree,
            "the store was mutated"
        );
    }
    drop(attacker);
    assert!(
        codes.contains(&0),
        "the race never let an honest recovery through: {codes:?}"
    );
    // Quiescent: wherever the files landed (the bound inode may sit at
    // `parked` after a mid-run rename), they are the real bytes and only
    // ever inside the output authority.
    for candidate in [&out, &parked] {
        if let Ok(bytes) = std::fs::read(candidate.join("readme.md")) {
            assert_eq!(bytes, b"top level\n");
        }
    }
}

// --- CL-17: setuid/setgid modes strip by default, restore when armed. ------

#[test]
fn setuid_mode_is_stripped_by_default_and_restored_when_armed() {
    let dir = TempDir::new("setuid-strip");
    let store = dir.path().join(".checkpoints");
    let hash = put_blob(&store, b"#!/bin/sh\n");
    // mode 0o4755 = 2541: setuid + 0755.
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"tool\",\"kind\":\"file\",\"size\":10,\"hash\":\"{hash}\",\"mode\":2541}}]"
        ),
    );
    put_record(&store, ID, &record_json(&manifest));

    // Default: the setuid bit is stripped, the receipt says so, and the
    // armed flag does not render.
    let out = dir.path().join("rebuilt");
    let (code, stdout, stderr) = run_recover(&dir, &out, &[]);
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(common::mode_of(&out.join("tool")), 0o755, "{stdout}");
    assert!(
        stdout.contains("\"privileged_modes_stripped\": 1"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("privileged_modes_allowed"),
        "the armed flag must not render when not armed: {stdout}"
    );

    // Armed: the mode applies verbatim and the receipt records the arming.
    let out2 = dir.path().join("rebuilt-armed");
    let (code, stdout, stderr) = run_recover(&dir, &out2, &["--allow-privileged-modes"]);
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(common::mode_of(&out2.join("tool")), 0o4755, "{stdout}");
    assert!(
        stdout.contains("\"privileged_modes_allowed\": true"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\"privileged_modes_stripped\": 0"),
        "armed renders the strip count even at zero: {stdout}"
    );
}

// --- CL-19: the source/output relationship, by identity. -------------------

#[test]
fn out_is_store_or_beneath_it_is_a_usage_refusal() {
    let (dir, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    let store_tree = common::tree_snapshot(&store);

    // out == store.
    let store_s = store.display().to_string();
    let args: Vec<&str> = vec!["--store", &store_s, "--ref", ID, "--out", &store_s];
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 2, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("recover/out-is-store"), "{stderr}");

    // out beneath the store.
    let inside = store.join("rebuilt");
    let inside_s = inside.display().to_string();
    let args: Vec<&str> = vec!["--store", &store_s, "--ref", ID, "--out", &inside_s];
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 2, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("recover/out-inside-store"), "{stderr}");

    assert_eq!(common::tree_snapshot(&store), store_tree, "store mutated");
}

#[test]
fn out_is_store_is_also_refused_by_handle_identity() {
    // The authoritative layer (CL-19): the library call refuses by acquired
    // handle identity even with no CLI string check in front of it.
    let (dir, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    let err = recover(&store, ID, Some(&store), false, &BudgetPolicy::new(), false).unwrap_err();
    assert!(
        err.message.contains("recover/out-is-store"),
        "{}",
        err.message
    );
}

#[test]
fn store_beneath_out_is_allowed_but_its_subtree_is_protected() {
    let dir = TempDir::new("store-beneath-out");
    let store = dir.path().join(".checkpoints");
    let good = put_blob(&store, b"good bytes\n");
    let evil = put_blob(&store, b"pwned\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\".checkpoints/pwned.txt\",\"kind\":\"file\",\"size\":6,\"hash\":\"{evil}\"}},{{\"path\":\"good.txt\",\"kind\":\"file\",\"size\":11,\"hash\":\"{good}\"}}]"
        ),
    );
    put_record(&store, ID, &record_json(&manifest));
    let store_tree = common::tree_snapshot(&store);

    // Recover into the PROJECT ROOT above the store — the normal case.
    let out = dir.path().to_path_buf();
    let (code, stdout, stderr) = run_recover(&dir, &out, &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    // Sixth-audit BLOCKER 1: the counted refusal is the forbidden-identity
    // one — the write's own walk entered the store's INODE.
    assert!(stdout.contains("fs/forbidden-identity"), "{stdout}");
    assert!(stdout.contains(".checkpoints/pwned.txt"), "{stdout}");
    // The store is byte-identical and the healthy entry came back.
    assert_eq!(common::tree_snapshot(&store), store_tree, "store mutated");
    assert!(!store.join("pwned.txt").exists());
    assert_eq!(
        std::fs::read(out.join("good.txt")).unwrap(),
        b"good bytes\n"
    );
}

// --- Bounded enumeration: the calibrated `dir-entries` role. ---------------

#[test]
fn record_enumeration_above_the_dir_entries_budget_refuses_naming_the_override() {
    const LIMIT: usize = 64 * 1024;
    let dir = TempDir::new("dir-entries-budget");
    let store = dir.path().join(".checkpoints");
    let shard = store.join("records").join("aa");
    std::fs::create_dir_all(&shard).unwrap();
    // LIMIT+1 tiny honest records in ONE shard. Written directly (not via
    // put_record) so the fixture build does not repeat path joins.
    for index in 0..=LIMIT {
        let id = format!("aa{index:062x}");
        std::fs::write(
            shard.join(format!("{id}.json")),
            "{\"ts\":\"2026-08-21T02:00:01.000Z\",\"lanes\":{}}",
        )
        .unwrap();
    }

    let store_s = store.display().to_string();
    let args: Vec<&str> = vec!["--store", &store_s, "--list"];
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("fs/budget-exceeded"), "{stderr}");
    assert!(stderr.contains("'dir-entries'"), "{stderr}");
    assert!(
        stderr.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
        "{stderr}"
    );
    assert!(stderr.contains("--budget dir-entries="), "{stderr}");

    // The operator raise path admits the same tree (raise-only discipline:
    // the refusal above ran at the calibrated limit). Both crossed roles are
    // raised: the per-directory `dir-entries` AND the operation-wide
    // `walk-records` (65537 records > the 65536 global cap) — one override
    // entry per crossed role, never a disable.
    let (code, stdout, stderr) = run_bin(
        &args,
        dir.path(),
        &[(
            "CHECKPOINT_RS_BUDGET_OVERRIDES",
            "dir-entries=131072,walk-records=131072",
        )],
    );
    assert_eq!(code, 0, "raised override: {stderr}");
    assert!(stdout.contains("aa0000000000"), "{stdout}");
}

// ---------------------------------------------------------------------------
// Boundary-review F1 (retained as regression coverage): symlink-aliased
// spellings of `--out` / `--store` must NOT disengage the CL-19
// store-subtree protection. Since sixth-audit BLOCKER 1 the enforcement is
// forbidden-identity in the effect's own walk — spelling-independent by
// construction — so these tests prove the aliased spellings stay protected
// end to end (the counted refusal, the byte-identical store, the recovered
// good entry), and would fire if enforcement regressed to anything
// name-derived.
// ---------------------------------------------------------------------------

/// Fixture: `base/project` (real dirs) with the store at
/// `project/.checkpoints`, carrying one checkpoint whose manifest has a
/// hostile entry naming `.checkpoints/pwned.txt` plus one good entry.
/// Returns (base, project, store, store byte-snapshot).
fn f1_fixture() -> (TempDir, PathBuf, PathBuf, Vec<(String, String)>) {
    let base = TempDir::new("f1-alias");
    let project = base.path().join("project");
    let store = project.join(".checkpoints");
    std::fs::create_dir_all(&store).unwrap();
    let good = put_blob(&store, b"good bytes\n");
    let evil = put_blob(&store, b"pwned\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\".checkpoints/pwned.txt\",\"kind\":\"file\",\"size\":6,\"hash\":\"{evil}\"}},{{\"path\":\"good.txt\",\"kind\":\"file\",\"size\":11,\"hash\":\"{good}\"}}]"
        ),
    );
    put_record(&store, ID, &record_json(&manifest));
    let store_tree = common::tree_snapshot(&store);
    (base, project, store, store_tree)
}

/// The shared F1 assertions: the hostile entry is COUNTED (exit 1), the
/// store is byte-identical, and the good entry still came back at the REAL
/// project root, whichever spellings the operator used.
fn assert_f1_protected(
    project: &Path,
    store: &Path,
    store_tree: &[(String, String)],
    code: i32,
    stdout: &str,
    stderr: &str,
) {
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    // Forbidden-identity enforcement is spelling-independent by
    // construction — the aliased spellings never enter the check.
    assert!(stdout.contains("fs/forbidden-identity"), "{stdout}");
    assert!(stdout.contains(".checkpoints/pwned.txt"), "{stdout}");
    assert_eq!(
        common::tree_snapshot(store),
        store_tree,
        "an aliased spelling let recovery write INTO the source store"
    );
    assert!(!store.join("pwned.txt").exists());
    assert_eq!(
        std::fs::read(project.join("good.txt")).unwrap(),
        b"good bytes\n"
    );
}

#[test]
fn aliased_store_spelling_keeps_the_store_subtree_protected() {
    // The reviewer's exact repro: `--store` spelled through a symlink to the
    // real store, `--out` the direct project root above it.
    let (base, project, store, store_tree) = f1_fixture();
    let alias = base.path().join("store-alias");
    symlink(&store, &alias).unwrap();

    let alias_s = alias.display().to_string();
    let out_s = project.display().to_string();
    let args: Vec<&str> = vec!["--store", &alias_s, "--ref", ID, "--out", &out_s];
    let (code, stdout, stderr) = run_bin(&args, base.path(), &[]);
    assert_f1_protected(&project, &store, &store_tree, code, &stdout, &stderr);
}

#[test]
fn aliased_out_spelling_keeps_the_store_subtree_protected() {
    // `--out` spelled through a symlinked PARENT (the final component must
    // be a real directory — CL-18 refuses a symlink AT it): `link/project`
    // where `link` aliases the project base. `--store` is direct.
    let (base, project, store, store_tree) = f1_fixture();
    let link_base = TempDir::new("f1-out-link");
    let link = link_base.path().join("base-link");
    symlink(base.path(), &link).unwrap();
    let out = link.join("project");

    let store_s = store.display().to_string();
    let out_s = out.display().to_string();
    let args: Vec<&str> = vec!["--store", &store_s, "--ref", ID, "--out", &out_s];
    let (code, stdout, stderr) = run_bin(&args, base.path(), &[]);
    assert_f1_protected(&project, &store, &store_tree, code, &stdout, &stderr);
}

#[test]
fn both_spellings_aliased_keep_the_store_subtree_protected() {
    // Different symlink spellings for BOTH sides.
    let (base, project, store, store_tree) = f1_fixture();
    let store_alias = base.path().join("store-alias");
    symlink(&store, &store_alias).unwrap();
    let link_base = TempDir::new("f1-both-link");
    let link = link_base.path().join("base-link");
    symlink(base.path(), &link).unwrap();
    let out = link.join("project");

    let store_s = store_alias.display().to_string();
    let out_s = out.display().to_string();
    let args: Vec<&str> = vec!["--store", &store_s, "--ref", ID, "--out", &out_s];
    let (code, stdout, stderr) = run_bin(&args, base.path(), &[]);
    assert_f1_protected(&project, &store, &store_tree, code, &stdout, &stderr);
}

// ---------------------------------------------------------------------------
// Gate 1 sixth-audit BLOCKER 1: the cached store_prefix is gone; enforcement
// is forbidden-identity inside every effect's own walk. The deterministic
// half lives in checkpoint-fs (rooted.rs tests: authority acquired, store
// renamed beneath pending FILE and LINK paths, every effect refuses by
// inode, source bytes unchanged). This is the recover-level integration:
// the store swings beneath a pending entry path WHILE recoveries run.
// ---------------------------------------------------------------------------

#[test]
fn store_rename_swap_beneath_out_never_writes_into_the_store() {
    let dir = TempDir::new("race-store-beneath-out");
    let store = dir.path().join(".checkpoints");
    let good = put_blob(&store, b"good bytes\n");
    let evil = put_blob(&store, b"pwned\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"victim/pwned.txt\",\"kind\":\"file\",\"size\":6,\"hash\":\"{evil}\"}},{{\"path\":\"good.txt\",\"kind\":\"file\",\"size\":11,\"hash\":\"{good}\"}}]"
        ),
    );
    put_record(&store, ID, &record_json(&manifest));
    let store_tree = common::tree_snapshot(&store);

    let out = dir.path().join("rebuilt");
    std::fs::create_dir(&out).unwrap();
    let victim = out.join("victim");
    let policy = BudgetPolicy::new();

    // The attacker: swing the OPEN source store between its real name and
    // the hostile entry's pending parent path. Both renames are atomic; a
    // rename onto a non-empty directory fails, which just narrows the state
    // space to honest ones (victim absent, victim IS the store, or victim
    // is a plain recovery-made dir). Store-side reads are handle-relative
    // and immune to the renames.
    //
    // R1 (review defect): the FIRST completed recovery populates `victim/`
    // and a rename onto a non-empty directory fails — an unmanaged attacker
    // is permanently disarmed after one honest write, so engagement must
    // land in the first recovery (a startup scheduling race that full-suite
    // load starves). The fix is a pause/ack handshake: the main thread
    // pauses the attacker BETWEEN recoveries, waits for the quiesced ack
    // (store back at its real name), and removes the recovery-made victim,
    // so EVERY recovery faces a live swapper.
    let stop = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(false));
    let acked = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let pause = Arc::clone(&paused);
    let ack = Arc::clone(&acked);
    let store_c = store.clone();
    let victim_c = victim.clone();
    let attacker = std::thread::spawn(move || {
        // Quiescence duty, shared by the pause handshake and the final
        // stop: if the store is parked at `victim` (it carries `records/`;
        // a recovery-made plain victim dir does not), move it back.
        fn quiesce(store: &Path, victim: &Path) {
            if store.join("records").metadata().is_err()
                && victim.join("records").metadata().is_ok()
            {
                std::fs::rename(victim, store).ok();
            }
        }
        while !flag.load(Ordering::SeqCst) {
            if pause.load(Ordering::SeqCst) {
                quiesce(&store_c, &victim_c);
                ack.store(true, Ordering::SeqCst);
                while pause.load(Ordering::SeqCst) && !flag.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                ack.store(false, Ordering::SeqCst);
                continue;
            }
            std::fs::rename(&store_c, &victim_c).ok();
            // Leave the HOSTILE state (the store parked at the pending
            // parent path) in place long enough that recoveries regularly
            // run entirely inside it too — without dwell here the forbidden
            // state is a zero-width window between two renames and the race
            // only ever shows the honest side under load.
            std::thread::sleep(std::time::Duration::from_millis(1));
            std::fs::rename(&victim_c, &store_c).ok();
            // Leave the honest state in place long enough that recoveries
            // regularly run entirely inside it (race.rs discipline): the
            // race must prove BOTH outcomes honest, not starve one side —
            // an unslept swapper phase-locks against recover's near-constant
            // runtime and only ever shows one state.
            std::thread::sleep(std::time::Duration::from_millis(1));
            std::thread::yield_now();
        }
        quiesce(&store_c, &victim_c);
    });

    let mut refused = 0;
    let mut written = 0;
    let mut transient = 0;
    // Count COMPLETED recoveries, not attempts: the store path itself is
    // mid-swap for a share of wall time (that share grows under parallel
    // test load), and a StoreRoot::open failure is neither outcome. The
    // attempt cap keeps a pathological scheduler from spinning forever.
    let mut attempts = 0;
    while refused + written < 200 && attempts < 4000 {
        attempts += 1;
        match recover(&store, ID, Some(&out), false, &policy, false) {
            Ok(outcome) => {
                assert!(
                    outcome.exit_code == 0 || outcome.exit_code == 1,
                    "exit {}",
                    outcome.exit_code
                );
                match outcome
                    .receipt
                    .bad
                    .iter()
                    .find(|entry| entry.path == "victim/pwned.txt")
                {
                    Some(entry) => {
                        // Caught: the write's own walk entered the store's
                        // inode, and the entry is NAMED in `bad`.
                        assert!(
                            entry.error.contains("fs/forbidden-identity"),
                            "{}",
                            entry.error
                        );
                        refused += 1;
                    }
                    None => {
                        // The write went through while the store sat at its
                        // real name: the bytes under `victim` are the real
                        // blob's, and the store was elsewhere.
                        assert_eq!(std::fs::read(victim.join("pwned.txt")).unwrap(), b"pwned\n");
                        written += 1;
                    }
                }
            }
            // The store path itself was mid-swap when StoreRoot::open ran —
            // the named cannot-read refusal is the honest transient answer.
            Err(_) => transient += 1,
        }
        // Re-arm (R1): pause the attacker and wait for the quiesced ack —
        // after it, the store is at its real name and `victim`, if present,
        // is recovery-made, so removing it cannot race a swap.
        paused.store(true, Ordering::SeqCst);
        while !acked.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        if victim.exists() {
            std::fs::remove_dir_all(&victim).unwrap();
        }
        paused.store(false, Ordering::SeqCst);
        // The re-arm phase-locks the attacker's cycle to the recovery
        // boundary; jitter the next recovery's start across the attacker's
        // 2ms cycle so BOTH states are sampled (race.rs discipline).
        std::thread::sleep(std::time::Duration::from_micros((attempts * 700) % 2000));
    }
    stop.store(true, Ordering::SeqCst);
    attacker.join().expect("attacker thread");
    // Joined: the tree is quiescent for these assertions.
    assert_eq!(
        common::tree_snapshot(&store),
        store_tree,
        "the source store was mutated across 200 raced recoveries"
    );
    assert_eq!(
        refused + written,
        200,
        "the attempt cap exhausted before 200 recoveries completed (refused={refused}, written={written}, transient={transient})"
    );
    assert!(
        refused > 0,
        "the race never caught the store beneath the pending path (refused={refused}, written={written}, transient={transient})"
    );
    assert!(
        written > 0,
        "the race never let an honest write through (refused={refused}, written={written}, transient={transient})"
    );
}

// ---------------------------------------------------------------------------
// Gate 1 sixth-audit BLOCKER 2: the traversal budget is ONE tracker shared
// across the whole walk — it must NOT reset per directory. Each test builds
// shards that are individually under the per-directory `dir-entries` limit
// but jointly over a global cap. Hard links keep 10⁵-entry fixtures cheap
// (dirents, not data). Removing a tracker's increment makes its test fail:
// no refusal fires.
// ---------------------------------------------------------------------------

/// Hard-link one of eight rotating `templates` into `dir` under `count`
/// names minted by `name`. (Links, not copies: 10⁵-entry fixtures cost
/// dirents, not disk; eight source inodes stay far under the filesystem's
/// per-inode link-count ceiling.)
fn fill_dir(dir: &Path, templates: &[PathBuf], count: u64, name: impl Fn(u64) -> String) {
    std::fs::create_dir_all(dir).unwrap();
    for index in 0..count {
        std::fs::hard_link(
            &templates[(index as usize) % templates.len()],
            dir.join(name(index)),
        )
        .unwrap();
    }
}

/// `count` copies of `content` as rotating link sources (see [`fill_dir`]).
fn templates(base: &Path, label: &str, content: &[u8]) -> Vec<PathBuf> {
    (0..8)
        .map(|index| {
            let path = base.join(format!("{label}-{index}"));
            std::fs::write(&path, content).unwrap();
            path
        })
        .collect()
}

#[test]
fn walk_records_budget_is_operation_wide_not_per_shard() {
    const PER_SHARD: u64 = 21846; // 3 × 21846 = 65538 > 65536 calibrated cap
    let dir = TempDir::new("walk-records-global");
    let store = dir.path().join(".checkpoints");
    let templates = templates(
        dir.path(),
        "record-template",
        b"{\"ts\":\"2026-08-21T02:00:01.000Z\",\"lanes\":{}}",
    );
    for shard in ["aa", "bb", "cc"] {
        fill_dir(
            &store.join("records").join(shard),
            &templates,
            PER_SHARD,
            |index| format!("{shard}{index:062x}.json"),
        );
    }

    let root = StoreRoot::open(&store).expect("open store");
    let err = root
        .list_records(&BudgetPolicy::new())
        .expect_err("over the global cap");
    assert!(
        err.message.contains("fs/budget-exceeded"),
        "{}",
        err.message
    );
    assert!(err.message.contains("'walk-records'"), "{}", err.message);
    assert!(
        err.message.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("--budget walk-records="),
        "{}",
        err.message
    );

    // Raising the GLOBAL role admits the same store.
    let policy = BudgetPolicy::new().with_override("walk-records", 131072);
    let rows = root.list_records(&policy).expect("raised admits");
    assert_eq!(rows.len() as u64, 3 * PER_SHARD);
}

#[test]
fn walk_record_bytes_budget_is_operation_wide_not_per_shard() {
    // 9 records of EXACTLY the per-record 4 MiB `record` budget (each
    // passes individually): 8 × 4 MiB == the 32 MiB global cap exactly, the
    // 9th crosses it.
    const RECORD_SIZE: usize = 4 * 1024 * 1024;
    let dir = TempDir::new("walk-bytes-global");
    let store = dir.path().join(".checkpoints");
    let templates = templates(
        dir.path(),
        "big-record-template",
        sized_record_json(RECORD_SIZE).as_bytes(),
    );
    for (shard, range) in [("aa", 0..3u64), ("bb", 3..6u64), ("cc", 6..9u64)] {
        let shard_dir = store.join("records").join(shard);
        std::fs::create_dir_all(&shard_dir).unwrap();
        for index in range {
            std::fs::hard_link(
                &templates[(index as usize) % templates.len()],
                shard_dir.join(format!("{shard}{index:062x}.json")),
            )
            .unwrap();
        }
    }

    let root = StoreRoot::open(&store).expect("open store");
    let err = root
        .list_records(&BudgetPolicy::new())
        .expect_err("over the global bytes cap");
    assert!(
        err.message.contains("fs/budget-exceeded"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("'walk-record-bytes'"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("--budget walk-record-bytes="),
        "{}",
        err.message
    );

    let policy = BudgetPolicy::new().with_override("walk-record-bytes", 64 * 1024 * 1024);
    let rows = root.list_records(&policy).expect("raised admits");
    assert_eq!(rows.len(), 9);
}

#[test]
fn walk_entries_budget_is_operation_wide_not_per_shard() {
    // Entries EXAMINED, none of them records: 3 shards × 43700 non-.json
    // entries = 131100 > 131072 calibrated cap, each shard comfortably
    // under the per-directory 65536 `dir-entries` limit.
    const PER_SHARD: u64 = 43700;
    let dir = TempDir::new("walk-entries-global");
    let store = dir.path().join(".checkpoints");
    let templates = templates(dir.path(), "entry-template", b"x");
    for shard in ["aa", "bb", "cc"] {
        fill_dir(
            &store.join("records").join(shard),
            &templates,
            PER_SHARD,
            |index| format!("f{index:05}.bin"),
        );
    }

    let root = StoreRoot::open(&store).expect("open store");
    let err = root
        .list_records(&BudgetPolicy::new())
        .expect_err("over the global entries cap");
    assert!(
        err.message.contains("fs/budget-exceeded"),
        "{}",
        err.message
    );
    assert!(err.message.contains("'walk-entries'"), "{}", err.message);
    assert!(
        err.message.contains("--budget walk-entries="),
        "{}",
        err.message
    );

    let policy = BudgetPolicy::new().with_override("walk-entries", 262144);
    let rows = root.list_records(&policy).expect("raised admits");
    assert_eq!(rows.len(), 0, "no .json records at all");
}

#[test]
fn armed_walk_override_is_recorded_on_the_receipt() {
    let (dir, _manifest) = build_store();
    let out = dir.path().join("rebuilt");
    let (code, stdout, stderr) = run_recover(&dir, &out, &["--budget", "walk-records=131072"]);
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    assert!(
        stdout.contains("\"budget_overrides\": {\n  \"walk-records\": 131072\n }"),
        "{stdout}"
    );
    // The default run (every other test, and the parity harness) carries no
    // such member.
    let out2 = dir.path().join("rebuilt-2");
    let (code, stdout, _) = run_recover(&dir, &out2, &[]);
    assert_eq!(code, 0);
    assert!(!stdout.contains("budget_overrides"), "{stdout}");
}

// ---------------------------------------------------------------------------
// Gate 1 sixth-audit follow-up A-F1: the mode is fchmod'd onto the STAGING
// inode BEFORE the publish rename (`durable_write_with_mode`), so the JS
// write→chmod window — in which a hardlink swap onto the published name
// lands the chmod on a STORE BLOB's inode — does not exist. The drill ports
// the reviewer's attack shape (a 0o444 store blob hardlinked and swept onto
// every mode-carrying entry name across recoveries; they observed
// 0o444→0o640 across 3000 windows pre-fix): the blob's mode AND bytes must
// never change, and every published entry carries its manifest mode.
// ---------------------------------------------------------------------------

#[test]
fn hardlink_swap_onto_published_names_never_rechmods_a_store_blob() {
    const ENTRY_COUNT: u64 = 50;
    const RECOVERIES: u64 = 60;
    let dir = TempDir::new("a-f1-hardlink-swap");
    let store = dir.path().join(".checkpoints");
    let blob_bytes = b"blob bytes the store owns\n";
    let blob = put_blob(&store, blob_bytes);
    let blob_path = store.join("objects").join(&blob[..2]).join(&blob);
    // Read-only store blob: any chmod that lands on its INODE is visible
    // from the store side, whichever name the mode arrived through.
    std::fs::set_permissions(&blob_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    let entries = (0..ENTRY_COUNT)
        .map(|index| {
            format!(
                "{{\"path\":\"sweep/f{index:02}.txt\",\"kind\":\"file\",\"size\":{},\"hash\":\"{blob}\",\"mode\":416}}",
                blob_bytes.len()
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let manifest = put_manifest(&store, &format!("[{entries}]"));
    put_record(&store, ID, &record_json(&manifest));
    let store_tree = common::tree_snapshot(&store);

    let out = dir.path().join("rebuilt");
    let sweep = out.join("sweep");
    std::fs::create_dir_all(&sweep).unwrap();
    let policy = BudgetPolicy::new();

    // The attacker: continuously swap each published entry name onto a
    // HARDLINK of the store blob (link a staging alias, rename over the
    // entry name — atomic). Any post-rename chmod of the entry name then
    // fchmod's the blob's inode; a pre-publish fchmod cannot be reached
    // because the staging name is random and O_EXCL.
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let blob_c = blob_path.clone();
    let sweep_c = sweep.clone();
    let attacker = std::thread::spawn(move || {
        let alias = sweep_c.join(".swap-alias");
        let mut index = 0u64;
        while !flag.load(Ordering::Relaxed) {
            std::fs::remove_file(&alias).ok();
            if std::fs::hard_link(&blob_c, &alias).is_ok() {
                std::fs::rename(
                    &alias,
                    sweep_c.join(format!("f{:02}.txt", index % ENTRY_COUNT)),
                )
                .ok();
            }
            index += 1;
            std::thread::yield_now();
        }
    });

    for _ in 0..RECOVERIES {
        let outcome =
            recover(&store, ID, Some(&out), false, &policy, false).expect("recovery runs");
        assert!(
            outcome.exit_code == 0 || outcome.exit_code == 1,
            "exit {}",
            outcome.exit_code
        );
    }
    stop.store(true, Ordering::Relaxed);
    attacker.join().expect("attacker thread");

    // Joined: the tree is quiescent for these assertions. The blob's inode
    // kept its 0o444 mode and its bytes across all 50 × 60 swap windows.
    assert_eq!(
        std::fs::metadata(&blob_path).unwrap().permissions().mode() & 0o7777,
        0o444,
        "a chmod landed on the store blob's inode"
    );
    assert_eq!(std::fs::read(&blob_path).unwrap(), blob_bytes);
    assert_eq!(
        common::tree_snapshot(&store),
        store_tree,
        "the source store was mutated"
    );
    // The honest outcome is intact too: one quiesced recovery (no live
    // attacker — the last swap could have landed after the final raced
    // recovery) republishes every entry with its manifest mode (0o640).
    let outcome = recover(&store, ID, Some(&out), false, &policy, false).expect("final recovery");
    assert_eq!(outcome.exit_code, 0, "{:?}", outcome.receipt);
    for index in 0..ENTRY_COUNT {
        let published = sweep.join(format!("f{index:02}.txt"));
        assert_eq!(std::fs::read(&published).unwrap(), blob_bytes);
        assert_eq!(
            std::fs::metadata(&published).unwrap().permissions().mode() & 0o7777,
            0o640,
            "{:?}",
            published
        );
    }
}

use std::path::PathBuf;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::recover;
use checkpoint_recover::store::StoreRoot;

use super::common::{build_valid_record, mint_record, put_blob, put_manifest, put_record, TempDir};
use super::support::{run_bin, store_args, CONTENT_BUDGET, MANIFEST_BUDGET, RECORD_BUDGET};

// ---------------------------------------------------------------------------
// Calibrated role budgets: below and AT pass, ABOVE refuses typed and names
// the operator override.
// ---------------------------------------------------------------------------

/// A cryptographically valid canonical record of EXACTLY `exact` bytes (the
/// pad rides in an unknown key). Returns `(id, canonical_json)`.
pub(super) fn sized_valid_record(exact: usize, seed: &str) -> (String, String) {
    let (_, base) = build_valid_record(
        "2026-08-21T02:00:01.000Z",
        JsonObject::new(),
        None,
        &[("pad", JsonValue::from(""))],
    );
    let pad_len = exact
        .checked_sub(base.len())
        .expect("size above the skeleton");
    assert!(seed.len() <= pad_len, "seed longer than pad");
    let pad = format!("{seed}{}", "r".repeat(pad_len - seed.len()));
    let (id, json) = build_valid_record(
        "2026-08-21T02:00:01.000Z",
        JsonObject::new(),
        None,
        &[("pad", JsonValue::from(pad))],
    );
    assert_eq!(json.len(), exact, "exact byte length");
    (id, json)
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
    let (id, json) = sized_valid_record(bytes, "b");
    put_record(&store, &id, &json);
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
fn store_with_sized_manifest(manifest_bytes: usize) -> (TempDir, PathBuf, String) {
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
    let id = mint_record(&store, &manifest_hash);
    (dir, store, id)
}

#[test]
fn manifest_budget_below_and_at_pass_above_refuses_naming_the_override() {
    // Below and AT the calibrated files-manifest budget, the bounded read
    // succeeds (the read layer is the budget's boundary; parse of a small
    // manifest through the full pipeline is covered everywhere else).
    for size in [MANIFEST_BUDGET - 1, MANIFEST_BUDGET] {
        let (_dir, store, _id) = store_with_sized_manifest(size);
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
    // ABOVE: typed refusal naming the operator override — the fstat
    // gate refuses before a byte moves.
    let (_dir, store, id) = store_with_sized_manifest(MANIFEST_BUDGET + 1);
    let err = recover(&store, &id, None, false, &BudgetPolicy::new(), false).unwrap_err();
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
fn store_with_sized_blob(content_bytes: usize) -> (TempDir, PathBuf, String) {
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
    let id = mint_record(&store, &manifest);
    (dir, store, id)
}

#[test]
fn content_blob_budget_below_and_at_pass_above_refuses_naming_the_override() {
    // The blob's address is the sha256 of `size` 0x78 bytes — recompute it
    // rather than trusting the fixture layout.
    let content_hash = |size: usize| checkpoint_format::sha256_hex(&vec![b'x'; size]);
    // Below and AT the calibrated files-content budget, the bounded
    // streaming read serves and verifies the bytes.
    for size in [CONTENT_BUDGET - 1, CONTENT_BUDGET] {
        let (_dir, store, _id) = store_with_sized_blob(size);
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
    let (_dir, store, id) = store_with_sized_blob(CONTENT_BUDGET + 1);
    let outcome = recover(&store, &id, None, false, &BudgetPolicy::new(), false).unwrap();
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

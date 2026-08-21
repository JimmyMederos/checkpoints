//! F-6 budget calibration regressions, end to end through the real binary.
//!
//! Three laws, each pinned by a test below:
//!
//! 1. A valid member ABOVE the old PROPOSED defaults (store-config/record
//!    1 MiB, head 64 KiB) but within the CALIBRATED bounds reads and
//!    reconstructs under defaults — the F-6 asymmetry ("intact to verify,
//!    unreadable to salvage") is closed.
//! 2. A valid member above the CALIBRATED bound is a typed cannot-tell
//!    whose detail NAMES the operator override path — never damage, never a
//!    dead end.
//! 3. The operator raise (`--budget <role>=<bytes>` or
//!    `CHECKPOINT_RS_BUDGET_OVERRIDES`) admits that same member, through
//!    report AND reconstruct.
//!
//! The members are minted with checkpoint-format primitives exactly as the
//! JS oracle probe minted them (pad field, re-derived id/integrity), so
//! "valid" is proven by construction, not by assertion.

mod support;

use checkpoint_format::records::{compute_id, compute_integrity};
use checkpoint_format::{canonicalize, parse_json, stamp_config, JsonObject, JsonValue};
use support::*;

/// Mint an authentic record whose canonical bytes exceed `pad` size. The pad
/// rides in an unknown top-level key: record verification is id + integrity
/// over the canonical form, and unknown keys round-trip (the JS engine reads
/// the same bytes fine — probe evidence in the lane report).
fn mint_padded_record(pad: usize) -> JsonObject {
    let mut record = mint_record("2026-01-05T00:00:00.000Z", vec![], JsonObject::new());
    record.set("probe_pad", JsonValue::from("r".repeat(pad)));
    let id = compute_id(&record).unwrap();
    record.set("id", JsonValue::from(id.as_str()));
    record.set("short_serial", JsonValue::from(&id.as_str()[..8]));
    let integrity = compute_integrity(&record).unwrap();
    record.set("integrity", JsonValue::from(integrity.as_str()));
    record
}

/// A minimal store holding one padded record, with the head graph pointing
/// at it (so reachability is exercised, not just the scan).
fn store_with_padded_record(pad: usize) -> (TempDir, String) {
    let dir = TempDir::new("budget-record");
    write_config(dir.path());
    let record = mint_padded_record(pad);
    let id = record_id(&record);
    write_record(dir.path(), &record);
    write_head(dir.path(), "main", &id, false);
    write_current_head(dir.path(), "main");
    (dir, id)
}

/// Re-stamp the minted store.json with a pad key (integrity recomputed —
/// the same mint the adversarial review's F-6 repro and the JS probe used).
fn pad_config(root: &std::path::Path, pad: usize) {
    let path = root.join("store.json");
    let text = std::fs::read_to_string(&path).unwrap();
    let parsed = parse_json(&text).unwrap();
    let mut config = parsed.as_object().cloned().unwrap();
    config.set("probe_pad", JsonValue::from("c".repeat(pad)));
    let stamped = stamp_config(&config).unwrap();
    std::fs::write(&path, canonicalize(&JsonValue::Object(stamped)).unwrap()).unwrap();
}

/// Append one giant VALID journal row (a `kind:"command"` row with no
/// snapshot keys roots nothing, so the store stays intact once read).
fn append_giant_journal_line(root: &std::path::Path, pad: usize) {
    let row = format!(
        "{{\"seq\":1,\"ts\":\"2026-01-05T00:00:00.000Z\",\"kind\":\"command\",\"command\":\"probe\",\"probe_pad\":\"{}\"}}",
        "j".repeat(pad)
    );
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("journal.jsonl"))
        .unwrap();
    writeln!(file, "{row}").unwrap();
}

/// `JsonValue` has no `get`; drill through objects by key.
fn at<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|o| o.get(key))
}

const OLD_STORE_CONFIG: usize = 1024 * 1024; // the pre-calibration PROPOSED default
const OLD_RECORD: usize = 1024 * 1024;
const CALIBRATED_RECORD: usize = 4 * 1024 * 1024;
const CALIBRATED_STORE_CONFIG: usize = 4 * 1024 * 1024;
const CALIBRATED_JOURNAL_LINE: usize = 16 * 1024 * 1024;

// -- law 1: above the OLD default, within calibrated bounds — reads ---------

#[test]
fn record_above_old_default_within_calibrated_reads_and_reconstructs() {
    let (store, id) = store_with_padded_record(OLD_RECORD + 512 * 1024); // ~1.5 MiB
    let (code, report) = run_binary(store.path(), None);
    assert_eq!(code, 0, "report: {report:?}");
    assert_eq!(
        at(&report, "verdict").and_then(JsonValue::as_str),
        Some("intact")
    );
    let records = at(&report, "records")
        .and_then(JsonValue::as_object)
        .and_then(|r| r.get("list"))
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(records.len(), 1);
    let row = records[0].as_object().unwrap();
    assert_eq!(
        row.get("state").and_then(JsonValue::as_str),
        Some("authentic")
    );
    assert_eq!(row.get("id").and_then(JsonValue::as_str), Some(id.as_str()));

    // The reconstruct leg: the oversized member is copied into the new
    // store, and the reconstruction re-assesses intact.
    let dest = TempDir::new("budget-record-dest");
    let dest_path = dest.path().join("out");
    let (code, report) = run_binary(store.path(), Some(&dest_path));
    assert_eq!(code, 0, "report: {report:?}");
    assert_eq!(
        at(&report, "receipt")
            .and_then(JsonValue::as_object)
            .and_then(|r| r.get("excluded_count"))
            .and_then(JsonValue::as_int),
        Some(0)
    );
    let (code, _) = run_binary(&dest_path, None);
    assert_eq!(code, 0, "reconstructed store must assess intact");
}

#[test]
fn config_above_old_default_within_calibrated_is_authentic() {
    let (store, _) = store_with_padded_record(0);
    pad_config(store.path(), OLD_STORE_CONFIG + 512 * 1024); // ~1.5 MiB config
    let (code, report) = run_binary(store.path(), None);
    assert_eq!(code, 0, "report: {report:?}");
    let config = at(&report, "config")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(
        config.get("state").and_then(JsonValue::as_str),
        Some("authentic")
    );
}

// -- law 2: above the CALIBRATED bound — typed refusal naming the override --

#[test]
fn record_over_calibrated_default_is_cannot_tell_naming_the_override() {
    let (store, _) = store_with_padded_record(CALIBRATED_RECORD + 256 * 1024); // ~4.25 MiB
    let (code, report) = run_binary(store.path(), None);
    assert_eq!(code, 3, "cannot-tell, never damage: {report:?}");
    let records = at(&report, "records")
        .and_then(JsonValue::as_object)
        .and_then(|r| r.get("list"))
        .and_then(JsonValue::as_array)
        .unwrap();
    let row = records[0].as_object().unwrap();
    assert_eq!(
        row.get("state").and_then(JsonValue::as_str),
        Some("unreadable")
    );
    assert_eq!(
        row.get("code").and_then(JsonValue::as_str),
        Some("fs/budget-exceeded")
    );
    let detail = row.get("detail").and_then(JsonValue::as_str).unwrap();
    assert!(
        detail.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
        "{detail}"
    );
    assert!(detail.contains("--budget record="), "{detail}");
}

#[test]
fn config_over_calibrated_default_is_cannot_tell_naming_the_override() {
    let (store, _) = store_with_padded_record(0);
    pad_config(store.path(), CALIBRATED_STORE_CONFIG + 256 * 1024);
    let (code, report) = run_binary(store.path(), None);
    assert_eq!(code, 3, "cannot-tell: {report:?}");
    let config = at(&report, "config")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(
        config.get("state").and_then(JsonValue::as_str),
        Some("unreadable")
    );
    assert_eq!(
        config.get("code").and_then(JsonValue::as_str),
        Some("fs/budget-exceeded")
    );
    let detail = config.get("detail").and_then(JsonValue::as_str).unwrap();
    assert!(
        detail.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
        "{detail}"
    );
    assert!(detail.contains("--budget store-config="), "{detail}");
}

#[test]
fn journal_line_over_calibrated_default_is_cannot_tell_naming_the_override() {
    let (store, _) = store_with_padded_record(0);
    append_giant_journal_line(store.path(), CALIBRATED_JOURNAL_LINE + 64 * 1024);
    let (code, report) = run_binary(store.path(), None);
    assert_eq!(code, 3, "cannot-tell: {report:?}");
    let journal = at(&report, "journal")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(
        journal.get("state").and_then(JsonValue::as_str),
        Some("unreadable")
    );
    assert_eq!(
        journal.get("code").and_then(JsonValue::as_str),
        Some("recover/journal-line-too-large")
    );
    let detail = journal.get("detail").and_then(JsonValue::as_str).unwrap();
    assert!(
        detail.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
        "{detail}"
    );
    assert!(detail.contains("--budget journal-line="), "{detail}");
}

// -- law 3: the operator raise admits the same member ------------------------

#[test]
fn operator_budget_flag_recovers_the_oversized_record() {
    let (store, id) = store_with_padded_record(CALIBRATED_RECORD + 256 * 1024);
    let dest = TempDir::new("budget-override-dest");
    let dest_path = dest.path().join("out");
    let (code, report) = run_binary_with(
        store.path(),
        Some(&dest_path),
        &["--budget", "record=8MiB"],
        &[],
    );
    assert_eq!(code, 0, "report: {report:?}");
    assert_eq!(
        at(&report, "verdict").and_then(JsonValue::as_str),
        Some("intact")
    );
    let records = at(&report, "records")
        .and_then(JsonValue::as_object)
        .and_then(|r| r.get("list"))
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(
        records[0]
            .as_object()
            .unwrap()
            .get("id")
            .and_then(JsonValue::as_str),
        Some(id.as_str())
    );
    // The reconstruct leg copied the oversized record: the destination
    // holds a member over the calibrated default BY CONSTRUCTION, so it
    // re-assesses intact under the same operator raise (and would refuse
    // typed under defaults — the bound never went away).
    let (code, _) = run_binary_with(&dest_path, None, &["--budget", "record=8MiB"], &[]);
    assert_eq!(code, 0, "reconstruction holds the oversized record");
    let (code, report) = run_binary(&dest_path, None);
    assert_eq!(code, 3, "default budgets still bound the copy: {report:?}");
}

#[test]
fn operator_budget_env_recovers_the_oversized_config() {
    let (store, _) = store_with_padded_record(0);
    pad_config(store.path(), CALIBRATED_STORE_CONFIG + 256 * 1024);
    let (code, report) = run_binary_with(
        store.path(),
        None,
        &[],
        &[("CHECKPOINT_RS_BUDGET_OVERRIDES", "store-config=8MiB")],
    );
    assert_eq!(code, 0, "report: {report:?}");
    assert_eq!(
        at(&report, "config")
            .and_then(JsonValue::as_object)
            .and_then(|c| c.get("state"))
            .and_then(JsonValue::as_str),
        Some("authentic")
    );
}

#[test]
fn operator_budget_flag_recovers_the_oversized_journal_line() {
    let (store, _) = store_with_padded_record(0);
    append_giant_journal_line(store.path(), CALIBRATED_JOURNAL_LINE + 64 * 1024);
    let (code, report) =
        run_binary_with(store.path(), None, &["--budget", "journal-line=32MiB"], &[]);
    assert_eq!(code, 0, "report: {report:?}");
    assert_eq!(
        at(&report, "journal")
            .and_then(JsonValue::as_object)
            .and_then(|j| j.get("state"))
            .and_then(JsonValue::as_str),
        Some("intact")
    );
}

#[test]
fn malformed_budget_flag_is_a_typed_usage_refusal() {
    let (store, _) = store_with_padded_record(0);
    let (code, report) = run_binary_with(store.path(), None, &["--budget", "record=lots"], &[]);
    assert_eq!(code, 2, "usage class: {report:?}");
    let error = at(&report, "error").and_then(JsonValue::as_object).unwrap();
    assert_eq!(
        error.get("code").and_then(JsonValue::as_str),
        Some("fs/budget-override-invalid")
    );
}

#[test]
fn malformed_budget_env_is_a_typed_usage_refusal_not_silence() {
    let (store, _) = store_with_padded_record(0);
    let (code, report) = run_binary_with(
        store.path(),
        None,
        &[],
        &[("CHECKPOINT_RS_BUDGET_OVERRIDES", "records=16MiB")],
    );
    assert_eq!(code, 2, "a malformed operator instruction is never ignored");
    let error = at(&report, "error").and_then(JsonValue::as_object).unwrap();
    assert_eq!(
        error.get("code").and_then(JsonValue::as_str),
        Some("fs/budget-override-invalid")
    );
}

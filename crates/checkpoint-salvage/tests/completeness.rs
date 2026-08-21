//! The completeness contract: a reconstruction succeeds only when every
//! planned member was published and copy-time reverified. A mutation that
//! lands AFTER the scan (deletion, replacement, corruption, journal damage)
//! must name its member in `receipt.incomplete_reasons`, mark the receipt
//! incomplete, and never exit 0 — whatever the scan verdict.
//!
//! These interleavings are library-driven because the CLI cannot mutate the
//! source between its scan and its copy.

mod support;

use std::path::Path;

use checkpoint_format::{canonicalize, JsonObject, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::StdRootedDir;
use checkpoint_salvage::reconstruct::{
    execute_reconstruction_with, plan_reconstruction, ReconstructAuthority, ReconstructionReceipt,
};
use checkpoint_salvage::report::{assess, exit_code};
use checkpoint_salvage::scan::scan_store;
use support::*;

type StdAuthority = ReconstructAuthority<checkpoint_fs::backend::std_impl::StdDir>;

fn record_rel(id: &str) -> String {
    format!("records/{}/{}.json", &id[..2], id)
}

fn blob_rel(hash: &str) -> String {
    format!("objects/{}/{}", &hash[..2], hash)
}

/// Scan and plan against the pristine store, apply the post-scan mutation,
/// then reconstruct — the exact interleaving the completeness law governs.
fn reconstruct_after(mutate: impl FnOnce(&Path, &str, &str)) -> (TempDir, ReconstructionReceipt) {
    let store = TempDir::new("completeness-store");
    let (id, content_hash) = mint_store(store.path());
    let root = StdRootedDir::open(store.path()).expect("open source");
    let plan = plan_reconstruction(&scan_store(&root));
    mutate(store.path(), &id, &content_hash);
    let dest = TempDir::new("completeness-dest");
    let authority = StdAuthority::acquire(dest.path()).expect("authority over empty dest");
    let receipt = execute_reconstruction_with(&plan, &root, &authority, &BudgetPolicy::new())
        .expect("reconstruction executes (skips, never fails, on raced members)");
    (store, receipt)
}

/// The process exit law, evaluated against a fresh report of the (mutated)
/// store carrying this receipt.
fn exit_code_with(store: &TempDir, receipt: ReconstructionReceipt) -> u8 {
    let root = StdRootedDir::open(store.path()).expect("open source");
    let mut report = assess(&root, store.path());
    report.receipt = Some(receipt);
    exit_code(&report)
}

fn assert_incomplete_naming(receipt: &ReconstructionReceipt, member: &str) {
    assert!(!receipt.complete, "receipt must be incomplete: {receipt:?}");
    let reasons = receipt.incomplete_reasons.join("\n");
    assert!(
        reasons.contains(member),
        "incomplete reasons must name {member}:\n{reasons}"
    );
}

#[test]
fn member_deleted_after_scan_is_named_and_incomplete() {
    let mut deleted_rel = String::new();
    let (store, receipt) = reconstruct_after(|path, id, _| {
        deleted_rel = record_rel(id);
        std::fs::remove_file(path.join(record_rel(id))).expect("delete record");
    });
    assert_incomplete_naming(&receipt, &deleted_rel);
    assert_eq!(exit_code_with(&store, receipt), 1);
}

#[test]
fn member_replaced_with_different_valid_record_is_named_and_incomplete() {
    let mut replaced_rel = String::new();
    let (store, receipt) = reconstruct_after(|path, id, _| {
        replaced_rel = record_rel(id);
        let other = mint_record("2026-01-06T00:00:00.000Z", vec![], JsonObject::new());
        assert_ne!(record_id(&other), id, "the replacement must differ");
        let text = canonicalize(&JsonValue::Object(other)).expect("canonical bytes");
        write_member(path, &record_rel(id), text.as_bytes());
    });
    assert_incomplete_naming(&receipt, &replaced_rel);
    assert_eq!(exit_code_with(&store, receipt), 1);
}

#[test]
fn member_corrupted_after_scan_is_named_and_incomplete() {
    let mut corrupted_rel = String::new();
    let (store, receipt) = reconstruct_after(|path, id, _| {
        corrupted_rel = record_rel(id);
        write_member(path, &record_rel(id), b"{{{ not json\n");
    });
    assert_incomplete_naming(&receipt, &corrupted_rel);
    assert_eq!(exit_code_with(&store, receipt), 1);
}

#[test]
fn blob_corrupted_after_scan_is_named_and_incomplete() {
    let mut corrupted_rel = String::new();
    let (store, receipt) = reconstruct_after(|path, _, content_hash| {
        corrupted_rel = blob_rel(content_hash);
        write_member(path, &blob_rel(content_hash), b"corrupted blob bytes\n");
    });
    assert_incomplete_naming(&receipt, &corrupted_rel);
    assert_eq!(exit_code_with(&store, receipt), 1);
}

#[test]
fn journal_mutated_after_scan_is_named_and_incomplete() {
    let (store, receipt) = reconstruct_after(|path, id, _| {
        // A torn INTERIOR line: the file was rewritten, so republication
        // must refuse the journal wholesale at copy time.
        let mut text = String::new();
        text.push_str(
            &canonicalize(&JsonValue::Object(journal_row(1, "main", id))).expect("row 1"),
        );
        text.push('\n');
        text.push_str("{torn-interior\n");
        text.push_str(
            &canonicalize(&JsonValue::Object(journal_row(2, "main", id))).expect("row 2"),
        );
        text.push('\n');
        write_member(path, "journal.jsonl", text.as_bytes());
    });
    assert_incomplete_naming(&receipt, "journal.jsonl");
    assert_eq!(exit_code_with(&store, receipt), 1);
}

#[test]
fn untouched_store_reconstructs_complete_and_exits_zero() {
    let (store, receipt) = reconstruct_after(|_, _, _| {});
    assert!(
        receipt.complete,
        "pristine reconstruction must be complete: {:?}",
        receipt.incomplete_reasons
    );
    assert!(receipt.incomplete_reasons.is_empty());
    assert_eq!(exit_code_with(&store, receipt), 0);
}

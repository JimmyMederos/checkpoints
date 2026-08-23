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
use checkpoint_fs::PlatformRootedDir;
use checkpoint_salvage::reconstruct::{
    execute_reconstruction_with, plan_reconstruction, ReconstructAuthority, ReconstructionReceipt,
};
use checkpoint_salvage::report::{assess, exit_code};
use checkpoint_salvage::scan::scan_store;
use support::*;

type StdAuthority = ReconstructAuthority<checkpoint_fs::PlatformDir>;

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
    let root = PlatformRootedDir::open(store.path()).expect("open source");
    let plan = plan_reconstruction(&scan_store(&root));
    mutate(store.path(), &id, &content_hash);
    let dest = TempDir::new("completeness-dest");
    let authority = StdAuthority::acquire(dest.path()).expect("authority over empty dest");
    let receipt = execute_reconstruction_with(&plan, &root, &authority, &BudgetPolicy::new())
        .expect("reconstruction executes (skips, never fails, on raced members)");
    (store, receipt)
}

/// [`reconstruct_after`] with a `prepare` step that shapes the store BEFORE
/// the scan — the journal drills below scan a two-row journal, then mutate.
fn reconstruct_prepared_after(
    prepare: impl FnOnce(&Path, &str),
    mutate: impl FnOnce(&Path, &str),
) -> (TempDir, ReconstructionReceipt) {
    let store = TempDir::new("completeness-store");
    let (id, _) = mint_store(store.path());
    prepare(store.path(), &id);
    let root = PlatformRootedDir::open(store.path()).expect("open source");
    let plan = plan_reconstruction(&scan_store(&root));
    mutate(store.path(), &id);
    let dest = TempDir::new("completeness-dest");
    let authority = StdAuthority::acquire(dest.path()).expect("authority over empty dest");
    let receipt = execute_reconstruction_with(&plan, &root, &authority, &BudgetPolicy::new())
        .expect("reconstruction executes (skips, never fails, on raced members)");
    (store, receipt)
}

/// The process exit law, evaluated against a fresh report of the (mutated)
/// store carrying this receipt.
fn exit_code_with(store: &TempDir, receipt: ReconstructionReceipt) -> u8 {
    let root = PlatformRootedDir::open(store.path()).expect("open source");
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

// ---------------------------------------------------------------------------
// Journal witness drills (Gate-1 re-review D1): republication is pinned to
// the scan-time witness — row count + digest of the exact republish
// payload. Degradation that stays within State::Intact is still a mutation
// after scan: the journal is named, nothing is published, exit is 1.
// ---------------------------------------------------------------------------

/// Prepare: a two-row journal, scanned intact.
fn two_row_journal(path: &Path, id: &str) {
    write_journal(
        path,
        &[journal_row(1, "main", id), journal_row(2, "main", id)],
    );
}

fn assert_journal_not_published(receipt: &ReconstructionReceipt) {
    assert!(
        !receipt
            .written
            .iter()
            .any(|(path, _)| path == "journal.jsonl"),
        "a mutated journal must not be published: {:?}",
        receipt.written
    );
}

#[test]
fn journal_prefix_truncated_after_scan_is_named_and_incomplete() {
    let (store, receipt) = reconstruct_prepared_after(
        two_row_journal,
        // Two scan-witnessed rows shrink to a valid one-row Intact prefix.
        |path, id| write_journal(path, &[journal_row(1, "main", id)]),
    );
    assert_incomplete_naming(&receipt, "journal.jsonl");
    let reasons = receipt.incomplete_reasons.join("\n");
    assert!(reasons.contains("witnessed 2 rows"), "{reasons}");
    assert!(reasons.contains("observed 1 rows"), "{reasons}");
    assert_journal_not_published(&receipt);
    assert_eq!(exit_code_with(&store, receipt), 1);
}

#[test]
fn journal_emptied_after_scan_is_named_and_incomplete() {
    let (store, receipt) = reconstruct_prepared_after(two_row_journal, |path, _| {
        // Zeroed at copy time: an empty journal re-scans as Intact, so only
        // the witness catches it.
        write_member(path, "journal.jsonl", b"");
    });
    assert_incomplete_naming(&receipt, "journal.jsonl");
    let reasons = receipt.incomplete_reasons.join("\n");
    assert!(reasons.contains("observed 0 rows"), "{reasons}");
    assert_journal_not_published(&receipt);
    assert_eq!(exit_code_with(&store, receipt), 1);
}

#[test]
fn journal_grown_after_scan_is_named_and_incomplete() {
    let (store, receipt) = reconstruct_prepared_after(
        two_row_journal,
        // A third valid row appended after the scan: republication must
        // never carry rows the scan never witnessed.
        |path, id| {
            write_journal(
                path,
                &[
                    journal_row(1, "main", id),
                    journal_row(2, "main", id),
                    journal_row(3, "main", id),
                ],
            );
        },
    );
    assert_incomplete_naming(&receipt, "journal.jsonl");
    let reasons = receipt.incomplete_reasons.join("\n");
    assert!(reasons.contains("observed 3 rows"), "{reasons}");
    assert_journal_not_published(&receipt);
    assert_eq!(exit_code_with(&store, receipt), 1);
}

#[test]
fn torn_tail_after_scan_still_republishes_complete() {
    // The tolerated shape must survive the witness: a torn TAIL appearing
    // after the scan is dropped, the witnessed intact rows republish, the
    // receipt stays complete. The witness digest excludes the torn tail.
    let (store, receipt) = reconstruct_prepared_after(two_row_journal, |path, id| {
        let mut text = String::new();
        for seq in [1, 2] {
            text.push_str(
                &canonicalize(&JsonValue::Object(journal_row(seq, "main", id))).expect("row"),
            );
            text.push('\n');
        }
        text.push_str("{torn-tail");
        write_member(path, "journal.jsonl", text.as_bytes());
    });
    assert!(
        receipt.complete,
        "torn-tail-only difference must stay tolerated: {:?}",
        receipt.incomplete_reasons
    );
    assert!(receipt.journal_torn_tail_dropped);
    assert_eq!(receipt.journal_rows, 2);
    assert!(
        receipt
            .written
            .iter()
            .any(|(path, _)| path == "journal.jsonl"),
        "the witnessed rows must republish: {:?}",
        receipt.written
    );
    assert_eq!(exit_code_with(&store, receipt), 0);
}

//! Hostile-store tests for the rooted read path.
//!
//! The review's three repros — a symlinked record file opened and parsed, a
//! symlinked `records/` directory verified on outside bytes, a symlinked
//! journal swallowed as a torn tail — plus the budget half: oversized
//! record/head/journal-line reads refuse typed `fs/budget-exceeded` instead
//! of reading unbounded. All assertions are at the reader level; the
//! downstream verdict classification of these refusals is the integrity
//! lane's surface.

mod common;

use std::path::{Path, PathBuf};

use checkpoint_format::{JsonObject, JsonValue, RecordId};
use checkpoint_history::{HeadStoreReader, JournalReader, RecordStoreReader};

use common::{mint_record, paths_of, temp_store, write_head};

/// A directory OUTSIDE the store root (a sibling in the temp dir).
// Windows-target builds compile this Linux-focused hostile suite but
// never reach its unix-only helper — dead-code there is expected (review F6).
#[cfg_attr(windows, allow(dead_code))]
fn outside_dir(root: &Path, tag: &str) -> checkpoint_testdir::TestDir {
    let dir = root.parent().unwrap().join(format!(
        "ckpt-history-hostile-{tag}-{}-{}-{}",
        std::process::id(),
        {
            // The clock alone is not unique (a coarse Windows timer gives two
            // parallel tests the same reading); this counter is.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        },
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    checkpoint_testdir::TestDir::adopt(dir)
}

fn code_of(err: &checkpoint_history::Error) -> String {
    err.code_string()
}

/// repro 1: a record file replaced by a symlink out of the root was
/// opened, read, and parsed. Now it is a typed refusal, never followed.
#[cfg(unix)]
#[test]
fn symlinked_record_file_is_refused_not_followed() {
    let root = temp_store("record-link");
    let paths = paths_of(&root);
    let minted = mint_record(
        &paths,
        "2026-01-01T00:00:00.000Z",
        &[],
        JsonObject::new(),
        "a",
    );
    let id = RecordId::new(minted.id.clone()).unwrap();
    let record_path = paths
        .records_dir
        .join(&minted.id[..2])
        .join(format!("{}.json", minted.id));

    let outside = outside_dir(&root, "record-target");
    let outside_file = outside.join("outside.json");
    std::fs::write(&outside_file, b"{\"not\":\"this store\"}").unwrap();
    std::fs::remove_file(&record_path).unwrap();
    std::os::unix::fs::symlink(&outside_file, &record_path).unwrap();

    let records = RecordStoreReader::new(&paths.records_dir);
    let err = records.read(&id).unwrap_err();
    assert_eq!(code_of(&err), "fs/type-mismatch", "read must refuse typed");
    let err = records.has(&id).unwrap_err();
    assert_eq!(code_of(&err), "fs/type-mismatch", "has must refuse typed");
}

/// repro 2: the whole `records/` directory symlinked to an outside copy
/// verified "intact" on outside bytes. Now the walk refuses typed.
#[cfg(unix)]
#[test]
fn symlinked_records_directory_is_refused_not_read() {
    let root = temp_store("records-dir-link");
    let paths = paths_of(&root);
    mint_record(
        &paths,
        "2026-01-01T00:00:00.000Z",
        &[],
        JsonObject::new(),
        "a",
    );

    let outside = outside_dir(&root, "records-target");
    let outside_records = outside.join("records");
    std::fs::rename(&paths.records_dir, &outside_records).unwrap();
    std::os::unix::fs::symlink(&outside_records, &paths.records_dir).unwrap();

    let records = RecordStoreReader::new(&paths.records_dir);
    let err = records.list_ids().unwrap_err();
    assert_eq!(code_of(&err), "fs/type-mismatch", "list must refuse typed");
}

/// repro 3: a symlinked `journal.jsonl` pointing at one-line outside
/// garbage was read through the link and swallowed as a torn tail (journal
/// "intact", 0 entries). Now it is a typed refusal.
#[cfg(unix)]
#[test]
fn symlinked_journal_is_refused_not_swallowed_as_torn_tail() {
    let root = temp_store("journal-link");
    let outside = outside_dir(&root, "journal-target");
    let outside_journal = outside.join("journal.jsonl");
    std::fs::write(&outside_journal, b"this is not a journal line").unwrap();
    std::os::unix::fs::symlink(&outside_journal, root.join("journal.jsonl")).unwrap();

    let journal = JournalReader::new(&root);
    let err = journal.scan().unwrap_err();
    assert_eq!(code_of(&err), "fs/type-mismatch", "scan must refuse typed");
}

/// A symlinked `current-head.json` is likewise refused, never followed.
#[cfg(unix)]
#[test]
fn symlinked_current_head_is_refused() {
    let root = temp_store("current-link");
    let paths = paths_of(&root);
    let minted = mint_record(
        &paths,
        "2026-01-01T00:00:00.000Z",
        &[],
        JsonObject::new(),
        "a",
    );
    write_head(
        &paths,
        "main",
        &minted.id,
        false,
        None,
        "2026-01-01T00:00:00.000Z",
    );

    let outside = outside_dir(&root, "current-target");
    let outside_file = outside.join("current-head.json");
    std::fs::write(&outside_file, b"{\"name\":\"main\"}").unwrap();
    std::os::unix::fs::symlink(&outside_file, &paths.current_file).unwrap();

    let heads = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    let err = heads.current().unwrap_err();
    assert_eq!(
        code_of(&err),
        "fs/type-mismatch",
        "current must refuse typed"
    );
}

/// a record past the 1 MiB record budget refuses typed
/// `fs/budget-exceeded` (role `record`) instead of reading unbounded.
/// the bound is the CALIBRATED 4 MiB (was the PROPOSED 1 MiB), and the
/// refusal names the operator override path.
#[test]
fn oversized_record_read_refuses_budget_exceeded() {
    let root = temp_store("record-budget");
    let paths = paths_of(&root);
    let minted = mint_record(
        &paths,
        "2026-01-01T00:00:00.000Z",
        &[],
        JsonObject::new(),
        "a",
    );
    let id = RecordId::new(minted.id.clone()).unwrap();
    let record_path = paths
        .records_dir
        .join(&minted.id[..2])
        .join(format!("{}.json", minted.id));
    // Oversized bytes: the budget refuses from the handle's measured size
    // BEFORE a byte is read, so the content never reaches the parser.
    std::fs::write(&record_path, vec![b'x'; 4 * 1024 * 1024 + 1]).unwrap();

    let records = RecordStoreReader::new(&paths.records_dir);
    let err = records.read(&id).unwrap_err();
    assert_eq!(code_of(&err), "fs/budget-exceeded");
    match &err {
        checkpoint_history::Error::Checkpoint(e) => {
            assert_eq!(
                e.detail.get("role").and_then(JsonValue::as_str),
                Some("record")
            );
            // the refusal names the override path.
            assert!(
                e.message.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
                "{}",
                e.message
            );
            assert!(e.detail.get("override").is_some());
        }
        other => panic!("expected a typed refusal, got {other}"),
    }
    // Presence is a metadata probe, not a read: still answerable.
    assert!(records.has(&id).unwrap());
}

/// a record above the OLD 1 MiB default but within the calibrated
/// 4 MiB bound reads fine under defaults (an earlier implementation read
/// records whole, so the Rust reader must not refuse what verify calls
/// intact).
#[test]
fn record_above_old_default_within_calibrated_bound_reads() {
    let root = temp_store("record-calibrated");
    let paths = paths_of(&root);
    let minted = mint_record(
        &paths,
        "2026-01-01T00:00:00.000Z",
        &[],
        JsonObject::new(),
        "a",
    );
    let id = RecordId::new(minted.id.clone()).unwrap();
    let record_path = paths
        .records_dir
        .join(&minted.id[..2])
        .join(format!("{}.json", minted.id));
    // Well-formed JSON padded past the old 1 MiB default (content will fail
    // verification — that is a statement about the bytes, reached only AFTER
    // the budget admits the read, which is the point under test).
    let mut bytes = b"{\"pad\":\"".to_vec();
    bytes.extend_from_slice(&vec![b'x'; 1024 * 1024]);
    bytes.extend_from_slice(b"\"}");
    std::fs::write(&record_path, bytes).unwrap();
    let records = RecordStoreReader::new(&paths.records_dir);
    let err = records.read(&id).unwrap_err();
    assert_ne!(
        code_of(&err),
        "fs/budget-exceeded",
        "within calibrated bounds the budget must not bite: {err}"
    );
}

/// a head file past the head budget refuses typed. the bound is
/// the CALIBRATED 2 MiB (was the PROPOSED 64 KiB).
#[test]
fn oversized_head_read_refuses_budget_exceeded() {
    let root = temp_store("head-budget");
    let paths = paths_of(&root);
    let minted = mint_record(
        &paths,
        "2026-01-01T00:00:00.000Z",
        &[],
        JsonObject::new(),
        "a",
    );
    write_head(
        &paths,
        "main",
        &minted.id,
        false,
        None,
        "2026-01-01T00:00:00.000Z",
    );
    std::fs::write(
        paths.heads_dir.join("main.json"),
        vec![b'x'; 2 * 1024 * 1024 + 1],
    )
    .unwrap();

    let heads = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    let err = heads.read("main").unwrap_err();
    assert_eq!(code_of(&err), "fs/budget-exceeded");
}

/// the journal budget is PER LINE (§8: "stream per line; 16 MiB per
/// line"): one 16 MiB+1 line refuses typed `fs/budget-exceeded`
/// (role `journal-line`) without buffering the hostile line whole.
#[test]
fn oversized_journal_line_refuses_budget_exceeded() {
    let root = temp_store("journal-budget");
    std::fs::write(root.join("journal.jsonl"), vec![b'x'; 16 * 1024 * 1024 + 1]).unwrap();

    let journal = JournalReader::new(&root);
    let err = journal.scan().unwrap_err();
    assert_eq!(code_of(&err), "fs/budget-exceeded");
    match &err {
        checkpoint_history::Error::Checkpoint(e) => {
            assert_eq!(
                e.detail.get("role").and_then(JsonValue::as_str),
                Some("journal-line")
            );
        }
        other => panic!("expected a typed refusal, got {other}"),
    }
}

/// Absent is an answer (C8): a store root that does not exist reads as
/// absent at every member, exactly as the raw-path reads answered ENOENT —
/// never an error, never a mint.
#[test]
fn absent_store_root_reads_as_absent_everywhere() {
    let root = std::env::temp_dir().join(format!(
        "ckpt-history-hostile-absent-{}-{}-{}",
        std::process::id(),
        {
            // The clock alone is not unique (a coarse Windows timer gives two
            // parallel tests the same reading); this counter is.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        },
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    // Never created.
    let paths = paths_of(&root);
    let records = RecordStoreReader::new(&paths.records_dir);
    assert_eq!(records.list_ids().unwrap(), Vec::<String>::new());
    let id64 = "ab".repeat(32);
    let err = records
        .read(&RecordId::new(id64.clone()).unwrap())
        .unwrap_err();
    assert_eq!(code_of(&err), "record/missing");
    let heads = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    assert_eq!(heads.list().unwrap(), Vec::<JsonValue>::new());
    assert!(!heads.exists("main").unwrap());
    assert_eq!(
        heads.current().unwrap(),
        checkpoint_history::CurrentHead::Absent
    );
    let journal = JournalReader::new(&root);
    let scan = journal.scan().unwrap();
    assert!(scan.rows.is_empty() && scan.torn.is_none());
}

/// Control: an ordinary store still reads through the rooted path —
/// journal, records, and heads all answer as before.
#[test]
fn ordinary_store_reads_through_the_rooted_path() {
    let root = temp_store("rooted-control");
    let paths = paths_of(&root);
    let minted = mint_record(
        &paths,
        "2026-01-01T00:00:00.000Z",
        &[],
        JsonObject::new(),
        "a",
    );
    write_head(
        &paths,
        "main",
        &minted.id,
        false,
        None,
        "2026-01-01T00:00:00.000Z",
    );
    common::write_current(&paths, "main", "2026-01-01T00:00:00.000Z");
    common::write_journal(
        &root,
        &[common::journal_row(
            1,
            "2026-01-01T00:00:00.000Z",
            "command",
            Some("save"),
            "save main",
            JsonValue::Null,
            JsonValue::Null,
        )],
    );

    let records = RecordStoreReader::new(&paths.records_dir);
    let id = RecordId::new(minted.id.clone()).unwrap();
    assert_eq!(records.read(&id).unwrap().id().as_str(), minted.id);
    let heads = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    assert!(heads.exists("main").unwrap());
    assert_eq!(
        heads.current().unwrap(),
        checkpoint_history::CurrentHead::Name(JsonValue::from("main"))
    );
    let journal = JournalReader::new(&root);
    assert_eq!(journal.scan().unwrap().rows.len(), 1);
}

/// H129: a valid record Y copied to X's filename verifies on its own (both
/// hashes are over Y's content), so a read that checks only self-consistency
/// served Y as X. The read is bound to the id it was asked for: a typed
/// `record/misfiled` refusal naming both ids, from `read` and
/// `read_if_present` alike.
#[test]
fn a_record_filed_under_another_id_is_refused_not_served() {
    let root = temp_store("record-misfiled");
    let paths = paths_of(&root);
    let x = mint_record(
        &paths,
        "2026-01-01T00:00:00.000Z",
        &[],
        JsonObject::new(),
        "x",
    );
    let y = mint_record(
        &paths,
        "2026-01-02T00:00:00.000Z",
        &[],
        JsonObject::new(),
        "y",
    );
    let path_of = |id: &str| paths.records_dir.join(&id[..2]).join(format!("{id}.json"));
    std::fs::copy(path_of(&y.id), path_of(&x.id)).unwrap();

    let records = RecordStoreReader::new(&paths.records_dir);
    let x_id = RecordId::new(x.id.clone()).unwrap();
    let err = records.read(&x_id).unwrap_err();
    assert_eq!(code_of(&err), "record/misfiled");
    let checkpoint_history::Error::Checkpoint(refusal) = &err else {
        panic!("typed refusal: {err:?}");
    };
    assert_eq!(
        refusal.detail.get("id").and_then(JsonValue::as_str),
        Some(x.id.as_str())
    );
    assert_eq!(
        refusal.detail.get("found").and_then(JsonValue::as_str),
        Some(y.id.as_str())
    );
    let err = records.read_if_present(&x_id).unwrap_err();
    assert_eq!(code_of(&err), "record/misfiled");
    // The record at its own name still reads.
    let y_id = RecordId::new(y.id.clone()).unwrap();
    assert_eq!(records.read(&y_id).unwrap().id().as_str(), y.id);
}

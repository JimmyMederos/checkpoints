//! FAULT INJECTION AT THE JOURNAL-HEAL BOUNDARY
//! ("kill during journal heal must leave a parseable journal").
//!
//! The seam `journal:heal-rewritten-append-unwritten` sits after the synced
//! healed prefix is published and before the new row or directory sync. This suite:
//!
//! 1. builds a store with two saves, then TEARS the journal tail by hand;
//! 2. spawns THIS binary as the crash child running a real `checkpoint()`
//!    with the seam armed — the seam announces on stdout and aborts;
//! 3. reopens the wreckage through READ-side readers only and proves the
//!    post-mortem law: the journal is exactly the intact prefix (torn line
//!    gone, both rows parse, seq law holds), the store still ACCEPTS new
//!    writes, and no reachable checkpoint is lost;
//! 4. proves the production law: arming WITHOUT the allow flag runs the same
//!    append to completion, announcing nothing.
//!
//! Harness pattern: `harness = false`, this binary is also the crash child
//! (`crash_seams.rs` protocol). The child CAPTURES the spawner's arming,
//! builds the scenario disarmed, then re-arms exactly what was passed —
//! each death isolates precisely one window.

#![forbid(unsafe_code)]

use std::path::Path;
use std::process::Command;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::journal::JournalReader;
use checkpoint_store::{
    checkpoint, init_store, CheckpointArgs, Publisher, JOURNAL_HEAL_CRASH_POINT,
};

const FIXED_MS: u64 = 1_787_000_000_000;

use std::sync::Mutex;
static PROVEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn payload(tag: &str) -> JsonValue {
    JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(format!("{tag}.txt"))),
            ("kind", JsonValue::from("file")),
            ("size", JsonValue::Int(8)),
            ("hash", JsonValue::from("0".repeat(64))),
            ("mode", JsonValue::Int(0o644)),
        ]))]),
    )]))
}

fn save(root: &Path, tag: &str, ts: &str) {
    let publisher = Publisher::open(root).unwrap();
    checkpoint(
        &publisher,
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs::new(vec![("files".to_string(), payload(tag))], ts),
    )
    .unwrap();
}

/// Tear the journal tail EXACTLY as a mid-append death would leave it: a
/// partial final line after the intact rows.
fn tear_tail(root: &Path) {
    let file = root.join("journal.jsonl");
    let mut text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.ends_with('\n'),
        "setup expected newline-terminated journal"
    );
    text.push_str("{\"seq\":3,\"ts\":\"20X");
    std::fs::write(&file, text).unwrap();
}

fn setup(root: &Path) {
    init_store(root, "proj", "root", || FIXED_MS).unwrap();
    save(root, "a", "t1");
    save(root, "b", "t2");
}

/// The crash child: capture the spawner's arming EXACTLY, build the
/// scenario disarmed, then re-arm and run ONE appending verb. A torn tail
/// forces the heal rewrite, which is where the armed seam fires.
fn crash_child(root: &Path) {
    let allowed = std::env::var("CHECKPOINT_ALLOW_CRASH_POINTS").ok();
    let target = std::env::var("CHECKPOINT_CRASH_AT").ok();
    std::env::remove_var("CHECKPOINT_ALLOW_CRASH_POINTS");
    std::env::remove_var("CHECKPOINT_CRASH_AT");

    setup(root);
    tear_tail(root);

    if allowed.as_deref() == Some("1") {
        std::env::set_var("CHECKPOINT_ALLOW_CRASH_POINTS", "1");
    }
    if let Some(target) = target {
        std::env::set_var("CHECKPOINT_CRASH_AT", target);
    }
    save(root, "c", "t3");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 3 && args[1] == "--crash-child" {
        crash_child(Path::new(&args[2]));
        return;
    }
    harness();
}

fn harness() {
    let scratch =
        checkpoint_conformance::tempdir::TempDir::new("g3-crash-heal").expect("scratch dir");

    // -- THE KILL PROOF ---------------------------------------------------
    let root = scratch.path().join("killed");
    let out = Command::new(std::env::current_exe().unwrap())
        .arg("--crash-child")
        .arg(&root)
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", JOURNAL_HEAL_CRASH_POINT)
        .output()
        .expect("cannot spawn crash child");
    assert!(
        !out.status.success(),
        "the armed child must die at the heal seam; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout_text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        stdout_text.contains(&format!("CRASH-POINT {JOURNAL_HEAL_CRASH_POINT}")),
        "missing seam announce marker"
    );
    // EXECUTED-COVERAGE registration: proof = death AND
    // announcement asserted together.
    PROVEN
        .lock()
        .unwrap()
        .push(JOURNAL_HEAL_CRASH_POINT.to_string());

    // Post-mortem, INDEPENDENT reopen, read-side only.
    let scan = JournalReader::new(&root)
        .scan()
        .expect("journal must parse");
    assert!(scan.torn.is_none(), "healed journal carries no torn line");
    assert_eq!(scan.rows.len(), 2, "exactly the intact prefix survives");
    let seqs: Vec<i64> = scan
        .rows
        .iter()
        .map(|row| {
            row.as_object()
                .and_then(|o| o.get("seq"))
                .and_then(JsonValue::as_int)
                .unwrap_or(-1)
        })
        .collect();
    assert_eq!(seqs, vec![1, 2], "intact rows keep their seqs");

    // The store ACCEPTS new writes after the healed crash. The killed save
    // had already published its checkpoint, so the next save first completes
    // it (its journal row, exactly once) and then appends its own row on top.
    save(&root, "d", "t4");
    let after = JournalReader::new(&root).entries().expect("re-read");
    let seq = |row: &JsonValue| {
        row.as_object()
            .and_then(|o| o.get("seq"))
            .and_then(JsonValue::as_int)
    };
    let main_head = |row: &JsonValue, field: &str| {
        row.as_object()
            .and_then(|o| o.get("forward"))
            .and_then(JsonValue::as_object)
            .and_then(|o| o.get("heads"))
            .and_then(JsonValue::as_object)
            .and_then(|o| o.get("main"))
            .and_then(JsonValue::as_object)
            .and_then(|o| o.get(field))
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
    };
    assert_eq!(
        after.len(),
        4,
        "the interrupted save's row was completed, then the new one landed"
    );
    assert_eq!(
        after.iter().map(seq).collect::<Vec<_>>(),
        vec![Some(1), Some(2), Some(3), Some(4)],
        "seq counter survived the kill"
    );
    for pair in after.windows(2) {
        assert!(main_head(&pair[1], "checkpoint_id").is_some());
        assert_eq!(
            main_head(&pair[1], "previous_checkpoint_id"),
            main_head(&pair[0], "checkpoint_id"),
            "each row's checkpoint follows the one before it"
        );
    }

    // No reachable checkpoint lost.
    checkpoint_conformance::g3norm::reachability_proof(&root)
        .expect("reachability after kill-during-heal");

    // -- THE PRODUCTION LAW ----------------------------------------------
    let root = scratch.path().join("unarmed");
    let out = Command::new(std::env::current_exe().unwrap())
        .arg("--crash-child")
        .arg(&root)
        .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
        .env_remove("CHECKPOINT_CRASH_AT")
        .output()
        .expect("cannot spawn unarmed child");
    assert!(
        out.status.success(),
        "arming without the allow flag must run to completion: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("CRASH-POINT"),
        "no announce without BOTH env gates"
    );
    let rows = JournalReader::new(&root).entries().expect("journal");
    assert_eq!(rows.len(), 3, "unarmed append completed");

    // The executed-coverage law for THIS suite.
    let proven = PROVEN.lock().unwrap().clone();
    assert_eq!(
        proven,
        vec![JOURNAL_HEAL_CRASH_POINT.to_string()],
        "exactly one executed kill proof: the journal heal window"
    );
}

#![cfg(test)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_history::journal::JournalReader;

use super::*;
use crate::publish::Publisher;
use crate::save::{checkpoint, CheckpointArgs};
use crate::verbs::mutation::heads_store;
use crate::verbs::{fork, ForkArgs};

/// 2026-08-17T20:53:20.000Z — the shared deterministic clock.
const FIXED_MS: u64 = 1_787_000_000_000;

struct Store {
    root: PathBuf,
    _dir: checkpoint_testdir::TestDir,
}

impl Store {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-load-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        let dir = checkpoint_testdir::TestDir::adopt(&path);
        let root = path.join("store");
        crate::init_store(&root, "proj", "root", || FIXED_MS).unwrap();
        Store { root, _dir: dir }
    }

    fn publisher(&self) -> Publisher {
        Publisher::open(&self.root).unwrap()
    }

    fn journal_rows(&self) -> Vec<JsonValue> {
        JournalReader::new(&self.root).scan().unwrap().rows
    }

    fn current_name(&self) -> Option<String> {
        heads_store(&self.publisher(), || FIXED_MS)
            .current()
            .unwrap()
    }
}

fn payload(tag: &str) -> JsonValue {
    JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(format!("{tag}.txt"))),
            ("digest", JsonValue::from("deadbeef")),
        ]))]),
    )]))
}

fn save(store: &Store, tag: &str, ts: &str) -> crate::save::CheckpointReceipt {
    checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs::new(vec![("files".to_string(), payload(tag))], ts),
    )
    .unwrap()
}

fn save_env(store: &Store, ts: &str) -> crate::save::CheckpointReceipt {
    checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs::new(
            vec![(
                "env".to_string(),
                JsonValue::Object(JsonObject::from([
                    ("capture_id", JsonValue::from("same-capture")),
                    ("captured_at", JsonValue::from("2026-08-17T20:53:20.000Z")),
                    ("entries", JsonValue::Array(vec![])),
                ])),
            )],
            ts,
        ),
    )
    .unwrap()
}

fn load(
    store: &Store,
    name: &str,
    expect_tip: Option<&str>,
    confirm: bool,
) -> Result<LoadReceipt, CheckpointError> {
    load_head(
        &store.publisher(),
        || FIXED_MS,
        &LoadArgs {
            name,
            expect_tip,
            confirm,
            files_before: FilesBefore::Unsaid,
        },
    )
}

/// main@B after two chained saves, plus a second head "side"@A that IS
/// current — the shape for loading main back while leaving side. Returns
/// (store, a_id, b_id, a_serial, b_serial): A is the STALE tip (what a
/// picker saw before t2), B is where main actually sits.
fn store_with_side_current(label: &str) -> (Store, String, String, String, String) {
    let store = Store::new(label);
    let first = save(&store, "a", "t1");
    let a = first.record.id().as_str().to_string();
    let a_serial = first.record.short_serial().unwrap().to_string();
    let second = save(&store, "b", "t2");
    let b = second.record.id().as_str().to_string();
    let b_serial = second.record.short_serial().unwrap().to_string();
    fork(
        &store.publisher(),
        || FIXED_MS,
        &ForkArgs {
            at_record: &a,
            new_name: Some("side"),
            set_current: true,
            confirm: true,
            rescue: false,
        },
    )
    .unwrap();
    (store, a, b, a_serial, b_serial)
}

#[test]
fn unconfirmed_load_refuses_the_ceremony_sentence_with_the_leaving_clause() {
    let (store, _a, _b, a_serial, b_serial) = store_with_side_current("ceremony");

    let err = load(&store, "main", None, false).unwrap_err();
    assert_eq!(err.code, "ceremony/confirmation-required");
    assert_eq!(
        err.message,
        format!(
            "Loading save file \"main\" at {b_serial} (you are leaving \"side\", which \
                 keeps its own line)."
        )
    );
    assert_eq!(err.detail.len(), 3);
    assert_eq!(
        err.detail.get("confirm_with"),
        Some(&JsonValue::from("confirm: true (CLI: --yes)"))
    );
    let detail = err
        .detail
        .get("consequence")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(detail.get("verb"), Some(&JsonValue::from("load")));
    assert_eq!(detail.get("head"), Some(&JsonValue::from("main")));
    assert_eq!(detail.get("from"), Some(&JsonValue::from("side")));
    assert_eq!(detail.get("destructive"), Some(&JsonValue::Bool(false)));
    assert_eq!(detail.len(), 6);

    // The refusal touched nothing: side is still current and no command
    // was journalled beyond the saves + fork.
    assert_eq!(store.current_name().as_deref(), Some("side"));
    assert_eq!(store.journal_rows().len(), 3);

    // Same tip, NO other line being left: the leaving clause drops out.
    let err = load_head(
        &store.publisher(),
        || FIXED_MS,
        &LoadArgs {
            name: "side",
            expect_tip: None,
            confirm: false,
            files_before: FilesBefore::Unsaid,
        },
    )
    .unwrap_err();
    assert_eq!(
        err.message,
        format!("Loading save file \"side\" at {a_serial}.")
    );

    drop(store);
}

#[test]
fn confirmed_load_moves_current_and_journals_inverse_forward() {
    let (store, _a, b, _a_serial, _b_serial) = store_with_side_current("happy");

    let receipt = load(&store, "main", None, true).unwrap();
    assert_eq!(receipt.name, "main");
    assert_eq!(receipt.current, "main");
    assert_eq!(receipt.previous.as_deref(), Some("side"));
    assert_eq!(
        receipt.head.get("checkpoint_id"),
        Some(&JsonValue::from(b.as_str()))
    );
    assert_eq!(store.current_name().as_deref(), Some("main"));

    let last = store.journal_rows().pop().unwrap();
    let row = last.as_object().unwrap();
    assert_eq!(row.get("command"), Some(&JsonValue::from("load")));
    assert_eq!(
        row.get("summary"),
        Some(&JsonValue::from("load of \"main\""))
    );
    let inverse = row.get("inverse").unwrap().as_object().unwrap();
    assert_eq!(
        inverse.get("current"),
        Some(&JsonValue::from("side")),
        "the inverse restores the pointer we left"
    );
    let forward = row.get("forward").unwrap().as_object().unwrap();
    assert_eq!(forward.get("current"), Some(&JsonValue::from("main")));

    drop(store);
}

#[test]
fn load_returns_capture_provenance_not_lock_metadata() {
    let store = Store::new("provenance");
    save_env(&store, "2026-08-17T20:53:20.000Z");
    save_env(&store, "2026-08-17T20:53:21.000Z");

    let expected = vec![
        JsonValue::from("env/capture-unreadable"),
        JsonValue::from("env/capture-reused"),
    ];
    let error = load(&store, "main", None, false).unwrap_err();
    assert_eq!(error.detail.len(), 3);
    let consequence = error
        .detail
        .get("consequence")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(consequence.len(), 6);
    let ceremony_codes: Vec<_> = consequence
        .get("capture_notices")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .map(|notice| notice.as_object().unwrap().get("code").cloned().unwrap())
        .collect();
    assert_eq!(ceremony_codes, expected);

    let receipt = load(&store, "main", None, true).unwrap();
    let codes: Vec<_> = receipt
        .notices
        .iter()
        .map(|notice| notice.get("code").cloned().unwrap())
        .collect();
    assert_eq!(codes, expected);
    assert!(receipt
        .notices
        .iter()
        .all(|notice| notice.get("code") != Some(&JsonValue::from("stale-lock-reclaimed"))));

    drop(store);
}

#[test]
fn stale_expect_tip_refuses_tip_moved_without_touching_anything() {
    let (store, a, b, _a_serial, _b_serial) = store_with_side_current("stale-tip");
    let rows_before = store.journal_rows().len();

    // The picker saw A; main has since moved to B. The resolved
    // EXPECTED id rides the refusal beside the ACTUAL one.
    let err = load(&store, "main", Some(&a), false).unwrap_err();
    assert_eq!(err.code, "head/tip-moved");
    assert!(err.message.contains("\"main\" is no longer at "));
    assert_eq!(err.detail.get("head"), Some(&JsonValue::from("main")));
    assert_eq!(
        err.detail.get("expected_tip"),
        Some(&JsonValue::from(a.as_str()))
    );
    assert_eq!(
        err.detail.get("actual_tip"),
        Some(&JsonValue::from(b.as_str()))
    );

    // Nothing moved: side keeps the pointer and nothing was journalled.
    assert_eq!(store.current_name().as_deref(), Some("side"));
    assert_eq!(store.journal_rows().len(), rows_before);

    drop(store);
}

#[test]
fn pruned_tip_says_so_in_the_ceremony_sentence() {
    let (store, _a, b, _a_serial, _b_serial) = store_with_side_current("pruned-tip");
    // main's tip B is thinned away; side still sits at A.
    let record_file = store
        .root
        .join("records")
        .join(&b[..2])
        .join(format!("{b}.json"));
    std::fs::remove_file(&record_file).unwrap();

    let err = load(&store, "main", None, false).unwrap_err();
    assert_eq!(err.code, "ceremony/confirmation-required");
    assert_eq!(
        err.message,
        "Loading save file \"main\" at a pruned tip (you are leaving \"side\", which \
             keeps its own line)."
    );

    drop(store);
}

#[test]
fn unknown_head_refuses_missing() {
    let (store, ..) = store_with_side_current("unknown-head");
    let err = load(&store, "ghost", None, true).unwrap_err();
    assert_eq!(err.code, "head/missing");
    drop(store);
}

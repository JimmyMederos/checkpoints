//! G3-TRAVEL integration tests: undo/redo against the frozen-JS pins
//! (store.mjs:758–1005). Disposable stores, deterministic clocks, real fs;
//! scenarios built through the Gate-3 verbs (`checkpoint` / `fork` /
//! `deleteHead` / `overwriteHead`). The pins exercised here:
//!
//! - undo restores NAMES, never bytes — record files are byte-identical
//!   across an undo (law 2: records immutable);
//! - ANTI-CRUTCH: consecutive undo refuses with the picker; escalate steps
//!   back exactly one MORE command;
//! - `undo/nothing-to-undo`, `undo/irreversible`;
//! - redo across a head-CREATION boundary; redo happy; redo stale after an
//!   intervening command with exact detail fields;
//! - promotion flip round trip; load-style CURRENT-ONLY moves; the rescue
//!   head survives an overwrite's undo/redo round trip (the
//!   lawOverwriteKeepsTheLosingLineNamed analog); a rewound-save undo
//!   restores BOTH effects (rescue deleted again);
//! - retired-checkpoint refusal ending in "Nothing was changed." with ZERO
//!   writes;
//! - fresh timestamps on recreate (conductor ruling pin: planning acts only
//!   on checkpoint_id/promoted; volatile metadata is NEVER resurrected).
//!
//! CONFORMANCE NOTE (fresh-timestamps-on-recreate, conductor ruling): a
//! recreated head carries the clock's CURRENT reading in `created_at`/
//! `updated_at`; a deleted head's old stamps are not restored. Any JS/Rust
//! conformance harness must normalize these volatile fields — the JS itself
//! stamps fresh on every `create` (heads.mjs).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use checkpoint_format::{parse_json, JsonObject, JsonValue};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::journal::JournalReader;
use checkpoint_history::records::RecordStoreReader;
use checkpoint_store::{
    apply_head_state, checkpoint, delete_head, fork, init_store, overwrite_head, plan_head_state,
    redo, undo, CheckpointArgs, DeleteReceipt, ForkArgs, HeadStore, MoveOptions, OverwriteArgs,
    Publisher, REWIND_CONFIRM_LIMIT,
};

/// 2026-08-17T20:53:20.000Z → rescue/fork date stamps `0817`.
const FIXED_MS: u64 = 1_787_000_000_000;
const FIXED_ISO: &str = "2026-08-17T20:53:20.000Z";

fn temp_root(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-store-travel-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    path.join("store")
}

struct Store {
    root: PathBuf,
}

impl Store {
    fn new(label: &str) -> Self {
        let root = temp_root(label);
        init_store(&root, "proj", "root", || FIXED_MS).unwrap();
        Store { root }
    }

    fn publisher(&self) -> Publisher {
        Publisher::open(&self.root).unwrap()
    }

    fn with_heads<T>(&self, f: impl FnOnce(HeadStore<'_>) -> T) -> T {
        f(HeadStore::new(&self.publisher()).with_now_epoch_ms(|| FIXED_MS))
    }

    fn read_head_json(&self, name: &str) -> Option<JsonObject> {
        let encoded = checkpoint_format::heads::head_filename(name).unwrap();
        let bytes = std::fs::read(self.root.join("heads").join(encoded)).ok()?;
        Some(
            parse_json(std::str::from_utf8(&bytes).unwrap())
                .unwrap()
                .as_object()
                .unwrap()
                .clone(),
        )
    }

    fn head_names_on_disk(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.root.join("heads"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.ends_with(".json"))
            .map(|name| name.trim_end_matches(".json").to_string())
            .collect();
        names.sort();
        names
    }

    fn current_on_disk(&self) -> Option<String> {
        let bytes = std::fs::read(self.root.join("current-head.json")).ok()?;
        let value = parse_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
        value
            .as_object()?
            .get("name")
            .and_then(JsonValue::as_str)
            .map(str::to_string)
    }

    fn journal_rows(&self) -> Vec<JsonValue> {
        JournalReader::new(&self.root).scan().unwrap().rows
    }

    fn journal_bytes(&self) -> Vec<u8> {
        std::fs::read(self.root.join("journal.jsonl")).unwrap()
    }

    /// Every record file's bytes, keyed by shard/name — the NAMES-NOT-BYTES
    /// pin's witness.
    fn records_map(&self) -> BTreeMap<String, Vec<u8>> {
        let mut map = BTreeMap::new();
        for shard in std::fs::read_dir(self.root.join("records"))
            .into_iter()
            .flatten()
            .flatten()
        {
            for file in std::fs::read_dir(shard.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                map.insert(
                    format!(
                        "{}/{}",
                        shard.file_name().to_string_lossy(),
                        file.file_name().to_string_lossy()
                    ),
                    std::fs::read(file.path()).unwrap(),
                );
            }
        }
        map
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.root.parent().unwrap());
    }
}

use std::collections::BTreeMap;

fn payload(tag: &str) -> JsonValue {
    JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(format!("{tag}.txt"))),
            ("digest", JsonValue::from("deadbeef")),
        ]))]),
    )]))
}

/// Save `lanes` on head `main` through the FULL verb.
fn save(store: &Store, tag: &str, ts: &str) -> checkpoint_store::CheckpointReceipt {
    checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs {
            lanes: vec![("files".to_string(), payload(tag))],
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
            head: None,
            promote: false,
        },
    )
    .unwrap()
}

fn save_env(store: &Store, ts: &str) -> checkpoint_store::CheckpointReceipt {
    checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs {
            lanes: vec![(
                "env".to_string(),
                JsonValue::Object(JsonObject::from([
                    ("capture_id", JsonValue::from("shared-capture")),
                    ("captured_at", JsonValue::from("2026-08-17T20:00:00.000Z")),
                    ("entries", JsonValue::Array(Vec::new())),
                ])),
            )],
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
            head: None,
            promote: false,
        },
    )
    .unwrap()
}

fn save_on(store: &Store, head: &str, tag: &str, ts: &str) -> checkpoint_store::CheckpointReceipt {
    checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs {
            lanes: vec![("files".to_string(), payload(tag))],
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
            head: Some(head),
            promote: false,
        },
    )
    .unwrap()
}

/// Undo target summary of the Nth command row (1-based seq).
fn command_summary(store: &Store, seq: i64) -> String {
    store
        .journal_rows()
        .into_iter()
        .find(|row| {
            row.as_object()
                .and_then(|r| r.get("seq"))
                .and_then(JsonValue::as_int)
                == Some(seq)
        })
        .and_then(|row| {
            row.as_object()
                .and_then(|r| r.get("summary"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .unwrap()
}

// ---------------------------------------------------------------------------
// Pins
// ---------------------------------------------------------------------------

/// Undo moves NAMES only: every record file is byte-identical after the
/// reversal (law 2 — records immutable; undo never deletes a checkpoint).
#[test]
fn undo_restores_names_not_bytes_records_untouched() {
    let store = Store::new("names-not-bytes");
    let first = save(&store, "a", "t1");
    save(&store, "b", "t2");
    let before_bytes = store.records_map();

    let receipt = undo(&store.publisher(), || FIXED_MS, false).unwrap();

    assert_eq!(
        receipt.receipt.current.as_deref(),
        Some("main"),
        "receipt reports where the pointer ended"
    );
    assert_eq!(
        before_bytes,
        store.records_map(),
        "record bytes must be untouched"
    );
    // The name moved back onto A.
    let main = store.read_head_json("main").unwrap();
    assert_eq!(
        main.get("checkpoint_id").and_then(JsonValue::as_str),
        Some(first.record.id().as_str())
    );
    // And the move is journaled with the describeEntry rendering.
    let rows = store.journal_rows();
    let last = rows.last().unwrap().as_object().unwrap();
    assert_eq!(last.get("kind"), Some(&JsonValue::from("undo")));
    assert_eq!(last.get("target_seq"), Some(&JsonValue::Int(2)));
    assert_eq!(
        last.get("summary").and_then(JsonValue::as_str),
        Some(format!("undo: {}", command_summary(&store, 2)).as_str())
    );
    assert!(receipt.reversed.starts_with(&command_summary(&store, 2)));
    assert!(receipt.reversed.ends_with(" ago)"), "{}", receipt.reversed);
}

/// ANTI-CRUTCH LAW: depth 1 is instant; a consecutive undo refuses with the
/// picker; escalating steps back exactly one MORE command.
#[test]
fn consecutive_undo_refuses_and_escalate_steps_back_one_more() {
    let store = Store::new("anticrutch");
    let first = save(&store, "a", "t1");
    save(&store, "b", "t2");
    save(&store, "c", "t3");

    undo(&store.publisher(), || FIXED_MS, false).unwrap(); // reverses C

    let err = undo(&store.publisher(), || FIXED_MS, false).unwrap_err();
    assert_eq!(err.code, "undo/escalate-to-journal");
    assert_eq!(
        err.message,
        "you are reversing multiple acts — here is the history, choose deliberately"
    );
    let picker = err
        .detail
        .get("picker")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(!picker.is_empty());
    assert_eq!(
        picker[0].as_object().and_then(|row| row.get("seq")),
        Some(&JsonValue::Int(3)),
        "picker lists COMMANDS newest-first"
    );
    assert!(picker[0]
        .as_object()
        .is_some_and(|row| matches!(row.get("reversible"), Some(JsonValue::Bool(true)))));
    assert!(err
        .detail
        .get("why")
        .and_then(JsonValue::as_str)
        .is_some_and(|why| why.contains("heavy surface")));

    // Escalated undo steps back ONE MORE (to A), never further.
    let escalated: checkpoint_store::UndoReceipt =
        undo(&store.publisher(), || FIXED_MS, true).unwrap();
    let main = store.read_head_json("main").unwrap();
    assert_eq!(
        main.get("checkpoint_id").and_then(JsonValue::as_str),
        Some(first.record.id().as_str())
    );
    assert_eq!(escalated.target_seq, 2);
    // The escalation itself is journaled as an undo row.
    let rows = store.journal_rows();
    let last = rows.last().unwrap().as_object().unwrap();
    assert_eq!(last.get("kind"), Some(&JsonValue::from("undo")));
    assert_eq!(last.get("target_seq"), Some(&JsonValue::Int(2)));
}

#[test]
fn nothing_to_undo_and_irreversible_entry() {
    // Fresh store, no commands at all.
    let err = {
        let store = Store::new("nothing");
        undo(&store.publisher(), || FIXED_MS, false).unwrap_err()
    };
    assert_eq!(err.code, "undo/nothing-to-undo");
    assert_eq!(err.message, "there is nothing to undo in this store");

    // A journaled command WITHOUT an inverse is declared irreversible
    // rather than silently un-undoable (the load-shaped gap; load itself
    // is Gate 4 — this crafts the entry directly).
    let err = {
        let store = Store::new("irreversible");
        save(&store, "a", "t1");
        let journal =
            checkpoint_store::CommandJournal::new(&store.root).with_now_epoch_ms(|| FIXED_MS);
        journal
            .append(&JsonObject::from([
                ("kind", JsonValue::from("command")),
                ("command", JsonValue::from("load")),
                ("summary", JsonValue::from("load of side")),
            ]))
            .unwrap();
        undo(&store.publisher(), || FIXED_MS, false).unwrap_err()
    };
    assert_eq!(err.code, "undo/irreversible");
    assert_eq!(err.message, "load of side cannot be reversed");
    assert_eq!(err.detail.get("seq"), Some(&JsonValue::Int(2)));
    assert_eq!(err.detail.get("command"), Some(&JsonValue::from("load")));
}

/// Redo across a head-CREATION boundary: undoing the FIRST checkpoint
/// deletes `main`; redo recreates it — fresh timestamps included.
#[test]
fn redo_across_head_creation_boundary_recreates_the_head() {
    let store = Store::new("redo-creation");
    let first = save(&store, "a", "t1");

    undo(&store.publisher(), || FIXED_MS, false).unwrap();
    assert!(
        store.head_names_on_disk().is_empty(),
        "the undo of a creation deletes the head name"
    );

    let redone = redo(&store.publisher(), || FIXED_MS).unwrap();
    let actions: Vec<&str> = redone
        .receipt
        .applied
        .iter()
        .map(|step| step.action)
        .collect();
    assert!(actions.contains(&"created"));
    let main = store.read_head_json("main").unwrap();
    assert_eq!(
        main.get("checkpoint_id").and_then(JsonValue::as_str),
        Some(first.record.id().as_str())
    );
    // CONFORMANCE PIN: recreated heads carry FRESH timestamps from the
    // injected clock, not resurrected volatile metadata.
    assert_eq!(main.get("created_at"), Some(&JsonValue::from(FIXED_ISO)));
    assert_eq!(main.get("updated_at"), Some(&JsonValue::from(FIXED_ISO)));
    assert_eq!(redone.receipt.current.as_deref(), Some("main"));
    // The redo row points back at the original command.
    let rows = store.journal_rows();
    let last = rows.last().unwrap().as_object().unwrap();
    assert_eq!(last.get("kind"), Some(&JsonValue::from("redo")));
    assert_eq!(last.get("target_seq"), Some(&JsonValue::Int(1)));
}

#[test]
fn redo_happy_after_undo() {
    let store = Store::new("redo-happy");
    save(&store, "a", "t1");
    let second = save(&store, "b", "t2");

    undo(&store.publisher(), || FIXED_MS, false).unwrap();
    let redone = redo(&store.publisher(), || FIXED_MS).unwrap();

    assert_eq!(redone.target_seq, 2);
    assert!(redone.reapplied.starts_with(&command_summary(&store, 2)));
    assert!(redone.reapplied.ends_with(" ago)"), "{}", redone.reapplied);
    let main = store.read_head_json("main").unwrap();
    assert_eq!(
        main.get("checkpoint_id").and_then(JsonValue::as_str),
        Some(second.record.id().as_str())
    );
    // The redo row carries the same shape as undo's.
    let rows = store.journal_rows();
    let last = rows.last().unwrap().as_object().unwrap();
    assert_eq!(
        last.get("summary").and_then(JsonValue::as_str),
        Some(format!("redo: {}", command_summary(&store, 2)).as_str())
    );
    assert!(last.contains_key("receipt"));
}

/// ANTI-CRUTCH, THE REDO HALF: after an intervening command, redo refuses
/// `redo/stale` naming exactly what would be re-applied and discarded.
#[test]
fn redo_stale_after_intervening_command_with_exact_detail() {
    let store = Store::new("redo-stale");
    save(&store, "a", "t1");
    save(&store, "b", "t2");
    save(&store, "c", "t3");
    undo(&store.publisher(), || FIXED_MS, false).unwrap();
    let fourth = save(&store, "d", "t4"); // the intervening command

    let err = redo(&store.publisher(), || FIXED_MS).unwrap_err();
    assert_eq!(err.code, "redo/stale");
    assert_eq!(
        err.message,
        format!(
            "1 command(s) have run since that undo — redoing \"{}\" would move off {} and \
             leave it with no head; here is the history, choose deliberately",
            command_summary(&store, 3), // C, the undone command
            command_summary(&store, 5), // D, the intervening command
        )
    );
    assert_eq!(
        err.detail.get("would_reapply"),
        Some(&JsonValue::from(command_summary(&store, 3)))
    );
    assert_eq!(
        err.detail.get("would_discard"),
        Some(&JsonValue::from(command_summary(&store, 5)))
    );
    let intervening = err
        .detail
        .get("intervening")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(intervening.len(), 1);
    let row = intervening[0].as_object().unwrap();
    assert_eq!(row.get("seq"), Some(&JsonValue::Int(5)));
    assert_eq!(row.get("command"), Some(&JsonValue::from("checkpoint")));
    assert_eq!(
        row.get("summary"),
        Some(&JsonValue::from(command_summary(&store, 5)))
    );
    assert!(!err
        .detail
        .get("picker")
        .and_then(JsonValue::as_array)
        .unwrap()
        .is_empty());
    assert!(err
        .detail
        .get("why")
        .and_then(JsonValue::as_str)
        .is_some_and(|why| why.contains("heavy surface")));
    // The refusal changed NOTHING: main still sits on D's tip.
    let main = store.read_head_json("main").unwrap();
    assert_eq!(
        main.get("checkpoint_id").and_then(JsonValue::as_str),
        Some(fourth.record.id().as_str())
    );

    // Nothing undone at all → the plain refusal.
    let fresh = Store::new("redo-nothing");
    save(&fresh, "a", "t1");
    let err = redo(&fresh.publisher(), || FIXED_MS).unwrap_err();
    assert_eq!(err.code, "redo/nothing-to-redo");

    // A forward-less target cannot replay.
    let journal = checkpoint_store::CommandJournal::new(&fresh.root).with_now_epoch_ms(|| FIXED_MS);
    journal
        .append(&JsonObject::from([
            ("kind", JsonValue::from("command")),
            ("command", JsonValue::from("load")),
            ("summary", JsonValue::from("load of side")),
            ("inverse", JsonValue::Object(JsonObject::new())),
        ]))
        .unwrap();
    // A forward-less target cannot replay: undo the load row first (its
    // empty-object inverse IS reversible), then redo must refuse — no
    // forward snapshot exists.
    undo(&fresh.publisher(), || FIXED_MS, false).unwrap();
    let err = redo(&fresh.publisher(), || FIXED_MS).unwrap_err();
    assert_eq!(err.code, "redo/not-replayable");
    assert_eq!(err.detail.get("seq"), Some(&JsonValue::Int(2)));
    assert_eq!(err.detail.get("command"), Some(&JsonValue::from("load")));
}

/// Promotion flips restore through the snapshot (MUTANT:snapshot-drops-
/// promoted analog): a move AND a promotion flip coexist for one head.
#[test]
fn promotion_flip_round_trip() {
    let store = Store::new("promote-flip");
    save(&store, "a", "t1");
    checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs {
            lanes: vec![("files".to_string(), payload("b"))],
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts: "t2",
            parent: None,
            head: None,
            promote: true,
        },
    )
    .unwrap();
    assert!(matches!(
        store.read_head_json("main").unwrap().get("promoted"),
        Some(JsonValue::Bool(true))
    ));

    let undone: checkpoint_store::UndoReceipt =
        undo(&store.publisher(), || FIXED_MS, false).unwrap();
    let actions: Vec<&str> = undone.receipt.applied.iter().map(|s| s.action).collect();
    assert!(actions.contains(&"moved"), "{actions:?}");
    assert!(actions.contains(&"unpromoted"), "{actions:?}");
    assert!(matches!(
        store.read_head_json("main").unwrap().get("promoted"),
        Some(JsonValue::Bool(false))
    ));

    redo(&store.publisher(), || FIXED_MS).unwrap();
    let main = store.read_head_json("main").unwrap();
    assert!(matches!(main.get("promoted"), Some(JsonValue::Bool(true))));
}

/// fork --load-style CURRENT-ONLY moves: the inverse snapshot restores the
/// pointer (rendered as action "loaded") and deletes the forked name; redo
/// replays both. Also covers the crafted CURRENT-ONLY entry whose snapshot
/// carries NO heads at all.
#[test]
fn fork_load_style_current_only_moves_restore_the_pointer() {
    let store = Store::new("current-only");
    let first = save(&store, "a", "t1");

    fork(
        &store.publisher(),
        || FIXED_MS,
        &ForkArgs {
            at_record: first.record.id().as_str(),
            new_name: Some("side"),
            set_current: true,
            confirm: true,
        },
    )
    .unwrap();
    assert_eq!(store.current_on_disk().as_deref(), Some("side"));

    let undone: checkpoint_store::UndoReceipt =
        undo(&store.publisher(), || FIXED_MS, false).unwrap();
    let applied = &undone.receipt.applied;
    assert!(
        applied
            .iter()
            .any(|s| s.head == "side" && s.action == "deleted"),
        "{applied:?}"
    );
    assert!(
        applied
            .iter()
            .any(|s| s.head == "main" && s.action == "loaded"),
        "{applied:?}"
    );
    assert_eq!(store.current_on_disk().as_deref(), Some("main"));
    assert!(!store.head_names_on_disk().iter().any(|name| name == "side"));

    redo(&store.publisher(), || FIXED_MS).unwrap();
    assert_eq!(store.current_on_disk().as_deref(), Some("side"));
    let side = store.read_head_json("side").unwrap();
    assert_eq!(
        side.get("forked_from").and_then(JsonValue::as_str),
        Some(first.record.id().as_str()),
        "redo recreates the fork with its stored provenance"
    );

    // A snapshot carrying ONLY a pointer: planned as zero head steps plus
    // one loaded step (deliberately NOT guarded by the survivor check).
    let publisher = store.publisher();
    let heads = HeadStore::new(&publisher).with_now_epoch_ms(|| FIXED_MS);
    let reader = checkpoint_history::heads::HeadStoreReader::new(
        &publisher.paths().heads_dir,
        &publisher.paths().current_file,
    );
    let state = JsonObject::from([
        ("heads", JsonValue::Object(JsonObject::new())),
        ("current", JsonValue::from("main")),
    ]);
    let steps = plan_head_state(&heads, &reader, &state).unwrap();
    assert!(steps.is_empty(), "{steps:?}");
    let records =
        checkpoint_history::records::RecordStoreReader::new(&store.publisher().paths().records_dir);
    let applied_receipt = apply_head_state(&heads, &reader, &records, &store.root, &state).unwrap();
    assert_eq!(applied_receipt.applied.len(), 1);
    assert_eq!(applied_receipt.applied[0].action, "loaded");
    assert_eq!(applied_receipt.current.as_deref(), Some("main"));
    assert_eq!(store.current_on_disk().as_deref(), Some("main"));
}

/// The overwrite rescue survives the round trip (lawOverwriteKeepsTheLosing-
/// LineNamed analog): undo removes the rescue and re-points main; redo
/// recreates BOTH effects, the rescue with FRESH timestamps.
#[test]
fn rescue_head_survives_overwrite_undo_redo_round_trip() {
    let store = Store::new("overwrite-roundtrip");
    let first = save(&store, "a", "t1");
    let second = save(&store, "b", "t2");
    fork(
        &store.publisher(),
        || FIXED_MS,
        &ForkArgs {
            at_record: first.record.id().as_str(),
            new_name: Some("line2"),
            set_current: false,
            confirm: true,
        },
    )
    .unwrap();
    let third = save_on(&store, "line2", "c", "t3");

    overwrite_head(
        &store.publisher(),
        || FIXED_MS,
        &OverwriteArgs::new("main", third.record.id().as_str(), true),
    )
    .unwrap();
    assert!(store
        .head_names_on_disk()
        .contains(&"pre-main-0817".to_string()));

    let undone: checkpoint_store::UndoReceipt =
        undo(&store.publisher(), || FIXED_MS, false).unwrap();
    assert!(undone
        .receipt
        .applied
        .iter()
        .any(|s| s.head == "pre-main-0817" && s.action == "deleted"));
    assert!(undone
        .receipt
        .applied
        .iter()
        .any(|s| s.head == "main" && s.action == "moved"));
    assert!(!store
        .head_names_on_disk()
        .contains(&"pre-main-0817".to_string()));
    let main = store.read_head_json("main").unwrap();
    assert_eq!(
        main.get("checkpoint_id").and_then(JsonValue::as_str),
        Some(second.record.id().as_str()),
        "the losing line is restored BY NAME"
    );

    let redone = redo(&store.publisher(), || FIXED_MS).unwrap();
    assert!(redone
        .receipt
        .applied
        .iter()
        .any(|s| s.head == "pre-main-0817" && s.action == "created"));
    let rescue = store.read_head_json("pre-main-0817").unwrap();
    assert_eq!(
        rescue.get("checkpoint_id").and_then(JsonValue::as_str),
        Some(second.record.id().as_str())
    );
    assert_eq!(rescue.get("created_at"), Some(&JsonValue::from(FIXED_ISO)));
}

/// The rewound-save rescue IS Gate 3 head movement inside checkpoint():
/// undoing that save restores BOTH effects — the head moves back AND the
/// rescue head is deleted again.
#[test]
fn rewound_save_undo_restores_both_effects() {
    let store = Store::new("rewound-both");
    let first = save(&store, "a", "t1");
    save(&store, "b", "t2");
    store.with_heads(|heads| {
        heads
            .move_head(
                "main",
                first.record.id().as_str(),
                &MoveOptions {
                    reason: "manual-rewind",
                },
            )
            .unwrap();
    });

    let rewound_save = save(&store, "c", "t3");
    assert_eq!(rewound_save.rescue_head.as_deref(), Some("pre-main-0817"));
    assert_eq!(
        REWIND_CONFIRM_LIMIT, 1000,
        "shared bound pinned (conductor ruling)"
    );

    let undone: checkpoint_store::UndoReceipt =
        undo(&store.publisher(), || FIXED_MS, false).unwrap();
    let heads_restored: Vec<&str> = undone
        .receipt
        .applied
        .iter()
        .map(|s| s.head.as_str())
        .collect();
    assert!(heads_restored.contains(&"main"), "{heads_restored:?}");
    assert!(
        heads_restored.contains(&"pre-main-0817"),
        "{heads_restored:?}"
    );
    assert!(!store
        .head_names_on_disk()
        .contains(&"pre-main-0817".to_string()));
    let main = store.read_head_json("main").unwrap();
    assert_eq!(
        main.get("checkpoint_id").and_then(JsonValue::as_str),
        Some(first.record.id().as_str()),
        "undo restores the head exactly where the rewound save found it"
    );
}

/// MUTANT:rewind-writes-onto-retired-bytes analog: undo refuses
/// `rewind/retired-checkpoint` when its target record was collected, ends
/// the sentence with "Nothing was changed.", and performs ZERO writes.
#[test]
fn retired_checkpoint_refusal_says_nothing_was_changed_and_writes_zero() {
    let store = Store::new("retired");
    let first = save(&store, "a", "t1");
    save(&store, "b", "t2");

    // Simulate collection by hand: remove A's record file.
    let first_id = first.record.id().as_str().to_string();
    let id = first_id.as_str();
    let record_path = store
        .root
        .join("records")
        .join(&id[..2])
        .join(format!("{id}.json"));
    std::fs::remove_file(&record_path).unwrap();

    let journal_before = store.journal_bytes();
    let main_before = store.read_head_json("main").unwrap();
    let current_before = store.current_on_disk();

    let err = undo(&store.publisher(), || FIXED_MS, false).unwrap_err();
    assert_eq!(err.code, "rewind/retired-checkpoint");
    assert!(err.message.ends_with("Nothing was changed."), "{err}");
    assert_eq!(err.detail.get("head"), Some(&JsonValue::from("main")));
    assert_eq!(err.detail.get("action"), Some(&JsonValue::from("moved")));
    assert_eq!(err.detail.get("checkpoint_id"), Some(&JsonValue::from(id)));
    // No sweep ever ran here, so the verdict must be UNEXPLAINED — never
    // retention doing its job (the refusal must not lie).
    let retirement = err
        .detail
        .get("retirement")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(
        retirement.get("state"),
        Some(&JsonValue::from("unexplained"))
    );
    assert!(err.message.contains("NOT retention doing its job"));

    // ZERO WRITES: journal, head, and pointer byte-identical.
    assert_eq!(journal_before, store.journal_bytes());
    assert_eq!(main_before, store.read_head_json("main").unwrap());
    assert_eq!(current_before, store.current_on_disk());

    // Deleting the head is also guarded... but a delete step names no
    // checkpoint, so it proceeds; the guard fires only for created/moved.
    // Pin the delete path separately: undo of a DELETE re-creates the head.
}

fn malformed_target_values() -> Vec<(&'static str, Option<JsonValue>, String)> {
    vec![
        ("missing", None, "undefined".to_string()),
        ("null", Some(JsonValue::Null), "null".to_string()),
        ("number", Some(JsonValue::Int(7)), "7".to_string()),
        ("boolean", Some(JsonValue::Bool(true)), "true".to_string()),
        ("array", Some(JsonValue::Array(Vec::new())), String::new()),
        (
            "object",
            Some(JsonValue::Object(JsonObject::new())),
            "[object Object]".to_string(),
        ),
        ("empty", Some(JsonValue::from("")), String::new()),
        ("short", Some(JsonValue::from("abc")), "abc".to_string()),
        (
            "nonhex",
            Some(JsonValue::from("g".repeat(64))),
            "g".repeat(64),
        ),
        (
            "uppercase",
            Some(JsonValue::from("A".repeat(64))),
            "A".repeat(64),
        ),
        (
            "long",
            Some(JsonValue::from("a".repeat(65))),
            "a".repeat(65),
        ),
    ]
}

fn assert_bad_target_error(
    err: &checkpoint_format::CheckpointError,
    original: Option<&JsonValue>,
    display: &str,
    label: &str,
) {
    assert_eq!(err.code, "record/bad-id", "{label}");
    assert_eq!(
        err.message,
        format!("not a checkpoint id: {display}"),
        "{label}"
    );
    assert_eq!(
        err.detail,
        JsonObject::from([("id", original.cloned().unwrap_or(JsonValue::Null))]),
        "{label}"
    );
}

fn wanted_head(name: &str, checkpoint_id: Option<JsonValue>) -> JsonValue {
    let mut head = JsonObject::new();
    head.set("name", JsonValue::from(name));
    if let Some(checkpoint_id) = checkpoint_id {
        head.set("checkpoint_id", checkpoint_id);
    }
    head.set("promoted", JsonValue::Bool(false));
    head.set("forked_from", JsonValue::Null);
    JsonValue::Object(head)
}

fn apply_snapshot(
    store: &Store,
    state: &JsonObject,
) -> Result<checkpoint_store::ApplyReceipt, checkpoint_format::CheckpointError> {
    let publisher = store.publisher();
    let paths = publisher.paths();
    let heads = HeadStore::new(&publisher).with_now_epoch_ms(|| FIXED_MS);
    let reader = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    let records = RecordStoreReader::new(&paths.records_dir);
    apply_head_state(&heads, &reader, &records, &store.root, state)
}

/// Every malformed target class refuses in DECIDE for a Created step and
/// leaves head/current/journal bytes unchanged.
#[test]
fn created_steps_require_a_canonical_record_id_before_any_write() {
    for (label, malformed, display) in malformed_target_values() {
        let store = Store::new(&format!("bad-create-{label}"));
        save(&store, "a", "t1");
        let before_heads = store.head_names_on_disk();
        let before_main = store.read_head_json("main");
        let before_current = std::fs::read(store.root.join("current-head.json")).unwrap();
        let before_journal = store.journal_bytes();
        let state = JsonObject::from([
            (
                "heads",
                JsonValue::Object(JsonObject::from([(
                    "bad",
                    wanted_head("bad", malformed.clone()),
                )])),
            ),
            ("current", JsonValue::from("main")),
        ]);
        let err = apply_snapshot(&store, &state).unwrap_err();
        assert_bad_target_error(&err, malformed.as_ref(), &display, label);
        assert_eq!(store.head_names_on_disk(), before_heads, "{label}");
        assert_eq!(store.read_head_json("main"), before_main, "{label}");
        assert_eq!(
            std::fs::read(store.root.join("current-head.json")).unwrap(),
            before_current,
            "{label}"
        );
        assert_eq!(store.journal_bytes(), before_journal, "{label}");
    }
}

/// The same exhaustive matrix applies when an existing head would Move.
#[test]
fn moved_steps_require_a_canonical_record_id_before_any_write() {
    for (label, malformed, display) in malformed_target_values() {
        let store = Store::new(&format!("bad-move-{label}"));
        let saved = save(&store, "a", "t1");
        store.with_heads(|heads| {
            heads
                .create(
                    "side",
                    saved.record.id().as_str(),
                    &checkpoint_store::CreateOptions::default(),
                )
                .unwrap()
        });
        let before_side = store.read_head_json("side");
        let before_current = std::fs::read(store.root.join("current-head.json")).unwrap();
        let before_journal = store.journal_bytes();
        let state = JsonObject::from([
            (
                "heads",
                JsonValue::Object(JsonObject::from([(
                    "side",
                    wanted_head("side", malformed.clone()),
                )])),
            ),
            ("current", JsonValue::from("main")),
        ]);
        let err = apply_snapshot(&store, &state).unwrap_err();
        assert_bad_target_error(&err, malformed.as_ref(), &display, label);
        assert_eq!(store.read_head_json("side"), before_side, "{label}");
        assert_eq!(
            std::fs::read(store.root.join("current-head.json")).unwrap(),
            before_current,
            "{label}"
        );
        assert_eq!(store.journal_bytes(), before_journal, "{label}");
    }
}

/// Planning the complete snapshot precedes application: a valid earlier
/// create cannot leak through when a later entry has a malformed target.
#[test]
fn malformed_later_step_prevents_every_earlier_valid_write() {
    let store = Store::new("bad-compound");
    let saved = save(&store, "a", "t1");
    let before_heads = store.head_names_on_disk();
    let before_current = std::fs::read(store.root.join("current-head.json")).unwrap();
    let before_journal = store.journal_bytes();
    let state = JsonObject::from([
        (
            "heads",
            JsonValue::Object(JsonObject::from([
                (
                    "aaa-valid-first",
                    wanted_head(
                        "aaa-valid-first",
                        Some(JsonValue::from(saved.record.id().as_str())),
                    ),
                ),
                (
                    "zzz-invalid-later",
                    wanted_head("zzz-invalid-later", Some(JsonValue::Null)),
                ),
            ])),
        ),
        ("current", JsonValue::from("aaa-valid-first")),
    ]);
    let err = apply_snapshot(&store, &state).unwrap_err();
    assert_eq!(err.code, "record/bad-id");
    assert_eq!(store.head_names_on_disk(), before_heads);
    assert_eq!(
        std::fs::read(store.root.join("current-head.json")).unwrap(),
        before_current
    );
    assert_eq!(store.journal_bytes(), before_journal);
}

/// Delete and promotion-only steps intentionally carry no record target.
#[test]
fn delete_and_promotion_only_steps_remain_target_free() {
    let store = Store::new("target-free-controls");
    let saved = save(&store, "a", "t1");
    store.with_heads(|heads| {
        heads
            .create(
                "delete-me",
                saved.record.id().as_str(),
                &checkpoint_store::CreateOptions::default(),
            )
            .unwrap()
    });
    let mut promoted = store.read_head_json("main").unwrap();
    promoted.set("promoted", JsonValue::Bool(true));
    let state = JsonObject::from([(
        "heads",
        JsonValue::Object(JsonObject::from([
            ("delete-me", JsonValue::Null),
            ("main", JsonValue::Object(promoted)),
        ])),
    )]);
    let receipt = apply_snapshot(&store, &state).unwrap();
    assert_eq!(
        receipt
            .applied
            .iter()
            .map(|step| (step.head.as_str(), step.action, step.at.as_deref()))
            .collect::<Vec<_>>(),
        vec![("delete-me", "deleted", None), ("main", "promoted", None)]
    );
}

/// Resurrection warnings come from history's capture_provenance owner and are
/// annotated with the head revived by travel before the undo row is appended.
#[test]
fn undo_recreated_head_reports_history_owned_capture_provenance() {
    let store = Store::new("resurrection-provenance");
    save_env(&store, "2026-08-17T20:10:00.000Z");
    save_env(&store, "2026-08-17T20:20:00.000Z");
    delete_head(&store.publisher(), || FIXED_MS, "main", true).unwrap();
    let receipt = undo(&store.publisher(), || FIXED_MS, false).unwrap();
    assert_eq!(
        receipt
            .notices
            .iter()
            .map(|notice| notice.get("code").cloned())
            .collect::<Vec<_>>(),
        vec![
            Some(JsonValue::from("env/capture-unreadable")),
            Some(JsonValue::from("env/capture-reused")),
        ]
    );
    assert!(receipt
        .notices
        .iter()
        .all(|notice| notice.get("head") == Some(&JsonValue::from("main"))));
    let reused = &receipt.notices[1];
    assert_eq!(reused.get("level"), Some(&JsonValue::from("loud")));
    assert_eq!(reused.get("head"), Some(&JsonValue::from("main")));
    assert!(reused
        .get("message")
        .and_then(JsonValue::as_str)
        .is_some_and(|message| message.contains("REUSES the capture first carried by")));
    let last = store.journal_rows().pop().unwrap();
    assert_eq!(
        last.as_object().and_then(|row| row.get("kind")),
        Some(&JsonValue::from("undo"))
    );
}

/// Redo exercises the other resurrection action: moving an existing head back
/// onto a checkpoint whose ENV capture is reused.
#[test]
fn redo_moved_head_reports_exact_history_owned_notice_order() {
    let store = Store::new("redo-resurrection-provenance");
    save_env(&store, "2026-08-17T20:10:00.000Z");
    save_env(&store, "2026-08-17T20:20:00.000Z");
    undo(&store.publisher(), || FIXED_MS, false).unwrap();
    let receipt = redo(&store.publisher(), || FIXED_MS).unwrap();
    assert_eq!(
        receipt
            .notices
            .iter()
            .map(|notice| notice.get("code").cloned())
            .collect::<Vec<_>>(),
        vec![
            Some(JsonValue::from("env/capture-unreadable")),
            Some(JsonValue::from("env/capture-reused")),
        ]
    );
    assert!(receipt
        .notices
        .iter()
        .all(|notice| notice.get("head") == Some(&JsonValue::from("main"))));
    assert_eq!(
        receipt
            .receipt
            .applied
            .iter()
            .map(|step| (step.head.as_str(), step.action))
            .collect::<Vec<_>>(),
        vec![("main", "moved")]
    );
    assert_eq!(
        store
            .journal_rows()
            .last()
            .and_then(JsonValue::as_object)
            .and_then(|row| row.get("kind")),
        Some(&JsonValue::from("redo"))
    );
}

/// Frozen ordering is apply -> provenance -> append. A provenance read error
/// therefore leaves the state application visible but does not claim a
/// completed rewind in the journal.
#[test]
fn provenance_failure_happens_after_apply_and_before_journal_append() {
    let store = Store::new("resurrection-provenance-order");
    save_env(&store, "2026-08-17T20:10:00.000Z");
    let second = save_env(&store, "2026-08-17T20:20:00.000Z");
    delete_head(&store.publisher(), || FIXED_MS, "main", true).unwrap();

    // Corrupt the other record. The target record survives preflight and the
    // head is recreated; history-owned provenance then verifies every record
    // and refuses before the undo row can be appended.
    let first_id = second
        .record
        .parents()
        .and_then(|parents| parents.first())
        .and_then(JsonValue::as_str)
        .unwrap();
    let corrupt = store
        .root
        .join("records")
        .join(&first_id[..2])
        .join(format!("{first_id}.json"));
    std::fs::write(corrupt, b"{}\n").unwrap();
    let journal_before = store.journal_bytes();
    assert!(store.read_head_json("main").is_none());
    let err = undo(&store.publisher(), || FIXED_MS, false).unwrap_err();
    assert!(
        matches!(
            err.code,
            "record/id-mismatch"
                | "record/integrity-mismatch"
                | "record/bad-shape"
                | "record/unknown-schema-major"
        ),
        "{}",
        err.code
    );
    assert!(
        store.read_head_json("main").is_some(),
        "apply must precede provenance"
    );
    assert_eq!(
        store.journal_bytes(),
        journal_before,
        "append must follow provenance"
    );
}

/// Fresh-timestamps-on-recreate pin with a MOVING clock (see the module
/// conformance note): the recreated head's stamps come from the clock AT
/// recreation time, never from the deleted head's old values.
#[test]
fn fresh_timestamps_on_recreate() {
    let store = Store::new("fresh-stamps");
    save(&store, "a", "t1");

    // Advance the clock past the original stamps before deleting.
    let tick = Arc::new(AtomicU64::new(FIXED_MS));
    let now = {
        let tick = tick.clone();
        move || tick.fetch_add(1000, Ordering::SeqCst) + 1000
    };

    let deleted: DeleteReceipt =
        delete_head(&store.publisher(), now.clone(), "main", true).unwrap();
    let original_created = deleted
        .deleted
        .get("created_at")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();

    let _undone: checkpoint_store::UndoReceipt =
        undo(&store.publisher(), now.clone(), false).unwrap();
    let main = store.read_head_json("main").unwrap();
    let recreated = main.get("created_at").and_then(JsonValue::as_str).unwrap();

    assert_ne!(
        recreated, original_created,
        "volatile metadata must NOT be resurrected"
    );
    assert!(
        recreated > original_created.as_str(),
        "recreated stamps read the clock at recreation time"
    );
    // The stamp is a well-formed ISO ms UTC reading of the moving clock.
    assert_eq!(recreated.len(), 24);
    assert!(recreated.ends_with('Z') && recreated.as_bytes()[10] == b'T');
    assert_eq!(
        main.get("updated_at").and_then(JsonValue::as_str),
        Some(recreated)
    );
}

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::support::{command_summary, payload, save, save_on, Store, FIXED_ISO, FIXED_MS};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_store::{
    apply_head_state, checkpoint, delete_head, fork, overwrite_head, plan_head_state, redo, undo,
    CheckpointArgs, DeleteReceipt, ForkArgs, HeadStore, MoveOptions, OverwriteArgs,
    REWIND_CONFIRM_LIMIT,
};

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
    // rather than silently un-undoable (the load-shaped gap; this crafts
    // the entry directly).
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
    // Recreated heads restore the snapshot's exact timestamps and fields.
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
            source_tree: None,
            message: None,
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
            rescue: false,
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
    let steps = plan_head_state(&heads, &reader, &state, None).unwrap();
    assert!(steps.is_empty(), "{steps:?}");
    let records =
        checkpoint_history::records::RecordStoreReader::new(&store.publisher().paths().records_dir);
    let applied_receipt =
        apply_head_state(&heads, &reader, &records, &store.root, &state, None).unwrap();
    assert_eq!(applied_receipt.applied.len(), 1);
    assert_eq!(applied_receipt.applied[0].action, "loaded");
    assert_eq!(applied_receipt.current.as_deref(), Some("main"));
    assert_eq!(store.current_on_disk().as_deref(), Some("main"));
}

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
            rescue: false,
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
    assert_eq!(
        rescue.get("rescue"),
        Some(&JsonValue::Bool(true)),
        "redo must replay the rescue stamp, not launder it into a user head"
    );
}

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
    assert_eq!(REWIND_CONFIRM_LIMIT, 1000, "shared bound pinned");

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

#[test]
fn recreate_preserves_original_timestamps_and_fields() {
    let store = Store::new("preserve-stamps");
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
    let original_updated = deleted
        .deleted
        .get("updated_at")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();

    let _undone: checkpoint_store::UndoReceipt =
        undo(&store.publisher(), now.clone(), false).unwrap();
    let main = store.read_head_json("main").unwrap();

    assert_eq!(
        main.get("created_at").and_then(JsonValue::as_str),
        Some(original_created.as_str()),
        "undo of delete must preserve the snapshot's original created_at"
    );
    assert_eq!(
        main.get("updated_at").and_then(JsonValue::as_str),
        Some(original_updated.as_str()),
        "undo of delete must preserve the snapshot's original updated_at"
    );
    assert_eq!(main, deleted.deleted);
}

/// A damaged journal line: saves go on, say so, and undo stops at the line.
#[test]
fn saves_go_on_past_a_damaged_journal_line_and_undo_stops_at_it() {
    let store = Store::new("damaged-line");
    save(&store, "a", "t1");
    save(&store, "b", "t2");
    let journal = store.root.join("journal.jsonl");
    let text = std::fs::read_to_string(&journal).unwrap();
    let (first, second) = text.split_once('\n').unwrap();
    let damaged = format!("{}\n{second}", &first[..first.len() - 4]);
    std::fs::write(&journal, &damaged).unwrap();
    // Damage after the last row too, so that the boundary is a known tip.
    let damaged = format!("{damaged}not a row\n");
    std::fs::write(&journal, &damaged).unwrap();

    let tip = |store: &Store| {
        let head = store.read_head_json("main").unwrap();
        head.get("checkpoint_id").cloned().unwrap()
    };
    let before = tip(&store);
    let third = save(&store, "c", "t3");
    let notice = third
        .notices
        .iter()
        .find(|notice| notice.get("code") == Some(&JsonValue::from("journal/damaged-line")))
        .expect("the save says that the journal is damaged");
    assert_eq!(notice.get("level"), Some(&JsonValue::from("loud")));
    assert_eq!(
        notice.get("lines"),
        Some(&JsonValue::Array(vec![
            JsonValue::Int(1),
            JsonValue::Int(3)
        ]))
    );
    assert!(store.journal_bytes().starts_with(damaged.as_bytes()));

    let undone = undo(&store.publisher(), || FIXED_MS, false).unwrap();
    assert!(!undone.notices.is_empty());
    assert_eq!(tip(&store), before);
    let bytes = store.journal_bytes();
    let error = undo(&store.publisher(), || FIXED_MS, true).unwrap_err();
    assert_eq!(error.code, "journal/torn-interior");
    assert_eq!(tip(&store), before);
    assert_eq!(store.journal_bytes(), bytes);
    redo(&store.publisher(), || FIXED_MS).unwrap();
    assert_eq!(
        tip(&store).as_str(),
        Some(third.record.id().as_str()),
        "redo takes back the undo that was done after the damage"
    );
}

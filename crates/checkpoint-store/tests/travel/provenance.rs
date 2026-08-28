use super::support::{save_env, Store, FIXED_MS};
use checkpoint_format::JsonValue;
use checkpoint_store::{delete_head, redo, undo};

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

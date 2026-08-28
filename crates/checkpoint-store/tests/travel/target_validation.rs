use super::support::{
    apply_snapshot, assert_bad_target_error, malformed_target_values, save, wanted_head, Store,
    FIXED_MS,
};
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_store::undo;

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

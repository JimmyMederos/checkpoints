//! Issue #70 / HAZARDS H174:
//! 1. Undo/redo head recreation restores the snapshot's raw head object
//!    verbatim through `HeadStore::restore_raw`, preserving `workspace`,
//!    `reclaimed_at`, `created_at`, `updated_at`, `rescue`, move metadata, and
//!    any extra fields, while validating every recreated head before writing.
//! 2. `rescue_head_name` shortens long bases deterministically so generated
//!    names (including `-2..-999` collision suffixes) never exceed the 128-char
//!    head-name limit, while existing over-long head files remain readable.

use std::sync::Mutex;

use super::support::{apply_snapshot, payload, save, save_on, Store, FIXED_MS};
use checkpoint_format::heads::head_filename;
use checkpoint_format::{canonicalize, iso_ms_utc, JsonObject, JsonValue};
use checkpoint_history::StoreReader;
use checkpoint_store::{
    checkpoint, delete_head, fork, garbage_collect, overwrite_head, redo, undo, CheckpointArgs,
    CreateOptions, ForkArgs, GcRequest, HeadStore, MoveOptions, OverwriteArgs,
};

pub(super) const DAY_MS: u64 = 86_400_000;
static GC_ENV_LOCK: Mutex<()> = Mutex::new(());

pub(super) fn head_file_bytes(store: &Store, name: &str) -> Vec<u8> {
    let encoded = head_filename(name).unwrap();
    std::fs::read(store.root.join("heads").join(encoded)).unwrap()
}

pub(super) fn with_gc_now<T>(now_ms: u64, run: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            std::env::remove_var("CHECKPOINT_RS_NOW_MS");
        }
    }
    let _guard = GC_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("CHECKPOINT_RS_NOW_MS", now_ms.to_string());
    let _reset = Reset;
    run()
}

fn seed_workspace_rescue_head(
    store: &Store,
    ws_id: &str,
    created_ms: u64,
    reclaimed_ms: u64,
    extra: Option<(&str, JsonValue)>,
) -> Vec<u8> {
    let publisher = store.publisher();
    checkpoint(
        &publisher,
        "proj",
        "root",
        move || created_ms,
        &CheckpointArgs {
            lanes: Vec::new(),
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts: "2026-08-01T00:00:00.000Z",
            parent: None,
            head: Some(ws_id),
            promote: false,
            source_tree: None,
            message: Some("ws save 1"),
        },
    )
    .unwrap();
    checkpoint(
        &publisher,
        "proj",
        "root",
        move || created_ms + 5_000,
        &CheckpointArgs {
            lanes: Vec::new(),
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts: "2026-08-01T00:00:05.000Z",
            parent: None,
            head: Some(ws_id),
            promote: false,
            source_tree: None,
            message: Some("ws save 2"),
        },
    )
    .unwrap();
    HeadStore::new(&publisher)
        .with_now_epoch_ms(move || reclaimed_ms)
        .stamp_workspace_rescue(ws_id, ws_id)
        .unwrap();

    if let Some((key, value)) = extra {
        let mut head = store.read_head_json(ws_id).unwrap();
        head.set(key, value);
        let path = store.root.join("heads").join(head_filename(ws_id).unwrap());
        std::fs::write(path, canonicalize(&JsonValue::Object(head)).unwrap()).unwrap();
    }
    head_file_bytes(store, ws_id)
}

#[test]
fn undo_delete_preserves_workspace_rescue_fields_and_gc_retention() {
    let store = Store::new("undo-delete-ws-rescue-gc");
    let main = checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs {
            lanes: Vec::new(),
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts: "2026-08-01T00:00:00.000Z",
            parent: None,
            head: None,
            promote: false,
            source_tree: None,
            message: Some("main save"),
        },
    )
    .unwrap();

    let ws_id = "ws-0000000000000001";
    let created_ms = FIXED_MS;
    let reclaimed_ms = FIXED_MS + 2 * DAY_MS;
    let delete_ms = FIXED_MS + 10 * DAY_MS;
    let undo_ms = FIXED_MS + 11 * DAY_MS;

    let before_bytes = seed_workspace_rescue_head(
        &store,
        ws_id,
        created_ms,
        reclaimed_ms,
        Some(("custom_note", JsonValue::from("keep-me"))),
    );

    delete_head(&store.publisher(), move || delete_ms, ws_id, false).unwrap();
    assert!(store.read_head_json(ws_id).is_none());

    undo(&store.publisher(), move || undo_ms, false).unwrap();
    assert_eq!(
        head_file_bytes(&store, ws_id),
        before_bytes,
        "undo of delete must restore every field byte-for-byte"
    );

    let restored = store.read_head_json(ws_id).unwrap();
    assert_eq!(restored.get("workspace"), Some(&JsonValue::from(ws_id)));
    assert_eq!(restored.get("rescue"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        restored.get("reclaimed_at"),
        Some(&JsonValue::from(iso_ms_utc(reclaimed_ms as i64)))
    );
    assert_eq!(
        restored.get("created_at"),
        Some(&JsonValue::from(iso_ms_utc(created_ms as i64)))
    );
    assert_eq!(
        restored.get("custom_note"),
        Some(&JsonValue::from("keep-me"))
    );

    // Add 10 ordinary rescue heads (cap is 8). The restored workspace rescue
    // must NOT count against the cap of 8 and must be kept for 30 days from
    // its original reclaimed_at.
    let tip = main.record.id().into_string();
    for i in 0..10_u64 {
        let name = format!("pre-ordinary-0817-{}", i + 2);
        let ts_ms = FIXED_MS + (i + 1) * 1_000;
        let publisher = store.publisher();
        HeadStore::new(&publisher)
            .with_now_epoch_ms(move || ts_ms)
            .create(
                &name,
                &tip,
                &CreateOptions {
                    promoted: false,
                    forked_from: Some("main"),
                    rescue: true,
                },
            )
            .unwrap();
    }

    // 15 days after reclaim (still well within 30 days): GC closes only the 2
    // oldest ordinary rescues; the workspace rescue survives and is NOT counted
    // in the ordinary rescue cap.
    let outcome = with_gc_now(reclaimed_ms + 15 * DAY_MS, || {
        garbage_collect(GcRequest {
            root: store.root.clone(),
            consented: true,
            project_id: Some("proj".to_string()),
        })
        .unwrap()
    });
    let rescue_report = outcome
        .payload
        .get("rescue_heads")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(
        rescue_report.get("counted"),
        Some(&JsonValue::Int(10)),
        "workspace rescue must not be counted as an ordinary rescue"
    );
    let closed: Vec<&str> = rescue_report
        .get("closed")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(|row| row.as_object()?.get("name")?.as_str())
        .collect();
    assert_eq!(closed.len(), 2, "{closed:?}");
    assert!(
        !closed.contains(&ws_id),
        "workspace rescue must survive within 30 days: {closed:?}"
    );
    assert!(store.read_head_json(ws_id).is_some());

    // 31 days after original reclaimed_at (only 22 days after undo_ms): GC
    // closes the workspace rescue by age from its original reclaimed_at.
    let aged = with_gc_now(reclaimed_ms + 31 * DAY_MS, || {
        garbage_collect(GcRequest {
            root: store.root.clone(),
            consented: true,
            project_id: Some("proj".to_string()),
        })
        .unwrap()
    });
    let closed_aged: Vec<&str> = aged
        .payload
        .get("rescue_heads")
        .and_then(JsonValue::as_object)
        .unwrap()
        .get("closed")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(|row| row.as_object()?.get("name")?.as_str())
        .collect();
    assert_eq!(closed_aged, vec![ws_id]);
    assert!(store.read_head_json(ws_id).is_none());
}

#[test]
fn workspace_rescue_delete_undo_redo_undo_round_trip_is_byte_for_byte_equal() {
    let store = Store::new("ws-rescue-round-trip");
    save(&store, "main-a", "2026-08-01T00:00:00.000Z");

    let ws_id = "ws-0000000000000002";
    let before_bytes = seed_workspace_rescue_head(
        &store,
        ws_id,
        FIXED_MS,
        FIXED_MS + DAY_MS,
        Some((
            "extra_meta",
            JsonValue::Object(JsonObject::from([("n", JsonValue::Int(42))])),
        )),
    );

    delete_head(&store.publisher(), || FIXED_MS + 2 * DAY_MS, ws_id, false).unwrap();
    assert!(store.read_head_json(ws_id).is_none());

    // 1st undo -> byte-for-byte equal.
    undo(&store.publisher(), || FIXED_MS + 3 * DAY_MS, false).unwrap();
    assert_eq!(head_file_bytes(&store, ws_id), before_bytes);

    // 1st redo -> deleted again.
    redo(&store.publisher(), || FIXED_MS + 4 * DAY_MS).unwrap();
    assert!(store.read_head_json(ws_id).is_none());

    // 2nd undo -> still byte-for-byte equal.
    undo(&store.publisher(), || FIXED_MS + 5 * DAY_MS, false).unwrap();
    assert_eq!(head_file_bytes(&store, ws_id), before_bytes);

    // Repeated cycle (2nd redo -> 3rd undo) -> still byte-for-byte equal.
    redo(&store.publisher(), || FIXED_MS + 6 * DAY_MS).unwrap();
    assert!(store.read_head_json(ws_id).is_none());
    undo(&store.publisher(), || FIXED_MS + 7 * DAY_MS, false).unwrap();
    assert_eq!(head_file_bytes(&store, ws_id), before_bytes);
}

#[test]
fn fork_overwrite_and_checkpoint_undo_redo_preserve_exact_heads() {
    // 1. Initial checkpoint creation -> undo -> redo preserves original head bytes.
    let store = Store::new("checkpoint-create-roundtrip");
    save(&store, "a", "t1");
    let initial_main_bytes = head_file_bytes(&store, "main");
    undo(&store.publisher(), || FIXED_MS + 10_000, false).unwrap();
    assert!(store.read_head_json("main").is_none());
    redo(&store.publisher(), || FIXED_MS + 20_000).unwrap();
    assert_eq!(head_file_bytes(&store, "main"), initial_main_bytes);

    // 2. Fork -> undo -> redo preserves original fork bytes (including timestamps).
    fork(
        &store.publisher(),
        || FIXED_MS + 30_000,
        &ForkArgs {
            at_record: "main",
            new_name: Some("side"),
            set_current: false,
            confirm: true,
            rescue: false,
        },
    )
    .unwrap();
    let fork_bytes = head_file_bytes(&store, "side");
    undo(&store.publisher(), || FIXED_MS + 40_000, false).unwrap();
    assert!(store.read_head_json("side").is_none());
    redo(&store.publisher(), || FIXED_MS + 50_000).unwrap();
    assert_eq!(head_file_bytes(&store, "side"), fork_bytes);

    // 3. Overwrite of a workspace rescue head -> undo -> redo preserves
    //    workspace fields on the moved head AND exact bytes of the rescue head.
    let ws_id = "ws-0000000000000003";
    let reclaimed_ms = FIXED_MS + 60_000;
    seed_workspace_rescue_head(&store, ws_id, FIXED_MS + 55_000, reclaimed_ms, None);
    let main_tip = store
        .read_head_json("main")
        .unwrap()
        .get("checkpoint_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let overwritten = overwrite_head(
        &store.publisher(),
        || FIXED_MS + 70_000,
        &OverwriteArgs::new(ws_id, &main_tip, true),
    )
    .unwrap();
    let rescue_name = overwritten
        .rescue_head
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let rescue_bytes = head_file_bytes(&store, &rescue_name);

    undo(&store.publisher(), || FIXED_MS + 80_000, false).unwrap();
    assert!(store.read_head_json(&rescue_name).is_none());
    let ws_after_undo = store.read_head_json(ws_id).unwrap();
    assert_eq!(
        ws_after_undo.get("workspace"),
        Some(&JsonValue::from(ws_id))
    );
    assert_eq!(ws_after_undo.get("rescue"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        ws_after_undo.get("reclaimed_at"),
        Some(&JsonValue::from(iso_ms_utc(reclaimed_ms as i64)))
    );

    redo(&store.publisher(), || FIXED_MS + 90_000).unwrap();
    assert_eq!(head_file_bytes(&store, &rescue_name), rescue_bytes);
    let ws_after_redo = store.read_head_json(ws_id).unwrap();
    assert_eq!(
        ws_after_redo.get("workspace"),
        Some(&JsonValue::from(ws_id))
    );
    assert_eq!(ws_after_redo.get("rescue"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        ws_after_redo.get("reclaimed_at"),
        Some(&JsonValue::from(iso_ms_utc(reclaimed_ms as i64)))
    );

    // 4. Rewound checkpoint -> undo -> redo preserves exact rescue head bytes.
    let first = save_on(&store, "side", "r1", "t1");
    save_on(&store, "side", "r2", "t2");
    store.with_heads(|heads| {
        heads
            .move_head(
                "side",
                first.record.id().as_str(),
                &MoveOptions {
                    reason: "manual-rewind",
                },
            )
            .unwrap();
    });
    let rewound = checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS + 100_000,
        &CheckpointArgs {
            lanes: vec![("files".to_string(), payload("r3"))],
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts: "t3",
            parent: None,
            head: Some("side"),
            promote: false,
            source_tree: None,
            message: None,
        },
    )
    .unwrap();
    let rewound_rescue = rewound.rescue_head.expect("rewound save mints rescue");
    let rewound_rescue_bytes = head_file_bytes(&store, &rewound_rescue);
    undo(&store.publisher(), || FIXED_MS + 110_000, false).unwrap();
    assert!(store.read_head_json(&rewound_rescue).is_none());
    redo(&store.publisher(), || FIXED_MS + 120_000).unwrap();
    assert_eq!(
        head_file_bytes(&store, &rewound_rescue),
        rewound_rescue_bytes
    );
}

#[test]
fn undo_delete_restores_v10_mismatched_name_and_legacy_shapes_without_blocking_stack() {
    let store = Store::new("undo-delete-v10-legacy");
    let first = save(&store, "one", "t1");
    let second = save(&store, "two", "t2");
    let tip = second.record.id().into_string();

    // 1. STORE-FORMAT V10 scenario: `cp heads/main.json heads/backup.json`
    //    leaves embedded `"name": "main"` inside `heads/backup.json`.
    let main_path = store.root.join("heads/main.json");
    let backup_path = store.root.join("heads/backup.json");
    std::fs::copy(&main_path, &backup_path).unwrap();
    assert_eq!(
        store.read_head_json("backup").unwrap().get("name"),
        Some(&JsonValue::from("main"))
    );

    delete_head(&store.publisher(), || FIXED_MS + 10_000, "backup", false).unwrap();
    assert!(store.read_head_json("backup").is_none());

    // Undo MUST succeed (not refuse head/bad-shape), recreate `backup` with
    // `name: "backup"`, keep its other fields, and leave older journal entries
    // reachable behind it.
    undo(&store.publisher(), || FIXED_MS + 20_000, false).unwrap();
    let backup = store.read_head_json("backup").unwrap();
    assert_eq!(backup.get("name"), Some(&JsonValue::from("backup")));
    assert_eq!(
        backup.get("checkpoint_id"),
        Some(&JsonValue::from(tip.as_str()))
    );
    assert_eq!(
        backup.get("previous_checkpoint_id"),
        Some(&JsonValue::from(first.record.id().as_str()))
    );

    // Undo stack is NOT wedged: stepping further back reaches the older save on `main`.
    undo(&store.publisher(), || FIXED_MS + 30_000, true).unwrap();
    assert_eq!(
        store
            .read_head_json("main")
            .unwrap()
            .get("checkpoint_id")
            .and_then(JsonValue::as_str),
        Some(first.record.id().as_str())
    );
    // Redo back to `second` so both saves are in place for the remaining checks.
    redo(&store.publisher(), || FIXED_MS + 35_000).unwrap();

    // 2. Minimal head accepted by main: only `name` + `checkpoint_id`
    //    (missing `promoted`, `forked_from`, `created_at`, `updated_at`).
    let minimal = JsonObject::from([
        ("name", JsonValue::from("minimal")),
        ("checkpoint_id", JsonValue::from(tip.as_str())),
    ]);
    std::fs::write(
        store.root.join("heads/minimal.json"),
        canonicalize(&JsonValue::Object(minimal)).unwrap(),
    )
    .unwrap();
    delete_head(&store.publisher(), || FIXED_MS + 40_000, "minimal", false).unwrap();
    undo(&store.publisher(), || FIXED_MS + 45_000, false).unwrap();
    let restored_min = store.read_head_json("minimal").unwrap();
    assert_eq!(restored_min.get("name"), Some(&JsonValue::from("minimal")));
    assert_eq!(
        restored_min.get("checkpoint_id"),
        Some(&JsonValue::from(tip.as_str()))
    );

    // 2b. A journal snapshot entry missing `name` altogether (e.g. from a
    //     hand-built snapshot) also restores with `name` set to the target.
    let nameless_state = JsonObject::from([
        (
            "heads",
            JsonValue::Object(JsonObject::from([(
                "nameless",
                JsonValue::Object(JsonObject::from([(
                    "checkpoint_id",
                    JsonValue::from(tip.as_str()),
                )])),
            )])),
        ),
        ("current", JsonValue::from("main")),
    ]);
    apply_snapshot(&store, &nameless_state).unwrap();
    let restored_nameless = store.read_head_json("nameless").unwrap();
    assert_eq!(
        restored_nameless.get("name"),
        Some(&JsonValue::from("nameless"))
    );
    assert_eq!(
        restored_nameless.get("checkpoint_id"),
        Some(&JsonValue::from(tip.as_str()))
    );

    // 3. Legacy/foreign field types accepted by main: wrong embedded `name`,
    //    non-boolean `promoted`, non-string `forked_from`, null move fields,
    //    missing timestamps, plus extra unknown field.
    let legacy = JsonObject::from([
        ("name", JsonValue::from("wrong-name")),
        ("checkpoint_id", JsonValue::from(tip.as_str())),
        ("promoted", JsonValue::Int(1)),
        ("forked_from", JsonValue::Int(7)),
        ("previous_checkpoint_id", JsonValue::Null),
        ("last_move_reason", JsonValue::Null),
        ("custom", JsonValue::from("preserved")),
    ]);
    std::fs::write(
        store.root.join("heads/legacy-shape.json"),
        canonicalize(&JsonValue::Object(legacy)).unwrap(),
    )
    .unwrap();
    delete_head(
        &store.publisher(),
        || FIXED_MS + 50_000,
        "legacy-shape",
        false,
    )
    .unwrap();
    undo(&store.publisher(), || FIXED_MS + 55_000, false).unwrap();
    let restored_legacy = store.read_head_json("legacy-shape").unwrap();
    assert_eq!(
        restored_legacy.get("name"),
        Some(&JsonValue::from("legacy-shape"))
    );
    assert_eq!(restored_legacy.get("promoted"), Some(&JsonValue::Int(1)));
    assert_eq!(
        restored_legacy.get("custom"),
        Some(&JsonValue::from("preserved"))
    );

    // Store listing works cleanly across all restored heads.
    let listed = StoreReader::new(&store.root).heads.list().unwrap();
    let listed_names: Vec<&str> = listed
        .iter()
        .filter_map(|h| h.as_object()?.get("name")?.as_str())
        .collect();
    assert!(listed_names.contains(&"backup"), "{listed_names:?}");
    assert!(listed_names.contains(&"minimal"), "{listed_names:?}");
    assert!(listed_names.contains(&"legacy-shape"), "{listed_names:?}");
}

#[test]
fn apply_head_state_validates_recreated_head_before_any_write() {
    let store = Store::new("validate-before-write");
    let saved = save(&store, "a", "t1");
    let tip = saved.record.id().as_str().to_string();
    store.with_heads(|heads| {
        heads
            .create("victim", &tip, &CreateOptions::default())
            .unwrap();
    });

    let valid_base = |name: &str| {
        JsonObject::from([
            ("name", JsonValue::from(name)),
            ("checkpoint_id", JsonValue::from(tip.as_str())),
            ("promoted", JsonValue::Bool(false)),
            ("forked_from", JsonValue::Null),
            ("created_at", JsonValue::from("2026-08-17T20:53:20.000Z")),
            ("updated_at", JsonValue::from("2026-08-17T20:53:20.000Z")),
        ])
    };

    let cases: Vec<(&str, JsonObject, &str)> = vec![
        (
            "bad-rescue-type",
            {
                let mut h = valid_base("bad-rescue");
                h.set("rescue", JsonValue::from("true"));
                h
            },
            "head/bad-shape",
        ),
        (
            "bad-workspace-type",
            {
                let mut h = valid_base("bad-ws");
                h.set("workspace", JsonValue::Int(7));
                h
            },
            "head/bad-shape",
        ),
        (
            "bad-reclaimed-at-type",
            {
                let mut h = valid_base("bad-reclaimed");
                h.set("reclaimed_at", JsonValue::Bool(true));
                h
            },
            "head/bad-shape",
        ),
        (
            "unparseable-reclaimed-at",
            {
                let mut h = valid_base("bad-reclaimed-ts");
                h.set("reclaimed_at", JsonValue::from("not-a-timestamp"));
                h
            },
            "head/bad-shape",
        ),
        (
            "impossible-calendar-reclaimed-at",
            {
                let mut h = valid_base("bad-reclaimed-feb31");
                h.set("reclaimed_at", JsonValue::from("2026-02-31T00:00:00.000Z"));
                h
            },
            "head/bad-shape",
        ),
        (
            "oversized-head",
            {
                let mut h = valid_base("too-big");
                h.set("padding", JsonValue::from("x".repeat(2 * 1024 * 1024 + 64)));
                h
            },
            "fs/budget-exceeded",
        ),
    ];

    for (label, bad_head, expected_code) in cases {
        let before_heads = store.head_names_on_disk();
        let before_victim = head_file_bytes(&store, "victim");
        let target_name = format!("zzz-{label}");
        let mut bad = bad_head;
        bad.set("name", JsonValue::from(target_name.as_str()));
        // Pair an earlier valid Delete with the later invalid Create: the
        // preflight check must refuse before `victim` is deleted.
        let state = JsonObject::from([
            (
                "heads",
                JsonValue::Object(JsonObject::from([
                    ("victim", JsonValue::Null),
                    (target_name.as_str(), JsonValue::Object(bad)),
                ])),
            ),
            ("current", JsonValue::from("main")),
        ]);
        let err = apply_snapshot(&store, &state).unwrap_err();
        assert_eq!(err.code, expected_code, "{label}: {err}");
        assert_eq!(store.head_names_on_disk(), before_heads, "{label}");
        assert_eq!(head_file_bytes(&store, "victim"), before_victim, "{label}");
    }
}

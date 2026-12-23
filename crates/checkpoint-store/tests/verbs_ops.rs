//! Verb orchestration tests: disposable stores,
//! deterministic clocks, real fs. Laws pinned:
//! the rewound-save rescue, the clone case, the name-exhaustion loops,
//! fork/delete/overwrite ceremonies and guards, and byte-exact journal
//! summaries. Crash-seam kill proofs live in `crash_seams_verbs.rs`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{parse_json, JsonValue};
use checkpoint_history::journal::JournalReader;
use checkpoint_store::{
    checkpoint, delete_head, fork, init_store, overwrite_head, CreateOptions, ForkArgs, HeadStore,
    MoveOptions, OverwriteArgs, Publisher,
};

/// 2026-08-17T20:53:20.000Z → rescue/fork date stamps `0817` / `2026-08-17`.
const FIXED_MS: u64 = 1_787_000_000_000;

fn temp_root(label: &str) -> checkpoint_testdir::TestDir {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-store-verbs-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    checkpoint_testdir::TestDir::adopt(path)
}

/// A store at `<scratch>/store`; the scratch directory goes when this drops.
struct Store {
    root: PathBuf,
    _scratch: checkpoint_testdir::TestDir,
}

impl Store {
    fn new(label: &str) -> Self {
        let scratch = temp_root(label);
        let root = scratch.join("store");
        init_store(&root, "proj", "root", || FIXED_MS).unwrap();
        Store {
            root,
            _scratch: scratch,
        }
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
        let value = parse_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
        Some(value.as_object().unwrap().clone())
    }

    fn head_names_on_disk(&self) -> Vec<String> {
        std::fs::read_dir(self.root.join("heads"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.ends_with(".json"))
            .map(|name| name.trim_end_matches(".json").to_string())
            .collect()
    }

    fn journal_rows(&self) -> Vec<JsonValue> {
        JournalReader::new(&self.root).scan().unwrap().rows
    }
}

use checkpoint_format::JsonObject;

fn payload(tag: &str) -> JsonValue {
    JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(format!("{tag}.txt"))),
            ("kind", JsonValue::from("link")),
            ("target", JsonValue::from("to")),
        ]))]),
    )]))
}

/// Save `lanes` on the current/main head through the FULL verb.
fn save(store: &Store, tag: &str, ts: &str) -> checkpoint_store::CheckpointReceipt {
    checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs::new(vec![("files".to_string(), payload(tag))], ts),
    )
    .unwrap()
}

/// Two chained saves on `main` (A → B) followed by a manual rewind of
/// `main` back onto A — the shape a save on this head now rescues.
fn rewound_store(label: &str) -> (Store, String, String) {
    let store = Store::new(label);
    let first = save(&store, "a", "t1");
    let second = save(&store, "b", "t2");
    let a = first.record.id().as_str().to_string();
    let b = second.record.id().as_str().to_string();
    store.with_heads(|heads| {
        heads
            .move_head(
                "main",
                &a,
                &MoveOptions {
                    reason: "manual-rewind",
                },
            )
            .unwrap();
    });
    (store, a, b)
}

use checkpoint_store::CheckpointArgs;

#[test]
fn rewound_save_mints_exactly_one_rescue_notices_loudly_and_snapshots_both_effects() {
    let (store, a, b) = rewound_store("rewound-happy");
    let receipt = save(&store, "c", "t3");

    // Displacement detected by ORDER + confirmed by the bounded walk.
    assert_eq!(receipt.displaced_tip.as_deref(), Some(b.as_str()));
    assert_eq!(
        receipt.rescue_head.as_deref(),
        Some("pre-main-0817"),
        "rescue name = pre-<basis>-<MMDD>"
    );

    // EXACTLY ONE rescue head, sitting at the displaced tip, naming its line.
    let pre_heads: Vec<_> = store
        .head_names_on_disk()
        .into_iter()
        .filter(|name| name.starts_with("pre-main-"))
        .collect();
    assert_eq!(pre_heads, vec!["pre-main-0817".to_string()]);
    let rescue_head = store.read_head_json("pre-main-0817").unwrap();
    assert_eq!(
        rescue_head.get("checkpoint_id"),
        Some(&JsonValue::from(b.as_str()))
    );
    assert_eq!(
        rescue_head.get("forked_from"),
        Some(&JsonValue::from("main"))
    );
    assert_eq!(
        rescue_head.get("rescue"),
        Some(&JsonValue::Bool(true)),
        "rewind-save rescue heads carry the stamp"
    );

    // The loud notice, word-for-word (losing line = B → A = 2 checkpoints).
    let notice = receipt
        .notices
        .iter()
        .find(|n| n.get("code") == Some(&JsonValue::from("head/rewound-save-overwrites")))
        .expect("the rewound-save notice must be loud");
    assert_eq!(notice.get("level"), Some(&JsonValue::from("loud")));
    let c_serial = receipt.record.short_serial().unwrap();
    assert_eq!(
        notice.get("message"),
        Some(&JsonValue::from(format!(
            "Saving on a rewound main is an OVERWRITE: the displaced line's 2 checkpoints stay \
             reachable via fork \"pre-main-0817\", kept until you delete that head. main now \
             points at {c_serial}. Fork the earlier checkpoint first if you meant to keep both \
             lines."
        ))),
    );

    // The head MOVED onto the fresh record whose parent is the rewound tip;
    // `previous_checkpoint_id` names where the move started (the rewound A).
    assert_eq!(
        receipt.head.get("previous_checkpoint_id"),
        Some(&JsonValue::from(a.as_str()))
    );
    assert_eq!(
        receipt.record.parents(),
        Some(&[JsonValue::from(a.as_str())][..])
    );

    // BOTH effects live in BOTH snapshots — undo restoring half is the defect
    // three review rounds each found once.
    let last = store.journal_rows().pop().unwrap();
    let row = last.as_object().unwrap();
    assert_eq!(row.get("command"), Some(&JsonValue::from("checkpoint")));
    for side in ["inverse", "forward"] {
        let snapshot = row.get(side).unwrap().as_object().unwrap();
        let heads = snapshot.get("heads").unwrap().as_object().unwrap();
        assert!(heads.contains_key("main"), "{side} must carry the move");
        assert!(
            heads.contains_key("pre-main-0817"),
            "{side} must carry the rescue mint"
        );
        assert!(snapshot.contains_key("current"));
    }
    let inverse = row.get("inverse").unwrap().as_object().unwrap();
    assert_eq!(
        inverse
            .get("heads")
            .unwrap()
            .as_object()
            .unwrap()
            .get("pre-main-0817"),
        Some(&JsonValue::Null),
        "in the inverse the rescue did not exist yet"
    );
    // Byte-exact summary.
    assert_eq!(
        row.get("summary"),
        Some(&JsonValue::from(format!(
            "checkpoint {c_serial} on \"main\""
        ))),
    );

    drop(store);
}

#[test]
fn clone_case_no_displacement_when_another_head_names_the_tip() {
    let (store, _a, b) = rewound_store("clone-case");

    // A second head still names the old tip: nothing is at risk, so no
    // displacement, no rescue, no notice.
    store.with_heads(|heads| {
        heads
            .create("clone", &b, &CreateOptions::default())
            .unwrap();
    });
    let receipt = save(&store, "c", "t3");

    assert_eq!(receipt.displaced_tip, None);
    assert_eq!(receipt.rescue_head, None);
    assert!(receipt
        .notices
        .iter()
        .all(|n| n.get("code") != Some(&JsonValue::from("head/rewound-save-overwrites"))));
    assert!(store
        .head_names_on_disk()
        .iter()
        .all(|name| !name.starts_with("pre-main-")));
    // Both lines live AND both are named.
    assert_eq!(store.head_names_on_disk().len(), 2);

    drop(store);
}

#[test]
fn rescue_name_collision_loop_takes_the_next_suffix_then_refuses_when_exhausted() {
    // Occupying the bare base pushes the mint to -2.
    let (store, _a, _b) = rewound_store("suffix-loop");
    store.with_heads(|heads| {
        heads
            .create("pre-main-0817", &"f".repeat(64), &CreateOptions::default())
            .unwrap();
    });
    let receipt = save(&store, "c", "t3");
    assert_eq!(receipt.rescue_head.as_deref(), Some("pre-main-0817-2"));
    drop(store);

    // Every candidate taken (base + -2 … -999 = the whole shared-bound loop)
    // refuses head/name-exhausted — AFTER the record landed, leaving the
    // head UNMOVED and the journal UNWRITTEN (the safe direction).
    let (store, a, _b) = rewound_store("suffix-exhaustion");
    store.with_heads(|heads| {
        heads
            .create("pre-main-0817", &"f".repeat(64), &CreateOptions::default())
            .unwrap();
        for counter in 2..checkpoint_store::REWIND_CONFIRM_LIMIT {
            heads
                .create(
                    &format!("pre-main-0817-{counter}"),
                    &"f".repeat(64),
                    &CreateOptions::default(),
                )
                .unwrap();
        }
    });
    let err = checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs::new(vec![("files".to_string(), payload("c"))], "t3"),
    )
    .unwrap_err();
    assert_eq!(err.code, "head/name-exhausted");
    assert_eq!(
        err.message,
        "cannot derive a free rescue head name from pre-main-0817"
    );
    assert_eq!(
        err.detail.get("base"),
        Some(&JsonValue::from("pre-main-0817"))
    );
    // Nothing moved: main still sits on the rewound tip, no rescue exists,
    // and the command was never journalled.
    assert_eq!(
        store.read_head_json("main").unwrap().get("checkpoint_id"),
        Some(&JsonValue::from(a.as_str()))
    );
    let rows = store.journal_rows();
    assert_eq!(rows.len(), 2, "the refused save must not journal");
    assert_eq!(
        rows.last().unwrap().as_object().unwrap().get("command"),
        Some(&JsonValue::from("checkpoint"))
    );

    drop(store);
}

#[test]
fn fork_creates_a_head_without_moving_anything_and_journals_the_exact_summary() {
    let store = Store::new("fork-happy");
    let first = save(&store, "a", "t1");
    save(&store, "b", "t2");
    let a = first.record.id().as_str().to_string();
    let a_serial = first.record.short_serial().unwrap().to_string();
    let main_before = store.read_head_json("main").unwrap();

    let receipt = fork(
        &store.publisher(),
        || FIXED_MS,
        &ForkArgs {
            at_record: &a,
            new_name: Some("side"),
            set_current: false,
            confirm: true,
            rescue: false,
        },
    )
    .unwrap();

    assert_eq!(receipt.named, "explicit");
    assert_eq!(receipt.at_id, a);
    assert!(!receipt.loaded);
    let side = receipt.head;
    assert_eq!(
        side.get("checkpoint_id"),
        Some(&JsonValue::from(a.as_str()))
    );
    assert_eq!(side.get("forked_from"), Some(&JsonValue::from(a.as_str())));
    // Nothing else moved: main keeps its tip, current keeps its name.
    assert_eq!(
        store.read_head_json("main").unwrap().get("checkpoint_id"),
        main_before.get("checkpoint_id")
    );
    store.with_heads(|heads| assert_eq!(heads.current().unwrap().as_deref(), Some("main")));

    let last = store.journal_rows().pop().unwrap();
    let row = last.as_object().unwrap();
    assert_eq!(row.get("command"), Some(&JsonValue::from("fork")));
    assert_eq!(
        row.get("summary"),
        Some(&JsonValue::from(format!(
            "fork of {a_serial} into \"side\""
        ))),
        "journal summaries are byte-exact"
    );
    let inverse = row.get("inverse").unwrap().as_object().unwrap();
    assert_eq!(
        inverse
            .get("heads")
            .unwrap()
            .as_object()
            .unwrap()
            .get("side"),
        Some(&JsonValue::Null)
    );
    drop(store);
}

#[test]
fn fork_prefers_a_head_target_and_preserves_the_resolved_fact() {
    let store = Store::new("fork-head-target");
    let first = save(&store, "a", "t1");
    let id = first.record.id().as_str().to_string();

    let receipt = fork(
        &store.publisher(),
        || FIXED_MS,
        &ForkArgs {
            at_record: "main",
            new_name: Some("side"),
            set_current: false,
            confirm: true,
            rescue: false,
        },
    )
    .unwrap();

    assert_eq!(receipt.from.kind.as_str(), "head");
    assert_eq!(receipt.from.head.as_deref(), Some("main"));
    assert_eq!(receipt.from.id, id);
    assert_eq!(receipt.at_id, id);
    assert_eq!(
        receipt.head.get("forked_from"),
        Some(&JsonValue::from("main"))
    );
    assert_eq!(
        store
            .journal_rows()
            .last()
            .and_then(JsonValue::as_object)
            .and_then(|row| row.get("summary")),
        Some(&JsonValue::from("fork of main into \"side\""))
    );
    drop(store);
}

#[test]
fn fork_default_name_carries_provenance_and_set_current_moves_only_current() {
    let store = Store::new("fork-default");
    let first = save(&store, "a", "t1");
    let a = first.record.id().as_str().to_string();
    let a_serial = first.record.short_serial().unwrap().to_string();

    let receipt = fork(
        &store.publisher(),
        || FIXED_MS,
        &ForkArgs {
            at_record: &a,
            new_name: None,
            set_current: false,
            confirm: true,
            rescue: false,
        },
    )
    .unwrap();
    assert_eq!(receipt.named, "default");
    assert_eq!(
        receipt.head.get("name"),
        Some(&JsonValue::from(format!("from-{a_serial}-2026-08-17")))
    );

    // set_current opens the load window: the head moves AND current follows.
    let second = fork(
        &store.publisher(),
        || FIXED_MS,
        &ForkArgs {
            at_record: &a,
            new_name: Some("loaded"),
            set_current: true,
            confirm: true,
            rescue: false,
        },
    )
    .unwrap();
    assert!(second.loaded);
    store.with_heads(|heads| assert_eq!(heads.current().unwrap().as_deref(), Some("loaded")));
    drop(store);
}

#[test]
fn fork_refusals_bad_name_exists_and_unknown_record() {
    let store = Store::new("fork-refusals");
    let first = save(&store, "a", "t1");
    let a = first.record.id().as_str().to_string();
    store.with_heads(|heads| {
        heads
            .create("taken", &a, &CreateOptions::default())
            .unwrap();
    });

    let err = fork(
        &store.publisher(),
        || FIXED_MS,
        &ForkArgs {
            at_record: &a,
            new_name: Some("bad name"),
            set_current: false,
            confirm: true,
            rescue: false,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "head/bad-name");

    let err = fork(
        &store.publisher(),
        || FIXED_MS,
        &ForkArgs {
            at_record: &a,
            new_name: Some("taken"),
            set_current: false,
            confirm: true,
            rescue: false,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "head/exists");
    // The refusal never touched the existing head.
    assert_eq!(
        store.read_head_json("taken").unwrap().get("checkpoint_id"),
        Some(&JsonValue::from(a.as_str()))
    );

    let missing = "f".repeat(64);
    let err = fork(
        &store.publisher(),
        || FIXED_MS,
        &ForkArgs {
            at_record: &missing,
            new_name: Some("anywhere"),
            set_current: false,
            confirm: true,
            rescue: false,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "record/missing");

    // And NOTHING was created by any refused attempt.
    assert!(store.read_head_json("anywhere").is_none());
    drop(store);
}

#[test]
fn delete_guards_fire_in_order_then_removal_journals_a_recreating_inverse() {
    let store = Store::new("delete-guards");
    let first = save(&store, "a", "t1");
    let a = first.record.id().as_str().to_string();
    store.with_heads(|heads| {
        heads
            .create("promoted-fork", &a, &CreateOptions::default())
            .unwrap();
        heads.set_promoted("promoted-fork", true).unwrap();
        heads
            .create("plain-fork", &a, &CreateOptions::default())
            .unwrap();
        // main is CURRENT *and* promoted: order demands delete-current wins.
        heads.set_promoted("main", true).unwrap();
    });

    // 1. current beats everything.
    let err = delete_head(&store.publisher(), || FIXED_MS, "main", false).unwrap_err();
    assert_eq!(err.code, "head/delete-current");
    assert_eq!(err.detail.get("current"), Some(&JsonValue::from("main")));

    // Un-promote main; now the promoted guard speaks for ITS head.
    store.with_heads(|heads| heads.set_promoted("main", false).unwrap());
    let err = delete_head(&store.publisher(), || FIXED_MS, "promoted-fork", false).unwrap_err();
    assert_eq!(err.code, "head/delete-promoted");
    // A legacy truthy `promoted: 1` pins the head too, as GC reads it.
    store.with_heads(|heads| {
        let legacy = JsonObject::from([
            ("checkpoint_id", JsonValue::from(a.as_str())),
            ("promoted", JsonValue::Int(1)),
        ]);
        heads.restore_raw("truthy-fork", &legacy).unwrap();
    });
    let err = delete_head(&store.publisher(), || FIXED_MS, "truthy-fork", false).unwrap_err();
    assert_eq!(err.code, "head/delete-promoted");
    assert!(store.read_head_json("truthy-fork").is_some());

    // 3. last remaining head (a lone, non-current, unpromoted one).
    let lone = Store::new("delete-lone");
    lone.with_heads(|heads| {
        heads.create("solo", &a, &CreateOptions::default()).unwrap();
    });
    let err = delete_head(&lone.publisher(), || FIXED_MS, "solo", false).unwrap_err();
    assert_eq!(err.code, "head/delete-last");
    assert!(
        lone.read_head_json("solo").is_some(),
        "refusal removed nothing"
    );
    drop(lone);

    // Happy path: plain removal + journal entry whose inverse recreates it.
    let receipt = delete_head(&store.publisher(), || FIXED_MS, "plain-fork", false).unwrap();
    assert_eq!(
        receipt.deleted.get("name"),
        Some(&JsonValue::from("plain-fork"))
    );
    assert!(store.read_head_json("plain-fork").is_none());
    assert_eq!(
        receipt.safety_net,
        "the checkpoints this head reached remain on disk and reachable by id until retention \
         collects them"
    );
    let last = store.journal_rows().pop().unwrap();
    let row = last.as_object().unwrap();
    assert_eq!(row.get("command"), Some(&JsonValue::from("delete")));
    assert_eq!(
        row.get("summary"),
        Some(&JsonValue::from("delete of head \"plain-fork\""))
    );
    let inverse_head = row
        .get("inverse")
        .unwrap()
        .as_object()
        .unwrap()
        .get("heads")
        .unwrap()
        .as_object()
        .unwrap()
        .get("plain-fork")
        .unwrap()
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        inverse_head.get("checkpoint_id"),
        Some(&JsonValue::from(a.as_str())),
        "undo would RECREATE the head from this snapshot"
    );
    drop(store);
}

#[test]
fn overwrite_ceremony_refuses_unconfirmed_then_confirmed_flow_rescues_and_moves() {
    let (store, a, b) = rewound_store("overwrite"); // main@A, B dangling
                                                    // Give the overwrite a real losing LINE: move main onto B first.
    store.with_heads(|heads| {
        heads
            .move_head("main", &b, &MoveOptions { reason: "forward" })
            .unwrap();
    });

    // CEREMONY FIRST: unconfirmed refuses with the consequence, untouched.
    let err = overwrite_head(
        &store.publisher(),
        || FIXED_MS,
        &OverwriteArgs::new("main", &a, false),
    )
    .unwrap_err();
    assert_eq!(err.code, "ceremony/confirmation-required");
    let consequence = err.detail.get("consequence").unwrap().as_object().unwrap();
    assert_eq!(consequence.get("verb"), Some(&JsonValue::from("overwrite")));
    assert_eq!(consequence.get("head"), Some(&JsonValue::from("main")));
    assert_eq!(
        consequence.get("losing_tip"),
        Some(&JsonValue::from(b.as_str()))
    );
    assert_eq!(
        consequence.get("rescue_head"),
        Some(&JsonValue::from("pre-main-0817"))
    );
    assert_eq!(
        consequence.get("checkpoints_preserved"),
        Some(&JsonValue::Int(2))
    );
    assert_eq!(consequence.get("destructive"), Some(&JsonValue::Bool(true)));
    let a_serial = {
        let records =
            checkpoint_history::records::RecordStoreReader::new(store.root.join("records"));
        records
            .read(&checkpoint_format::RecordId::new(a.clone()).unwrap())
            .unwrap()
            .short_serial()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        err.message,
        format!(
            "Overwriting main: main's 2 checkpoints stay reachable via fork \
             \"pre-main-0817\", kept until you delete that head. main will point at \
             {a_serial}."
        )
    );
    // Untouched by the refusal.
    assert!(store.read_head_json("pre-main-0817").is_none());
    assert_eq!(
        store.read_head_json("main").unwrap().get("checkpoint_id"),
        Some(&JsonValue::from(b.as_str()))
    );

    // Confirmed flow: rescue minted BEFORE the move, then the move.
    let receipt = overwrite_head(
        &store.publisher(),
        || FIXED_MS,
        &OverwriteArgs::new("main", &a, true),
    )
    .unwrap();
    assert_eq!(receipt.previous_checkpoint_id, b);
    assert_eq!(receipt.from_id, a);
    assert_eq!(receipt.from.kind.as_str(), "checkpoint");
    assert_eq!(receipt.from.head, None);
    assert_eq!(receipt.from.id, a);
    assert_eq!(
        receipt.rescue_head.get("checkpoint_id"),
        Some(&JsonValue::from(b.as_str()))
    );
    assert_eq!(
        receipt.rescue_head.get("forked_from"),
        Some(&JsonValue::from("main"))
    );
    assert_eq!(
        receipt.head.get("checkpoint_id"),
        Some(&JsonValue::from(a.as_str()))
    );
    // The rescue head is STAMPED; the overwritten head is not.
    assert_eq!(
        store.read_head_json("pre-main-0817").unwrap().get("rescue"),
        Some(&JsonValue::Bool(true))
    );
    assert!(store
        .read_head_json("main")
        .unwrap()
        .get("rescue")
        .is_none());

    let last = store.journal_rows().pop().unwrap();
    let row = last.as_object().unwrap();
    assert_eq!(row.get("command"), Some(&JsonValue::from("overwrite")));
    assert_eq!(
        row.get("summary"),
        Some(&JsonValue::from("overwrite of main"))
    );
    for side in ["inverse", "forward"] {
        let heads = row
            .get(side)
            .unwrap()
            .as_object()
            .unwrap()
            .get("heads")
            .unwrap()
            .as_object()
            .unwrap();
        assert!(heads.contains_key("main") && heads.contains_key("pre-main-0817"));
    }
    drop(store);
}

/// A head whose `checkpoint_id` is not an id is not a head with no history:
/// going on would copy the damage into a rescue head and a journal row that
/// `undo` cannot reverse.
#[test]
fn overwrite_of_a_head_without_a_real_id_refuses_and_writes_nothing() {
    let (store, a, b) = rewound_store("overwrite-bad-id");
    let head_path = store.root.join("heads/main.json");
    for bad in [
        None,
        Some(JsonValue::Null),
        Some(JsonValue::from("")),
        Some(JsonValue::from("not-an-id")),
        Some(JsonValue::Int(7)),
    ] {
        let mut head = store.read_head_json("main").unwrap();
        head.remove("checkpoint_id");
        if let Some(value) = &bad {
            head.set("checkpoint_id", value.clone());
        }
        let text = checkpoint_format::stringify_json(&JsonValue::Object(head)).unwrap();
        std::fs::write(&head_path, &text).unwrap();
        let journal = std::fs::read(store.root.join("journal.jsonl")).unwrap();

        for target in [&a, &b] {
            for confirm in [false, true] {
                let error = overwrite_head(
                    &store.publisher(),
                    || FIXED_MS,
                    &OverwriteArgs::new("main", target, confirm),
                )
                .expect_err("a damaged head must refuse");
                assert_eq!(error.code, "record/bad-id", "{bad:?} confirm={confirm}");
            }
        }
        assert_eq!(store.head_names_on_disk(), ["main"], "{bad:?}");
        assert_eq!(std::fs::read_to_string(&head_path).unwrap(), text);
        assert_eq!(
            std::fs::read(store.root.join("journal.jsonl")).unwrap(),
            journal
        );
    }
}

/// The rescue head preserves the line of the head that is overwritten. A
/// damaged old record is in that line all the same; a damaged tip is no line.
#[test]
fn overwrite_refuses_a_damaged_tip_and_goes_on_past_damage_below_it() {
    for (label, damaged_is_tip) in [("overwrite-tip", true), ("overwrite-below", false)] {
        let (store, a, b) = rewound_store(label);
        store.with_heads(|heads| {
            let forward = MoveOptions { reason: "forward" };
            heads.move_head("main", &b, &forward).unwrap();
        });
        let target = save(&store, "c", "t3").record.id().as_str().to_string();
        store.with_heads(|heads| {
            let back = MoveOptions { reason: "back" };
            heads.move_head("main", &b, &back).unwrap();
        });
        let damaged = if damaged_is_tip { &b } else { &a };
        let record = store.root.join("records").join(&damaged[..2]);
        std::fs::write(record.join(format!("{damaged}.json")), "{}").unwrap();

        let outcome = overwrite_head(
            &store.publisher(),
            || FIXED_MS,
            &OverwriteArgs::new("main", &target, true),
        );
        if damaged_is_tip {
            assert!(outcome.unwrap_err().code.starts_with("record/"));
            assert_eq!(store.head_names_on_disk(), ["main"]);
        } else {
            let receipt = outcome.unwrap();
            assert_eq!(receipt.previous_checkpoint_id, b);
        }
    }
}

#[test]
fn every_verb_wraps_in_the_real_store_lock() {
    // While a lock is held under another LIVE owner, every verb refuses
    // lock/held instead of writing.
    let (store, a, _b) = rewound_store("lock-wraps");
    let mut holder = checkpoint_store::StoreLock::new(&store.root).unwrap();
    holder.acquire("probe-holder").unwrap();

    for attempted in ["checkpoint", "fork", "delete-head", "overwrite"] {
        let err = match attempted {
            "checkpoint" => checkpoint(
                &store.publisher(),
                "proj",
                "root",
                || FIXED_MS,
                &CheckpointArgs::new(vec![], "t9"),
            )
            .unwrap_err(),
            "fork" => fork(
                &store.publisher(),
                || FIXED_MS,
                &ForkArgs {
                    at_record: &a,
                    new_name: Some("x"),
                    set_current: false,
                    confirm: true,
                    rescue: false,
                },
            )
            .unwrap_err(),
            "delete-head" => {
                delete_head(&store.publisher(), || FIXED_MS, "main", false).unwrap_err()
            }
            _ => overwrite_head(
                &store.publisher(),
                || FIXED_MS,
                &OverwriteArgs::new("main", &a, true),
            )
            .unwrap_err(),
        };
        assert_eq!(
            err.code, "lock/held",
            "{attempted} must take the store lock"
        );
    }
    holder.release().unwrap();
    drop(store);
}

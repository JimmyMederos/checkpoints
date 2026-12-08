//! Issue #70 / HAZARDS H174 (part 2):
//! `rescue_head_name` keeps every candidate that fits within 128 characters
//! unhashed (including 116-119-character bases when no over-limit suffix is
//! needed), switches to a deterministic `<prefix>-<8-hex>` base only when a
//! candidate would exceed 128 characters, and existing over-long head files
//! remain readable on store open and skipped cleanly by GC.

use super::restore_fields::{head_file_bytes, with_gc_now, DAY_MS};
use super::support::{save, save_on, Store, FIXED_MS};
use checkpoint_format::heads::{assert_head_name, MAX_HEAD_NAME_LEN};
use checkpoint_format::{canonicalize, iso_ms_utc, JsonObject, JsonValue};
use checkpoint_history::StoreReader;
use checkpoint_store::{
    checkpoint, garbage_collect, overwrite_head, redo, rescue_head_name, undo, CheckpointArgs,
    CreateOptions, GcRequest, HeadStore, MoveOptions, OverwriteArgs, REWIND_CONFIRM_LIMIT,
};

#[test]
fn long_head_rewound_save_and_overwrite_succeed_within_name_limit() {
    let store = Store::new("long-head-rescues");
    let baseline = save(&store, "base", "t0");

    for (len, ch) in [(119_usize, 'c'), (120_usize, 'a'), (MAX_HEAD_NAME_LEN, 'b')] {
        let long_head: String = std::iter::repeat_n(ch, len).collect();
        assert_head_name(&long_head).unwrap();

        let first = save_on(&store, &long_head, &format!("{ch}-one"), "t1");
        save_on(&store, &long_head, &format!("{ch}-two"), "t2");

        // 1. Rewound save on a 119-, 120-, or 128-char head must succeed and
        //    mint a valid rescue head <= 128 chars.
        store.with_heads(|heads| {
            heads
                .move_head(
                    &long_head,
                    first.record.id().as_str(),
                    &MoveOptions {
                        reason: "manual-rewind",
                    },
                )
                .unwrap();
        });
        let rewound = save_on(&store, &long_head, &format!("{ch}-three"), "t3");
        let rewound_rescue = rewound.rescue_head.expect("rewound save mints rescue");
        if len == 119 {
            assert_eq!(rewound_rescue, format!("pre-{long_head}-0817"));
        }
        assert!(
            rewound_rescue.len() <= MAX_HEAD_NAME_LEN,
            "len={} name={rewound_rescue}",
            rewound_rescue.len()
        );
        assert_head_name(&rewound_rescue).unwrap();
        let rescue_bytes = head_file_bytes(&store, &rewound_rescue);

        // Undo + redo round-trip on the rewound save of the long head.
        undo(&store.publisher(), || FIXED_MS + 10_000, false).unwrap();
        assert!(store.read_head_json(&rewound_rescue).is_none());
        redo(&store.publisher(), || FIXED_MS + 20_000).unwrap();
        assert_eq!(head_file_bytes(&store, &rewound_rescue), rescue_bytes);

        // 2. Overwrite ceremony preview and confirmed overwrite on the long
        //    head must succeed — including a second overwrite on the same day.
        let preview = overwrite_head(
            &store.publisher(),
            || FIXED_MS,
            &OverwriteArgs::new(&long_head, baseline.record.id().as_str(), false),
        )
        .unwrap_err();
        assert_eq!(preview.code, "ceremony/confirmation-required");
        let preview_rescue = preview
            .detail
            .get("consequence")
            .and_then(JsonValue::as_object)
            .and_then(|c| c.get("rescue_head"))
            .and_then(JsonValue::as_str)
            .unwrap();
        assert!(preview_rescue.len() <= MAX_HEAD_NAME_LEN);
        assert_head_name(preview_rescue).unwrap();

        let first_ow = overwrite_head(
            &store.publisher(),
            || FIXED_MS,
            &OverwriteArgs::new(&long_head, baseline.record.id().as_str(), true),
        )
        .unwrap();
        let ow_name_1 = first_ow
            .rescue_head
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string();
        assert_eq!(ow_name_1, preview_rescue);
        assert!(ow_name_1.len() <= MAX_HEAD_NAME_LEN);
        assert_head_name(&ow_name_1).unwrap();

        let second_ow = overwrite_head(
            &store.publisher(),
            || FIXED_MS,
            &OverwriteArgs::new(&long_head, first.record.id().as_str(), true),
        )
        .unwrap();
        let ow_name_2 = second_ow
            .rescue_head
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string();
        assert_ne!(ow_name_2, ow_name_1);
        assert!(ow_name_2.len() <= MAX_HEAD_NAME_LEN);
        assert_head_name(&ow_name_2).unwrap();
    }
}

#[test]
fn rescue_head_name_boundaries_uniqueness_determinism_and_exhaustion() {
    let store = Store::new("rescue-name-boundaries");
    let saved = save(&store, "a", "t1");
    let tip = saved.record.id().as_str().to_string();

    store.with_heads(|heads| {
        // Basis lengths up to 119 keep the exact unhashed `pre-<basis>-0817`
        // spelling when no collision suffix would push them over 128 chars.
        for len in [1_usize, 4, 114, 115, 116, 117, 118, 119] {
            let basis = "a".repeat(len);
            let name = rescue_head_name(&heads, &basis, || FIXED_MS).unwrap();
            assert_eq!(name, format!("pre-{basis}-0817"), "len={len}");
            assert!(name.len() <= MAX_HEAD_NAME_LEN);
            assert_head_name(&name).unwrap();
        }

        // For 116-119-char bases, collision suffixes stay unhashed while they
        // fit in 128 chars and switch to the hashed base once a suffix would
        // exceed 128 chars.
        // len 119: base is 128 chars (unhashed); `-2` would be 130 -> hashed.
        let b119 = "c".repeat(119);
        let n119 = rescue_head_name(&heads, &b119, || FIXED_MS).unwrap();
        assert_eq!(n119, format!("pre-{b119}-0817"));
        assert_eq!(n119.len(), MAX_HEAD_NAME_LEN);
        heads
            .create(&n119, &tip, &CreateOptions::default())
            .unwrap();
        let n119_2 = rescue_head_name(&heads, &b119, || FIXED_MS).unwrap();
        assert!(n119_2.ends_with("-0817-2"), "{n119_2}");
        assert!(n119_2.len() <= MAX_HEAD_NAME_LEN);
        assert_head_name(&n119_2).unwrap();

        // len 117: base is 126 chars, `-2`..`-9` are 128 chars (unhashed),
        // `-10` would be 129 -> hashed.
        let b117 = "d".repeat(117);
        let n117 = rescue_head_name(&heads, &b117, || FIXED_MS).unwrap();
        assert_eq!(n117, format!("pre-{b117}-0817"));
        heads
            .create(&n117, &tip, &CreateOptions::default())
            .unwrap();
        for counter in 2..=9 {
            let next = rescue_head_name(&heads, &b117, || FIXED_MS).unwrap();
            assert_eq!(next, format!("{n117}-{counter}"));
            assert_eq!(next.len(), MAX_HEAD_NAME_LEN);
            heads
                .create(&next, &tip, &CreateOptions::default())
                .unwrap();
        }
        let n117_10 = rescue_head_name(&heads, &b117, || FIXED_MS).unwrap();
        assert!(n117_10.ends_with("-0817-10"), "{n117_10}");
        assert_ne!(n117_10, format!("{n117}-10"));
        assert!(n117_10.len() <= MAX_HEAD_NAME_LEN);
        assert_head_name(&n117_10).unwrap();

        // len 116: base is 125 chars, `-2`..`-99` fit in 128 (unhashed),
        // `-100` would be 129 -> hashed.
        let b116 = "e".repeat(116);
        let n116 = rescue_head_name(&heads, &b116, || FIXED_MS).unwrap();
        assert_eq!(n116, format!("pre-{b116}-0817"));
        heads
            .create(&n116, &tip, &CreateOptions::default())
            .unwrap();
        for counter in 2..=99 {
            let candidate = format!("{n116}-{counter}");
            assert!(candidate.len() <= MAX_HEAD_NAME_LEN);
            heads
                .create(&candidate, &tip, &CreateOptions::default())
                .unwrap();
        }
        let n116_100 = rescue_head_name(&heads, &b116, || FIXED_MS).unwrap();
        assert!(n116_100.ends_with("-0817-100"), "{n116_100}");
        assert_eq!(n116_100.len(), MAX_HEAD_NAME_LEN);
        assert_head_name(&n116_100).unwrap();

        // Basis lengths >= 120 are deterministically shortened even without a
        // collision suffix and still leave room for `-999` within 128 chars.
        for len in [120_usize, 127, 128, 200] {
            let basis = "b".repeat(len);
            let first = rescue_head_name(&heads, &basis, || FIXED_MS).unwrap();
            let second = rescue_head_name(&heads, &basis, || FIXED_MS).unwrap();
            assert_eq!(first, second, "must be deterministic at len={len}");
            assert!(first.starts_with("pre-"));
            assert!(first.ends_with("-0817"));
            assert!(
                first.len() <= MAX_HEAD_NAME_LEN - 4,
                "len={len} produced {} ({} chars)",
                first,
                first.len()
            );
            assert_head_name(&first).unwrap();
            assert_head_name(&format!("{first}-999")).unwrap();
        }

        // Distinct 128-char heads sharing their first 127 chars produce
        // distinct deterministic rescue bases.
        let h1 = format!("{}1", "x".repeat(127));
        let h2 = format!("{}2", "x".repeat(127));
        let r1 = rescue_head_name(&heads, &h1, || FIXED_MS).unwrap();
        let r2 = rescue_head_name(&heads, &h2, || FIXED_MS).unwrap();
        assert_ne!(r1, r2);
        assert_head_name(&r1).unwrap();
        assert_head_name(&r2).unwrap();

        // Slash right at the truncation boundary produces a clean valid name.
        let slash_at_cut = format!("{}/tail{}", "a".repeat(105), "c".repeat(18));
        assert_head_name(&slash_at_cut).unwrap();
        let slash_rescue = rescue_head_name(&heads, &slash_at_cut, || FIXED_MS).unwrap();
        assert!(!slash_rescue.contains("/-"));
        assert!(slash_rescue.len() <= MAX_HEAD_NAME_LEN - 4);
        assert_head_name(&slash_rescue).unwrap();

        // Non-ASCII long basis sanitizes and truncates cleanly.
        let unicode_basis = "é".repeat(150);
        let unicode_rescue = rescue_head_name(&heads, &unicode_basis, || FIXED_MS).unwrap();
        assert!(unicode_rescue.len() <= MAX_HEAD_NAME_LEN - 4);
        assert_head_name(&unicode_rescue).unwrap();

        // Collision loop for a 128-char basis reaches -999 (exactly 128 chars)
        // and then refuses head/name-exhausted (never head/bad-name).
        let max_basis = "z".repeat(MAX_HEAD_NAME_LEN);
        let base = rescue_head_name(&heads, &max_basis, || FIXED_MS).unwrap();
        assert_eq!(base.len(), MAX_HEAD_NAME_LEN - 4);
        heads
            .create(&base, &tip, &CreateOptions::default())
            .unwrap();
        let next = rescue_head_name(&heads, &max_basis, || FIXED_MS).unwrap();
        assert_eq!(next, format!("{base}-2"));
        assert_head_name(&next).unwrap();

        for counter in 2..(REWIND_CONFIRM_LIMIT - 1) {
            heads
                .create(
                    &format!("{base}-{counter}"),
                    &tip,
                    &CreateOptions::default(),
                )
                .unwrap();
        }
        let last_slot = rescue_head_name(&heads, &max_basis, || FIXED_MS).unwrap();
        assert_eq!(last_slot, format!("{base}-{}", REWIND_CONFIRM_LIMIT - 1));
        assert_eq!(last_slot.len(), MAX_HEAD_NAME_LEN);
        assert_head_name(&last_slot).unwrap();

        heads
            .create(&last_slot, &tip, &CreateOptions::default())
            .unwrap();
        let err = rescue_head_name(&heads, &max_basis, || FIXED_MS).unwrap_err();
        assert_eq!(err.code, "head/name-exhausted");
        assert_eq!(err.detail.get("base"), Some(&JsonValue::from(base)));
    });
}

#[test]
fn name_exhaustion_names_the_base_the_last_candidate_used() {
    // A 116-character basis: `pre-<basis>-MMDD` (125) and `-2`..`-99` fit
    // unhashed, `-100`..`-999` switch to the hashed base. The refusal must
    // name the hashed base the last candidate used.
    let store = Store::new("rescue-name-exhaustion-base");
    let first = save(&store, "a", "t1");
    let tip = first.record.id().into_string();
    store.with_heads(|heads| {
        let basis = "y".repeat(116);
        let fill = |name: &str| {
            heads.create(name, &tip, &CreateOptions::default()).unwrap();
        };
        // Occupy the unhashed slots directly, then ask once for the first
        // hashed slot to learn the hashed base, and occupy the rest of them.
        let full = format!("pre-{basis}-0817");
        fill(&full);
        for counter in 2..100 {
            fill(&format!("{full}-{counter}"));
        }
        let first_hashed = rescue_head_name(&heads, &basis, || FIXED_MS).unwrap();
        let hashed_base = first_hashed.strip_suffix("-100").unwrap().to_string();
        assert!(!hashed_base.contains(&basis), "{hashed_base}");
        for counter in 100..REWIND_CONFIRM_LIMIT {
            fill(&format!("{hashed_base}-{counter}"));
        }
        let err = rescue_head_name(&heads, &basis, || FIXED_MS).unwrap_err();
        assert_eq!(err.code, "head/name-exhausted");
        assert_eq!(
            err.detail.get("base"),
            Some(&JsonValue::from(hashed_base.as_str()))
        );
    });
}

#[test]
fn existing_overlong_head_name_remains_readable_and_store_opens() {
    let store = Store::new("existing-overlong-head");
    let first = save(&store, "a", "t1");
    let tip = first.record.id().into_string();

    // Plant an existing over-long rescue head file (>128 chars) directly on disk.
    let overlong = format!("pre-{}-0817", "a".repeat(130));
    assert!(overlong.len() > MAX_HEAD_NAME_LEN);
    let head = JsonObject::from([
        ("name", JsonValue::from(overlong.as_str())),
        ("checkpoint_id", JsonValue::from(tip.as_str())),
        ("promoted", JsonValue::Bool(false)),
        ("forked_from", JsonValue::from("main")),
        ("created_at", JsonValue::from("2026-08-17T20:53:20.000Z")),
        ("updated_at", JsonValue::from("2026-08-17T20:53:20.000Z")),
        ("rescue", JsonValue::Bool(true)),
    ]);
    std::fs::write(
        store.root.join("heads").join(format!("{overlong}.json")),
        canonicalize(&JsonValue::Object(head)).unwrap(),
    )
    .unwrap();

    // Opening and reading the store must never refuse because of the over-long head.
    let reader = StoreReader::new(&store.root);
    let listed = reader.heads.list().unwrap();
    assert!(
        listed
            .iter()
            .any(|h| h.as_object().and_then(|o| o.get("name"))
                == Some(&JsonValue::from(overlong.as_str()))),
        "over-long head must remain listed and readable"
    );
    let graph = reader.graph(FIXED_MS as f64, "lines", 1024 * 1024).unwrap();
    assert!(graph.as_object().is_some());
    let roots = reader.roots(FIXED_MS as f64).unwrap();
    assert!(matches!(
        roots,
        checkpoint_history::WalkOutcome::Complete(ref c)
            if c.roots.iter().any(|r| r.name == overlong)
    ));

    // Normal history operations on other heads continue working.
    save(&store, "b", "t2");
    undo(&store.publisher(), || FIXED_MS + 1_000, false).unwrap();
    redo(&store.publisher(), || FIXED_MS + 2_000).unwrap();
}

#[test]
fn gc_skips_overlong_stamped_rescue_heads_without_wedging_store() {
    let store = Store::new("gc-overlong-rescue");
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
    let tip = main.record.id().into_string();

    // Plant both an over-long ordinary stamped rescue head (oldest timestamp,
    // so GC would otherwise try to close it first) AND an over-long aged
    // workspace rescue head (> 30 days old).
    let overlong_ordinary = format!("pre-{}-0817", "a".repeat(130));
    let overlong_ws = format!("ws-{}", "b".repeat(130));
    let old_iso = iso_ms_utc((FIXED_MS - 40 * DAY_MS) as i64);
    let ordinary_path = store
        .root
        .join("heads")
        .join(format!("{overlong_ordinary}.json"));
    let ws_path = store.root.join("heads").join(format!("{overlong_ws}.json"));
    std::fs::write(
        &ordinary_path,
        canonicalize(&JsonValue::Object(JsonObject::from([
            ("name", JsonValue::from(overlong_ordinary.as_str())),
            ("checkpoint_id", JsonValue::from(tip.as_str())),
            ("promoted", JsonValue::Bool(false)),
            ("forked_from", JsonValue::from("main")),
            ("created_at", JsonValue::from(old_iso.as_str())),
            ("updated_at", JsonValue::from(old_iso.as_str())),
            ("rescue", JsonValue::Bool(true)),
        ])))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &ws_path,
        canonicalize(&JsonValue::Object(JsonObject::from([
            ("name", JsonValue::from(overlong_ws.as_str())),
            ("checkpoint_id", JsonValue::from(tip.as_str())),
            ("promoted", JsonValue::Bool(false)),
            ("forked_from", JsonValue::Null),
            ("created_at", JsonValue::from(old_iso.as_str())),
            ("updated_at", JsonValue::from(old_iso.as_str())),
            ("rescue", JsonValue::Bool(true)),
            ("workspace", JsonValue::from(overlong_ws.as_str())),
            ("reclaimed_at", JsonValue::from(old_iso.as_str())),
        ])))
        .unwrap(),
    )
    .unwrap();

    // Plant 10 valid ordinary rescues (cap is 8 -> 2 valid heads should close).
    for i in 0..10_u64 {
        let name = format!("pre-valid-0817-{}", i + 2);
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

    // Dry-run GC must succeed, report both over-long heads in outside_bound
    // as bad-name, and plan only the 2 oldest valid rescues for closing.
    let dry = with_gc_now(FIXED_MS + 10 * DAY_MS, || {
        garbage_collect(GcRequest {
            root: store.root.clone(),
            consented: false,
            project_id: Some("proj".to_string()),
        })
        .unwrap()
    });
    let dry_report = dry
        .payload
        .get("rescue_heads")
        .and_then(JsonValue::as_object)
        .unwrap();
    let outside: Vec<(&str, &str)> = dry_report
        .get("outside_bound")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(|row| {
            let obj = row.as_object()?;
            Some((obj.get("name")?.as_str()?, obj.get("reason")?.as_str()?))
        })
        .collect();
    assert!(
        outside.contains(&(overlong_ordinary.as_str(), "bad-name")),
        "{outside:?}"
    );
    assert!(
        outside.contains(&(overlong_ws.as_str(), "bad-name")),
        "{outside:?}"
    );
    assert_eq!(dry_report.get("counted"), Some(&JsonValue::Int(10)));

    // Real GC must also succeed without wedging, keep both over-long heads,
    // and still close the 2 oldest valid rescues.
    let real = with_gc_now(FIXED_MS + 10 * DAY_MS, || {
        garbage_collect(GcRequest {
            root: store.root.clone(),
            consented: true,
            project_id: Some("proj".to_string()),
        })
        .unwrap()
    });
    let real_report = real
        .payload
        .get("rescue_heads")
        .and_then(JsonValue::as_object)
        .unwrap();
    let closed: Vec<&str> = real_report
        .get("closed")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(|row| row.as_object()?.get("name")?.as_str())
        .collect();
    assert_eq!(closed.len(), 2, "{closed:?}");
    assert!(ordinary_path.is_file(), "over-long ordinary head kept");
    assert!(ws_path.is_file(), "over-long workspace head kept");

    // Simulate an interrupted GC run from an older binary that recorded a
    // pending close decision for the over-long head before crashing on
    // `head/bad-name`: reconciliation must settle it and never wedge GC.
    let pending_dir = store.root.join("gc/legacy-interrupted");
    std::fs::create_dir_all(&pending_dir).unwrap();
    let decision = JsonObject::from([
        (
            "record_type",
            JsonValue::from("checkpoint-gc-head-decision"),
        ),
        ("run", JsonValue::from("legacy-interrupted")),
        ("head", JsonValue::from(overlong_ordinary.as_str())),
        ("checkpoint_id", JsonValue::from(tip.as_str())),
        ("created_at", JsonValue::from(old_iso.as_str())),
        ("verdict", JsonValue::from("close")),
        ("kind", JsonValue::from("count")),
        ("limit", JsonValue::Int(8)),
        ("rank", JsonValue::Int(0)),
        ("rescue_heads_counted", JsonValue::Int(9)),
    ]);
    std::fs::write(
        pending_dir.join("heads.jsonl"),
        format!("{}\n", canonicalize(&JsonValue::Object(decision)).unwrap()),
    )
    .unwrap();
    with_gc_now(FIXED_MS + 11 * DAY_MS, || {
        garbage_collect(GcRequest {
            root: store.root.clone(),
            consented: true,
            project_id: Some("proj".to_string()),
        })
        .unwrap()
    });
    let settled = std::fs::read_to_string(pending_dir.join("heads.jsonl")).unwrap();
    assert!(
        settled.contains("\"outcome\":\"left-in-place\",\"reason\":\"bad-name\""),
        "pending over-long head decision must settle cleanly: {settled}"
    );
    assert!(ordinary_path.is_file());
}

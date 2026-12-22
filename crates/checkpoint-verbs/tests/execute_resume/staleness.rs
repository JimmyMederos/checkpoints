use std::path::PathBuf;

use checkpoint_reconcile::announce::ManifestEntry;
use checkpoint_reconcile::describe::{
    inspect_intent, record_intent, RestoreInspection, RestoreIntent, RestorePhase,
};
use checkpoint_reconcile::execute::RestorePlan;

use super::support::{authority, run, sha, FakeRescue, FixtureControl, TempRoot};

#[test]
fn stale_or_missing_confirmation_refuses() {
    let t = TempRoot::new("stale");
    std::fs::write(t.0.join("f.txt"), b"x").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let access = FixtureControl::new(&control);
    let a = access.args(false);

    // NO token at all refuses.
    let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &a,
        None,
        Some(&FakeRescue {
            panic_if_called: false,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/no-confirmation");

    // A token minted against a DIFFERENT root is stale here.
    let other = TempRoot::new("stale-other");
    let foreign = checkpoint_reconcile::execute::confirm_plan(
        &authority(&other.0),
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &a,
        Some(&foreign),
        Some(&FakeRescue {
            panic_if_called: false,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/stale-confirmation");
    assert!(t.0.join("f.txt").exists(), "refusal touched nothing");

    // Changing the PLAN after confirmation is the same staleness.
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let mut changed = plan.clone();
    changed.delete_paths.push("g.txt".into());
    let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &changed,
        &a,
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: false,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/stale-confirmation");
}

#[test]
fn renamed_root_after_acquisition_blocks_rescue_and_mutation() {
    // DETERMINISTIC SPLIT-IDENTITY PROOF: acquire authority, then rename
    // the root's NAME. Revalidation refuses before ANY rescue capture or
    // mutation — the safety net can never capture one tree while the
    // executor mutates another.
    let t = TempRoot::new("rename");
    std::fs::write(t.0.join("f.txt"), b"x").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let moved =
        t.0.parent()
            .unwrap()
            .join(format!("ckpt-exec-renamed-target-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&moved);
    std::fs::rename(&t.0, &moved).unwrap();
    let control = moved.join("control");
    let access = FixtureControl::new(&control);
    let a = access.args(false);
    let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &a,
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/root-identity-changed");
    // The sink would have panicked: it was never called.
    let _ = std::fs::remove_dir_all(&moved);
}

#[test]
fn destination_change_after_confirmation_stales_the_token() {
    // THE RECEIPT IS FOR WHAT WAS MEASURED: confirm
    // while x.txt is ABSENT (a plain create)...
    let t = TempRoot::new("stale-consequence");
    std::fs::write(t.0.join("doomed.txt"), b"bye").unwrap();
    let digest = sha(b"x-content");
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["doomed.txt".into()],
        entries: vec![ManifestEntry::File {
            path: "x.txt".into(),
            digest,
            size: 10,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    // ...then x.txt APPEARS before execution. Same inode identity? Even
    // the whole root unchanged — but the MEASURED CONSEQUENCE changed:
    // what was a create is now an overwrite of real bytes.
    std::fs::write(t.0.join("x.txt"), b"different-and-longer").unwrap();
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/stale-confirmation");
    assert!(!control.join("restore-intent.json").exists());
}

#[test]
fn new_uncaptured_file_in_plan_scope_stales_the_token() {
    // A file the manifest WRITES appears after consent: verified becomes
    // divergent-bytes-at-risk — the consequence moved under the receipt.
    let t = TempRoot::new("stale-newfile");
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "y.txt".into(),
            digest: sha(b"expected"),
            size: 8,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    std::fs::write(t.0.join("y.txt"), b"changed-after-consent").unwrap();
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/stale-confirmation");
}

#[test]
fn source_tip_movement_stales_the_token() {
    // The SOURCE WITNESS is part of the plan identity: restoring from a
    // different tip is a different restore, whatever else stayed put.
    let t = TempRoot::new("stale-tip");
    std::fs::write(t.0.join("f.txt"), b"x").unwrap();
    let auth = authority(&t.0);
    // Two real heads on a real store: both stay resolvable, so this proof
    // isolates PLAN-DIGEST staleness (the receipt binds WHICH source).
    let store = t.0.join("store");
    let now = || 1_760_000_000_000_u64;
    checkpoint_store::init_store(&store, "proj", "rootid", now).unwrap();
    let publisher = checkpoint_store::Publisher::open(store.as_path()).unwrap();
    for i in 0..2_i64 {
        let _ = checkpoint_store::checkpoint(
            &publisher,
            "proj",
            "rootid",
            now,
            &checkpoint_store::CheckpointArgs {
                lanes: vec![("state".into(), checkpoint_format::JsonValue::Int(i))],
                producer_app: "test",
                producer_version: "0",
                ts: "t",
                parent: None,
                head: Some(if i == 0 { "h1" } else { "h2" }),
                promote: false,
                source_tree: None,
                message: None,
            },
        )
        .unwrap();
    }
    let w1 = checkpoint_verbs::witness_source(&store, "h1").unwrap();
    let w2 = checkpoint_verbs::witness_source(&store, "h2").unwrap();
    let mut plan = RestorePlan {
        source_tip: Some(w1),
        root_override: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: Some(store.clone()),
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    plan.source_tip = Some(w2);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/stale-confirmation");
}

#[test]
fn boundary_policy_is_part_of_the_plan_identity() {
    // EFFECT-BEARING POLICY IS IDENTITY: dropping an inert row, moving a
    // floor, or changing the store root each stale every outstanding token.
    let t = TempRoot::new("stale-policy");
    std::fs::write(t.0.join("f.txt"), b"x").unwrap();
    let auth = authority(&t.0);
    let base = |inert: Vec<(String, String)>| RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: Some(PathBuf::from("/somewhere/store")),
        floor_paths: vec![PathBuf::from("/somewhere/floor")],
        protected_by_boundary: vec![],
        inert_by_boundary: inert,
        current_ignore: Default::default(),
    };
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    let confirmed_with_inert = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &base(vec![("skip.txt".into(), "boundary".into())]),
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    // Inert row removed: the previously skipped write becomes executable —
    // that policy change must refuse to ride on the old receipt.
    for mutated in [
        base(vec![]),
        // Different floor path.
        RestorePlan {
            source_tip: None,
            root_override: None,
            delete_paths: vec!["f.txt".into()],
            entries: vec![],
            store_root_real: Some(PathBuf::from("/somewhere/store")),
            floor_paths: vec![PathBuf::from("/elsewhere/floor")],
            protected_by_boundary: vec![],
            inert_by_boundary: vec![("skip.txt".into(), "boundary".into())],
            current_ignore: Default::default(),
        },
        // Different store boundary.
        RestorePlan {
            source_tip: None,
            root_override: None,
            delete_paths: vec!["f.txt".into()],
            entries: vec![],
            store_root_real: Some(PathBuf::from("/elsewhere/store")),
            floor_paths: vec![PathBuf::from("/somewhere/floor")],
            protected_by_boundary: vec![],
            inert_by_boundary: vec![("skip.txt".into(), "boundary".into())],
            current_ignore: Default::default(),
        },
    ] {
        let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
            &auth,
            &mutated,
            &FixtureControl::new(&control).args(false),
            Some(&confirmed_with_inert),
            Some(&FakeRescue {
                panic_if_called: true,
            }),
            None,
            None,
            checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap_err();
        assert_eq!(err.code, "restore/stale-confirmation");
    }
}

#[test]
fn equal_total_delete_substitution_stales_the_token() {
    // THE RECEIPT BINDS ROW IDENTITIES, NOT TOTALS:
    // a.txt and b.txt swap their 100/50-byte contents — every aggregate
    // (count 2, bytes 150) is unchanged while WHICH user file gets
    // destroyed changes. The full-projection receipt must go stale.
    let t = TempRoot::new("stale-substitution");
    std::fs::write(t.0.join("a.txt"), vec![b'a'; 100]).unwrap();
    std::fs::write(t.0.join("b.txt"), vec![b'b'; 50]).unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["a.txt".into(), "b.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    // THE SUBSTITUTION: equal total bytes, different per-path rows.
    std::fs::write(t.0.join("a.txt"), vec![b'A'; 50]).unwrap();
    std::fs::write(t.0.join("b.txt"), vec![b'B'; 100]).unwrap();
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/stale-confirmation");
}

#[test]
fn moved_source_head_refuses_with_old_token() {
    // THE SOURCE WITNESS IS RE-READ AT EXECUTION TIME against the REAL
    // store: confirm against main's resolved record id, MOVE main, execute
    // with the old token -> typed stale-source refusal BEFORE rescue.
    let t = TempRoot::new("stale-source");
    std::fs::write(t.0.join("f.txt"), b"x").unwrap();
    let now = || 1_760_000_000_000_u64;
    checkpoint_store::init_store(&t.0.join("store"), "proj", "rootid", now).unwrap();
    let mint = |i: i64| {
        let publisher = checkpoint_store::Publisher::open(t.0.join("store").as_path()).unwrap();
        checkpoint_store::checkpoint(
            &publisher,
            "proj",
            "rootid",
            now,
            &checkpoint_store::CheckpointArgs {
                lanes: vec![("state".into(), checkpoint_format::JsonValue::Int(i))],
                producer_app: "test",
                producer_version: "0",
                ts: "t",
                parent: None,
                head: None,    // current tip
                promote: true, // moves MAIN
                source_tree: None,
                message: None,
            },
        )
        .unwrap()
    };
    mint(1);
    let store_root = t.0.join("store");
    // The plan carries the WITNESSED record id of the CURRENT tip...
    let source_tip = checkpoint_verbs::witness_source(&store_root, "main").unwrap();
    let mut plan = RestorePlan {
        source_tip: Some(source_tip),
        root_override: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: Some(store_root.clone()),
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    // ...then MAIN MOVES without touching the supplied plan string.
    mint(2);
    // The supplied plan STILL presents the original witnessed value; only
    // the store's actual state moved.
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/source-tip-moved");
    assert!(t.0.join("f.txt").exists(), "refusal preceded all mutation");
    let _ = &mut plan;
}

#[test]
fn legacy_js_intent_is_inspectable_and_blocks_a_fresh_run() {
    // An intent written by an older engine carries no plan_digest. It reads
    // fine, and blocks a fresh run like any interrupted record (nothing is
    // ever resumed, H133).
    let t = TempRoot::new("legacy");
    std::fs::write(t.0.join("f.txt"), b"x").unwrap();
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let prior = RestoreIntent {
        phase: RestorePhase::Rescued,
        root: t.0.to_string_lossy().to_string(),
        root_id: auth.identity_summary(),
        rescue_ref: "js@rescue".into(),
        rescue_head: None,
        announced: Default::default(),
        confirmed_unusual: true,
        unusual_reasons: vec![],
        planned_deletes: vec!["f.txt".into()],
        planned_writes: vec![],
        plan_digest: None, // <- older engines never wrote one
        started_at: "t0".into(),
        finished_at: None,
        lineage: None,
    };
    record_intent(&control, &prior).unwrap();
    // It INSPECTS cleanly...
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(_) => {}
        other => panic!("legacy intent should inspect incomplete, got {other:?}"),
    }
    // ...and a fresh run is refused before it takes a rescue.
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let err = run(
        &t,
        &plan,
        &FixtureControl::new(&control).args(false),
        &FakeRescue {
            panic_if_called: true,
        },
        None,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/incomplete-restore-present");
    assert!(t.0.join("f.txt").exists());
}

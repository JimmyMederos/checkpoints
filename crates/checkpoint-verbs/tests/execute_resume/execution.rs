use checkpoint_reconcile::announce::{CapturedPaths, ManifestEntry};
use checkpoint_reconcile::describe::{
    inspect_intent, record_intent, RestoreInspection, RestoreIntent, RestorePhase,
};
use std::path::{Path, PathBuf};

use checkpoint_format::CheckpointError;
use checkpoint_reconcile::execute::{execute_restore, RestorePlan};
use checkpoint_verbs::{RescueRef, RescueSink};

use super::support::{authority, run, sha, FakeRescue, FixtureControl, TempRoot};

#[test]
fn happy_path_deletes_writes_husks_and_completes() {
    let t = TempRoot::new("happy");
    // doomed.txt is deleted; husk/ becomes empty once its file is deleted;
    // kept-verified.txt already matches (verified bucket); link.txt is a
    // manifest link rewritten as a link.
    std::fs::write(t.0.join("doomed.txt"), b"bye").unwrap();
    std::fs::create_dir_all(t.0.join("husk")).unwrap();
    std::fs::write(t.0.join("husk/gone.txt"), b"g").unwrap();
    let stable = b"already-correct";
    std::fs::write(t.0.join("kept-verified.txt"), stable).unwrap();

    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["doomed.txt".into(), "husk/gone.txt".into()],
        entries: vec![
            ManifestEntry::File {
                path: "kept-verified.txt".into(),
                digest: sha(stable),
                size: stable.len() as u64,
                mode: None,
            },
            ManifestEntry::Link {
                path: "link.txt".into(),
                target: "../elsewhere".into(),
            },
        ],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let barriers = checkpoint_reconcile::execute::tree_durability_barriers();
    let outcome = run(
        &t,
        &plan,
        &FixtureControl::new(&control).args(false),
        &FakeRescue {
            panic_if_called: false,
        },
        None,
    )
    .unwrap();
    // H132: the tree was made durable before `complete` was recorded
    // (the order itself is pinned by husk_finalize's unit tests).
    assert!(
        checkpoint_reconcile::execute::tree_durability_barriers() > barriers,
        "a completed restore ran the durability barrier"
    );

    assert_eq!(outcome.deleted, vec!["doomed.txt", "husk/gone.txt"]);
    assert_eq!(outcome.verified, vec!["kept-verified.txt"]);
    assert_eq!(outcome.written, vec!["link.txt"]);
    assert_eq!(outcome.removed_dirs, vec!["husk"]);
    assert!(!t.0.join("doomed.txt").exists());
    assert!(!t.0.join("husk").exists(), "husk removed as an empty dir");
    match std::fs::read_link(t.0.join("link.txt")) {
        Ok(target) => assert_eq!(target.to_str(), Some("../elsewhere")),
        Err(e) => panic!("link rewritten as a link: {e}"),
    }
    // THE DURABLE TRAIL: complete intent with finished_at, no longer blocking.
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Complete(intent) => {
            assert_eq!(intent.phase.as_str(), "complete");
            assert!(intent.finished_at.is_some());
            assert_eq!(intent.rescue_ref, "restore-rescue@cafe");
            assert_eq!(
                intent.planned_deletes,
                vec!["doomed.txt".to_string(), "husk/gone.txt".to_string()]
            );
        }
        other => panic!("expected complete intent, got {other:?}"),
    }
    assert!(!inspect_intent(&control).unwrap().blocks_fresh_restore());
}

#[test]
fn consent_gate_refuses_unusual_without_confirmation() {
    let t = TempRoot::new("consent");
    for i in 0..3 {
        std::fs::write(t.0.join(format!("u{i}.txt")), b"x").unwrap();
    }
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["u0.txt".into(), "u1.txt".into(), "u2.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let enumerated =
        CapturedPaths::Enumerated(["u0.txt", "u1.txt"].iter().map(|s| s.to_string()).collect());
    // CONFIRMED-FALSE token: the ceremony's second confirmation was
    // explicitly withheld, so the unusual delete set refuses.
    let auth = authority(&t.0);
    let declined = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &plan,
        Some(&enumerated),
        checkpoint_reconcile::announce::DeleteThresholds {
            max_deletes: 2,
            max_bytes: 50,
        },
        false,
    )
    .unwrap_err();
    // The refusal happened at confirmation time; execution is never reached
    // with a receipt that was never minted.
    let _unused = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        None, // confirmation itself refused; nothing reaches execution
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        Some(&enumerated),
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(declined.code, "restore/unusual-delete-set");
    // Nothing was touched by the refusal.
    assert!(t.0.join("u0.txt").exists());
    assert!(!control.join("restore-intent.json").exists());
    // Confirmed, it proceeds.
    let outcome = run(
        &t,
        &plan,
        &FixtureControl::new(&control).args(false),
        &FakeRescue {
            panic_if_called: false,
        },
        Some(&enumerated),
    )
    .unwrap();
    assert_eq!(outcome.deleted.len(), 3);
}

/// H133: an interrupted record is never resumed on the rescue an earlier
/// process took. The old `ExecuteArgs::resume` carried that rescue forward
/// and deleted a file edited after the crash with no copy anywhere (the
/// repro: `f.txt` holding new bytes, a resume over a `rescued` record, the
/// file gone and the sink never called). The only way past the record is to
/// supersede it: a fresh run whose own rescue is taken of the tree as it is
/// now, edits included, and whose deletes are checked against it.
#[test]
fn an_interrupted_record_is_superseded_with_a_fresh_rescue_never_resumed() {
    let t = TempRoot::new("h124");
    std::fs::write(t.0.join("f.txt"), b"edited after the crash").unwrap();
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
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    // A previous run died after its rescue, bound to THIS plan and root.
    let auth = authority(&t.0);
    let prior = RestoreIntent {
        phase: RestorePhase::Rescued,
        root: t.0.to_string_lossy().to_string(),
        root_id: auth.identity_summary(),
        rescue_ref: "carried@rescue".into(),
        rescue_head: Some("carried".into()),
        announced: Default::default(),
        confirmed_unusual: true,
        unusual_reasons: vec![],
        planned_deletes: vec!["f.txt".into()],
        planned_writes: vec![],
        plan_digest: Some(plan.digest(&auth.identity_summary()).unwrap()),
        started_at: "t0".into(),
        finished_at: None,
        lineage: Some(checkpoint_reconcile::describe::Lineage {
            target: checkpoint_reconcile::describe::RestoreTarget {
                verb: "restore-files".into(),
                target_id: "1".repeat(64),
                target_head: None,
                target_ref: "main".into(),
                scope: None,
                resolved_scope: None,
            },
            rescue_id: None,
            later_rescues: vec![],
            attempt: 1,
            durability_unconfirmed: false,
            durability_dirs: None,
            resolved_planned_paths: false,
            current_ignore: Default::default(),
        }),
    };
    record_intent(&control, &prior).unwrap();

    // A FRESH restore over it refuses before it takes a rescue.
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
    assert!(t.0.join("f.txt").exists(), "refusal touched nothing");

    // SUPERSEDING it takes a new rescue of the tree as it is now (the sink is
    // called, and its table holds the edited bytes), keeps the original as
    // the record's origin, and lists the new one beside it.
    struct Counting(std::cell::Cell<u32>);
    impl RescueSink for Counting {
        fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
            self.0.set(self.0.get() + 1);
            assert_eq!(
                std::fs::read(root.join("f.txt")).unwrap(),
                b"edited after the crash",
                "the new rescue saw the edit"
            );
            Ok(RescueRef {
                ref_: "pass-two@beef".into(),
                head: Some("pass-two".into()),
                id: None,
                digests: Some(checkpoint_reconcile::RescueDigests::scan(root)?),
            })
        }
    }
    let sink = Counting(std::cell::Cell::new(0));
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let outcome = checkpoint_reconcile::execute::execute_restore_with(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&sink),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        &checkpoint_reconcile::execute::RestoreContext {
            target: None,
            supersede: Some(prior),
        },
    )
    .unwrap();
    assert_eq!(sink.0.get(), 1, "the superseding run took its own rescue");
    assert_eq!(outcome.rescue_ref.as_deref(), Some("pass-two@beef"));
    assert!(!t.0.join("f.txt").exists());
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Complete(intent) => {
            assert_eq!(intent.rescue_ref, "carried@rescue");
            let lineage = intent.lineage.unwrap();
            assert_eq!(lineage.attempt, 2);
            assert_eq!(lineage.later_rescues[0].rescue_ref, "pass-two@beef");
        }
        other => panic!("expected complete, got {other:?}"),
    }
}

#[test]
fn store_rescue_mints_a_discoverable_head_and_main_never_moves() {
    let store = TempRoot::new("store");
    let project = TempRoot::new("proj");
    let now = || 1756000000000_u64;
    checkpoint_store::init_store(&store.0, "proj", "rootid", now).unwrap();
    // Establish the user's current line so the rescue can fork off it.
    checkpoint_store::checkpoint(
        &checkpoint_store::Publisher::open(&store.0).unwrap(),
        "proj",
        "rootid",
        now,
        &checkpoint_store::CheckpointArgs {
            lanes: vec![("state".into(), checkpoint_format::JsonValue::Int(1))],
            producer_app: "test",
            producer_version: "0",
            ts: "t",
            parent: None,
            head: None,
            promote: true,
            source_tree: None,
            message: None,
        },
    )
    .unwrap();
    std::fs::write(project.0.join("tree.txt"), b"live-tree-bytes").unwrap();

    let rescue = checkpoint_verbs::StoreRescue {
        store_root: store.0.clone(),
        basis: "restore".into(),
        floor_paths: vec![],
        ignore: None,
    };
    let r = rescue.capture(&project.0).unwrap();
    // The ref names head@serial so `checkpoint heads` finds it.
    assert!(r.ref_.starts_with("pre-restore-"), "ref was {}", r.ref_);
    assert!(r.ref_.contains('@'));
    assert_eq!(r.head.as_deref(), Some(r.ref_.split('@').next().unwrap()));

    // The rescue head exists in the store...
    let layout = checkpoint_format::layout(&store.0);
    let heads_reader =
        checkpoint_history::heads::HeadStoreReader::new(&layout.heads_dir, &layout.current_file);
    let name = r.head.clone().unwrap();
    assert!(heads_reader.exists(&name).unwrap());
    // ...and MAIN NEVER MOVED.
    match heads_reader.current().unwrap() {
        checkpoint_history::heads::CurrentHead::Name(current) => {
            assert_eq!(
                current.as_str(),
                Some("main"),
                "fork must not move the user's line"
            );
        }
        other => panic!("expected current main, got {other:?}"),
    }

    // OWNERSHIP + RECOVERABILITY PROOF: resolve the head to
    // its record, verify the CONFIGURED ownership, read the files lane, and
    // recover the captured bytes through the CAS.
    let head_value = heads_reader.read(&name).unwrap();
    let checkpoint_id = head_value
        .as_object()
        .and_then(|o| o.get("checkpoint_id"))
        .and_then(|v| v.as_str())
        .expect("head carries checkpoint_id");
    let reader = checkpoint_history::records::RecordStoreReader::new(&layout.records_dir);
    let record = reader
        .read(&checkpoint_format::RecordId::new(checkpoint_id.to_string()).unwrap())
        .unwrap();
    // The record carries the STORE's configured project/root ids — not the
    // literals "rescue"/"rescue".
    let config_text =
        std::fs::read_to_string(store.0.join(checkpoint_format::config::STORE_FILE)).unwrap();
    let config =
        checkpoint_format::decode_config(&config_text, &store.0.to_string_lossy()).unwrap();
    let record_value = record.value();
    assert_eq!(
        record_value.get("project_id").and_then(|v| v.as_str()),
        config.project_id(),
        "rescue record must carry the store's project_id"
    );
    assert_eq!(
        record_value.get("root_id").and_then(|v| v.as_str()),
        config.root_id(),
        "rescue record must carry the store's root_id"
    );
    // FILES LANE: manifest hash -> manifest JSON -> entry hash -> blob.
    let lanes = record.lanes().expect("record has lanes");
    let files_entry = lanes.get("files").expect("files lane present");
    let manifest_hash = files_entry
        .as_object()
        .and_then(|o| o.get("manifest_hash"))
        .and_then(|v| v.as_str())
        .expect("files lane carries manifest_hash")
        .to_string();
    let blobs = checkpoint_cas::BlobReader::new(&layout);
    let manifest_bytes = blobs
        .read_bytes(&checkpoint_format::ContentHash::new(manifest_hash).unwrap())
        .unwrap();
    let manifest =
        checkpoint_format::parse_json(&String::from_utf8(manifest_bytes).unwrap()).unwrap();
    let entries = manifest
        .as_object()
        .and_then(|o| o.get("payload"))
        .and_then(|v| v.as_object())
        .and_then(|o| o.get("entries"))
        .and_then(|v| v.as_array())
        .expect("files manifest payload entries");
    let tree_entry = entries
        .iter()
        .find(|e| {
            e.as_object()
                .and_then(|o| o.get("path"))
                .and_then(|v| v.as_str())
                == Some("tree.txt")
        })
        .expect("captured tree.txt is in the rescue manifest");
    let captured_hash = tree_entry
        .as_object()
        .and_then(|o| o.get("hash"))
        .and_then(|v| v.as_str())
        .expect("entry hash")
        .to_string();
    let recovered = blobs
        .read_bytes(&checkpoint_format::ContentHash::new(captured_hash).unwrap())
        .unwrap();
    assert_eq!(
        recovered, b"live-tree-bytes",
        "the rescue bytes are RECOVERABLE"
    );
}

/// A restore record that exists but cannot be read may be the only evidence of
/// an interrupted restore. The reader says "unreadable blocks too"; admission
/// used to let a fresh run through (and the run then rewrote the record). A
/// fresh run, and a dry run of one, now refuse and leave the record as it is.
#[test]
fn an_unreadable_intent_refuses_fresh_runs_and_is_left_untouched() {
    let t = TempRoot::new("unreadable-intent");
    std::fs::write(t.0.join("f.txt"), b"data").unwrap();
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
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let record = control.join("restore-intent.json");
    std::fs::write(&record, b"{\"phase\":").unwrap();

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
    assert_eq!(err.code, "restore/intent-unreadable");
    assert!(
        err.message.contains("restore-intent.json"),
        "{}",
        err.message
    );
    assert!(t.0.join("f.txt").exists(), "the refusal touched nothing");
    assert_eq!(std::fs::read(&record).unwrap(), b"{\"phase\":");

    let access = FixtureControl::new(&control);
    let dry = access.args(true);
    let auth = authority(&t.0);
    let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &dry,
        None,
        None,
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(
        err.code, "restore/intent-unreadable",
        "a dry run promises nothing the real run refuses"
    );
}

// ---------------------------------------------------------------------------
// PR #4 review 2: a restore deletes only what its rescue holds
// ---------------------------------------------------------------------------

/// A sink that took a copy but cannot say what is in it.
struct CannotSay;
impl RescueSink for CannotSay {
    fn capture(&self, _root: &Path) -> Result<RescueRef, CheckpointError> {
        Ok(RescueRef {
            ref_: "unsure@cafe".to_string(),
            head: Some("unsure".to_string()),
            id: None,
            digests: None,
        })
    }
}

/// A sink that finds the directory empty, and then a file appears (a program
/// starting up, a person saving) before the restore gets to its path.
struct EmptyThenALateFile(PathBuf);
impl RescueSink for EmptyThenALateFile {
    fn capture(&self, _root: &Path) -> Result<RescueRef, CheckpointError> {
        std::fs::write(self.0.join("late.txt"), b"appeared after the rescue").unwrap();
        Ok(RescueRef {
            ref_: checkpoint_reconcile::NOTHING_TO_RESCUE.to_string(),
            head: None,
            id: None,
            digests: None,
        })
    }
}

fn delete_plan(path: &str) -> RestorePlan {
    RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![path.into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    }
}

fn run_with<S: RescueSink>(
    t: &TempRoot,
    plan: &RestorePlan,
    sink: &S,
    control: &Path,
) -> Result<checkpoint_reconcile::execute::ExecuteOutcome, CheckpointError> {
    let auth = authority(&t.0);
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    execute_restore::<S>(
        &auth,
        plan,
        &FixtureControl::new(control).args(false),
        Some(&token),
        Some(sink),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
}

/// A rescue that cannot say what it holds cannot stand behind a delete: the
/// run stops before it records an intent or touches a file.
#[test]
fn a_sink_that_cannot_say_what_it_holds_stops_the_restore_before_anything_changes() {
    let t = TempRoot::new("unverifiable");
    std::fs::write(t.0.join("doomed.txt"), b"bye").unwrap();
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let refused = run_with(&t, &delete_plan("doomed.txt"), &CannotSay, &control).unwrap_err();
    assert_eq!(refused.code, "restore/rescue-unverifiable");
    assert!(
        refused.message.contains("unsure@cafe"),
        "{}",
        refused.message
    );
    assert_eq!(std::fs::read(t.0.join("doomed.txt")).unwrap(), b"bye");
    assert!(
        !control.join("restore-intent.json").exists(),
        "no intent may be recorded"
    );
}

/// The empty-directory rescue ("nothing to rescue") holds NOTHING, so a file
/// that appears afterwards is "created after the rescue" and is not deleted.
#[test]
fn a_file_that_appears_after_an_empty_rescue_is_not_deleted() {
    let t = TempRoot::new("empty-then-late");
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let sink = EmptyThenALateFile(t.0.clone());
    let refused = run_with(&t, &delete_plan("late.txt"), &sink, &control).unwrap_err();
    let (code, reason) = if authority(&t.0).apfs_names().is_some() {
        // The late file invalidates the APFS binding before the delete pass.
        (
            "restore/apfs-name-unproven",
            "restore targets changed during rescue",
        )
    } else {
        ("restore/changed-after-rescue", "is not in the rescue")
    };
    assert_eq!(refused.code, code);
    assert!(refused.message.contains(reason), "{}", refused.message);
    assert_eq!(
        std::fs::read(t.0.join("late.txt")).unwrap(),
        b"appeared after the rescue"
    );
}

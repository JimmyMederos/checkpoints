//! Wave 2 end-to-end proofs for the destructive restore: the full
//! happy path, consent gates, resume law, and the StoreRescue minted
//! against a REAL disposable store.

use std::path::{Path, PathBuf};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_restore::announce::{Announcement, CapturedPaths, ManifestEntry};
use checkpoint_restore::describe::{
    inspect_intent, record_intent, RestoreInspection, RestoreIntent, RestorePhase,
};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_restore::rescue::{RescueRef, RescueSink};
use checkpoint_restore::LiveTreeAuthority;

struct TempRoot(PathBuf);
impl TempRoot {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("ckpt-exec-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempRoot(p)
    }
}
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn authority(root: &Path) -> LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

fn sha(bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    sha2::Digest::update(&mut h, bytes);
    format!("{:x}", sha2::Digest::finalize(h))
}

struct FakeRescue {
    panic_if_called: bool,
}
impl RescueSink for FakeRescue {
    fn capture(&self, _root: &Path) -> Result<RescueRef, CheckpointError> {
        if self.panic_if_called {
            panic!("resume must NOT re-capture the rescue");
        }
        Ok(RescueRef {
            ref_: "restore-rescue@cafe".to_string(),
            head: Some("restore-rescue".to_string()),
        })
    }
}

fn args(control: &Path, resume: bool) -> ExecuteArgs {
    ExecuteArgs {
        control_dir: control.to_path_buf(),
        resume,
        dry_run: false,
    }
}

fn run(
    root: &TempRoot,
    plan: &RestorePlan,
    a: &ExecuteArgs,
    rescue: &FakeRescue,
    captured: Option<&CapturedPaths>,
) -> Result<checkpoint_restore::execute::ExecuteOutcome, checkpoint_format::CheckpointError> {
    let auth = authority(&root.0);
    // CONFIRM FIRST: the typed token binds this exact plan + root.
    let token = checkpoint_restore::execute::confirm_plan(
        &auth,
        plan,
        captured,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    execute_restore::<FakeRescue>(
        &auth,
        plan,
        a,
        Some(&token),
        Some(rescue),
        None,
        captured,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
}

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
    };
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let outcome = run(
        &t,
        &plan,
        &args(&control, false),
        &FakeRescue {
            panic_if_called: false,
        },
        None,
    )
    .unwrap();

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
    };
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let enumerated =
        CapturedPaths::Enumerated(["u0.txt", "u1.txt"].iter().map(|s| s.to_string()).collect());
    // CONFIRMED-FALSE token: the ceremony's second confirmation was
    // explicitly withheld, so the unusual delete set refuses.
    let auth = authority(&t.0);
    let declined = checkpoint_restore::execute::confirm_plan(
        &auth,
        &plan,
        Some(&enumerated),
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        false,
    )
    .unwrap_err();
    // The refusal happened at confirmation time; execution is never reached
    // with a receipt that was never minted.
    let _unused = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control, false),
        None, // confirmation itself refused; nothing reaches execution
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        Some(&enumerated),
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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
        &args(&control, false),
        &FakeRescue {
            panic_if_called: false,
        },
        Some(&enumerated),
    )
    .unwrap();
    assert_eq!(outcome.deleted.len(), 3);
}

#[test]
fn incomplete_intent_refuses_fresh_and_resume_carries_the_rescue() {
    let t = TempRoot::new("resume");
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
    };
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    // A previous run died after the rescue: durable evidence says rescued,
    // bound to THIS plan and THIS root witness (as a real run records).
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
    };
    record_intent(&control, &prior).unwrap();

    // FRESH restore over it refuses — starting fresh could overwrite the
    // only recovery evidence.
    let err = run(
        &t,
        &plan,
        &args(&control, false),
        &FakeRescue {
            panic_if_called: true,
        },
        None,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/incomplete-restore-present");
    assert!(t.0.join("f.txt").exists(), "refusal touched nothing");

    // RESUME carries the prior rescue ref (the sink would panic if called),
    // skips re-asking consent, and drives to completion.
    let outcome = run(
        &t,
        &plan,
        &args(&control, true),
        &FakeRescue {
            panic_if_called: true,
        },
        None,
    )
    .unwrap();
    assert!(outcome.resumed);
    assert_eq!(outcome.rescue_ref.as_deref(), Some("carried@rescue"));
    assert!(!t.0.join("f.txt").exists());
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Complete(intent) => {
            assert_eq!(intent.rescue_ref, "carried@rescue");
            assert_eq!(intent.rescue_head.as_deref(), Some("carried"));
            assert!(intent.finished_at.is_some());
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
        },
    )
    .unwrap();
    std::fs::write(project.0.join("tree.txt"), b"live-tree-bytes").unwrap();

    let rescue = checkpoint_restore::rescue::StoreRescue {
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

    // OWNERSHIP + RECOVERABILITY PROOF (Wave-2 review): resolve the head to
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
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let a = args(&control, false);

    // NO token at all refuses.
    let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &a,
        None,
        Some(&FakeRescue {
            panic_if_called: false,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/no-confirmation");

    // A token minted against a DIFFERENT root is stale here.
    let other = TempRoot::new("stale-other");
    let foreign = checkpoint_restore::execute::confirm_plan(
        &authority(&other.0),
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &a,
        Some(&foreign),
        Some(&FakeRescue {
            panic_if_called: false,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/stale-confirmation");
    assert!(t.0.join("f.txt").exists(), "refusal touched nothing");

    // Changing the PLAN after confirmation is the same staleness.
    let token = checkpoint_restore::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let mut changed = plan.clone();
    changed.delete_paths.push("g.txt".into());
    let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &changed,
        &a,
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: false,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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
    };
    let auth = authority(&t.0);
    let token = checkpoint_restore::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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
    let a = args(&control, false);
    let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &a,
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/root-identity-changed");
    // The sink would have panicked: it was never called.
    let _ = std::fs::remove_dir_all(&moved);
}

#[test]
fn destination_change_after_confirmation_stales_the_token() {
    // THE RECEIPT IS FOR WHAT WAS MEASURED (Wave-2 review #2): confirm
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
    };
    let auth = authority(&t.0);
    let token = checkpoint_restore::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    // ...then x.txt APPEARS before execution. Same inode identity? Even
    // the whole root unchanged — but the MEASURED CONSEQUENCE changed:
    // what was a create is now an overwrite of real bytes.
    std::fs::write(t.0.join("x.txt"), b"different-and-longer").unwrap();
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control, false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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
    };
    let auth = authority(&t.0);
    let token = checkpoint_restore::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    std::fs::write(t.0.join("y.txt"), b"changed-after-consent").unwrap();
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control, false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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
            },
        )
        .unwrap();
    }
    let w1 = checkpoint_restore::rescue::witness_source(&store, "h1").unwrap();
    let w2 = checkpoint_restore::rescue::witness_source(&store, "h2").unwrap();
    let mut plan = RestorePlan {
        source_tip: Some(w1),
        root_override: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: Some(store.clone()),
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let token = checkpoint_restore::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    plan.source_tip = Some(w2);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control, false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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
    };
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    let confirmed_with_inert = checkpoint_restore::execute::confirm_plan(
        &auth,
        &base(vec![("skip.txt".into(), "boundary".into())]),
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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
        },
    ] {
        let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
            &auth,
            &mutated,
            &args(&control, false),
            Some(&confirmed_with_inert),
            Some(&FakeRescue {
                panic_if_called: true,
            }),
            None,
            None,
            checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap_err();
        assert_eq!(err.code, "restore/stale-confirmation");
    }
}

#[test]
fn equal_total_delete_substitution_stales_the_token() {
    // THE RECEIPT BINDS ROW IDENTITIES, NOT TOTALS (Wave-2 review #3):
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
    };
    let auth = authority(&t.0);
    let token = checkpoint_restore::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    // THE SUBSTITUTION: equal total bytes, different per-path rows.
    std::fs::write(t.0.join("a.txt"), vec![b'A'; 50]).unwrap();
    std::fs::write(t.0.join("b.txt"), vec![b'B'; 100]).unwrap();
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control, false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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
            },
        )
        .unwrap()
    };
    mint(1);
    let store_root = t.0.join("store");
    // The plan carries the WITNESSED record id of the CURRENT tip...
    let source_tip = checkpoint_restore::rescue::witness_source(&store_root, "main").unwrap();
    let mut plan = RestorePlan {
        source_tip: Some(source_tip),
        root_override: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: Some(store_root.clone()),
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&t.0);
    let token = checkpoint_restore::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    // ...then MAIN MOVES without touching the supplied plan string.
    mint(2);
    // The supplied plan STILL presents the original witnessed value; only
    // the store's actual state moved.
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control, false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/source-tip-moved");
    assert!(t.0.join("f.txt").exists(), "refusal preceded all mutation");
    let _ = &mut plan;
}

#[test]
fn legacy_js_intent_is_inspectable_but_not_rust_resumable() {
    // P2: a frozen-JS intent carries no plan_digest. It reads fine, but
    // Rust REFUSES to resume it with a DEDICATED code rather than failing
    // an opaque mismatch.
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
        plan_digest: None, // <- frozen JS never wrote one
        started_at: "t0".into(),
        finished_at: None,
    };
    record_intent(&control, &prior).unwrap();
    // It INSPECTS cleanly...
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(_) => {}
        other => panic!("legacy intent should inspect incomplete, got {other:?}"),
    }
    // ...and resume gets the DEDICATED refusal with a recovery path.
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let err = run(
        &t,
        &plan,
        &args(&control, true),
        &FakeRescue {
            panic_if_called: true,
        },
        None,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/resume-legacy-intent");
    assert!(t.0.join("f.txt").exists());
}

#[test]
fn consent_matrix_every_binding_field_stales_independently() {
    // TABLE-DRIVEN IDENTITY PROOF (Wave-2 review #4): each entry mutates
    // exactly ONE binding field of the confirmed base scenario; execution
    // with the base token MUST refuse restore/stale-confirmation. The
    // matrix is the mechanical counterpart of
    // rust-campaign/G4-WAVE2-CONSENT-MATRIX.md.
    let t = TempRoot::new("matrix");
    std::fs::write(t.0.join("doomed.txt"), vec![b'd'; 100]).unwrap();
    let store = t.0.join("store");
    let now = || 1_760_000_000_000_u64;
    checkpoint_store::init_store(&store, "proj", "rootid", now).unwrap();
    checkpoint_store::checkpoint(
        &checkpoint_store::Publisher::open(store.as_path()).unwrap(),
        "proj",
        "rootid",
        now,
        &checkpoint_store::CheckpointArgs {
            lanes: vec![("state".into(), checkpoint_format::JsonValue::Int(0))],
            producer_app: "test",
            producer_version: "0",
            ts: "t",
            parent: None,
            head: None,
            promote: true,
        },
    )
    .unwrap();
    let witnessed_tip = checkpoint_restore::rescue::witness_source(&store, "main").unwrap();

    let base_plan = || RestorePlan {
        source_tip: Some(witnessed_tip.clone()),
        delete_paths: vec!["doomed.txt".into()],
        entries: vec![
            ManifestEntry::File {
                path: "new.txt".into(),
                digest: sha(b"payload"),
                size: 7,
                mode: Some(0o644),
            },
            ManifestEntry::Link {
                path: "l.txt".into(),
                target: "../elsewhere".into(),
            },
        ],
        store_root_real: Some(store.clone()),
        floor_paths: vec![PathBuf::from("/somewhere/floor")],
        protected_by_boundary: vec![("p.txt".into(), ".git".into())],
        inert_by_boundary: vec![("i.txt".into(), "boundary now covers it".into())],
        root_override: None,
    };
    let auth = authority(&t.0);
    let token = checkpoint_restore::execute::confirm_plan(
        &auth,
        &base_plan(),
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();

    type Mutation<'a> = (&'a str, Box<dyn Fn(&mut RestorePlan) + 'a>);
    let mutations: Vec<Mutation> = vec![
        (
            "source tip witness",
            Box::new(|p: &mut RestorePlan| {
                p.source_tip = Some(format!("{}x", p.source_tip.as_deref().unwrap_or_default()));
            }),
        ),
        (
            "delete path",
            Box::new(|p| {
                p.delete_paths = vec!["other-doomed.txt".into()];
            }),
        ),
        (
            "write path",
            Box::new(|p| {
                if let ManifestEntry::File { path, .. } = &mut p.entries[0] {
                    *path = "renamed-new.txt".into();
                }
            }),
        ),
        (
            "write digest",
            Box::new(|p| {
                if let ManifestEntry::File { digest, .. } = &mut p.entries[0] {
                    *digest = sha(b"OTHER-PAYLOAD");
                }
            }),
        ),
        (
            "write size",
            Box::new(|p| {
                if let ManifestEntry::File { size, .. } = &mut p.entries[0] {
                    *size = 9;
                }
            }),
        ),
        (
            "write mode",
            Box::new(|p| {
                if let ManifestEntry::File { mode, .. } = &mut p.entries[0] {
                    *mode = Some(0o755);
                }
            }),
        ),
        (
            "link target",
            Box::new(|p| {
                // Mutate the EXISTING manifest link's target (entries[1]).
                match &mut p.entries[1] {
                    ManifestEntry::Link { target, .. } => {
                        *target = "../SOMEWHERE-ELSE".into();
                    }
                    other => {
                        panic!("matrix base entries[1] must be the link, got {other:?}")
                    }
                }
            }),
        ),
        (
            "entry kind file->link",
            Box::new(|p| {
                p.entries[0] = ManifestEntry::Link {
                    path: "new.txt".into(),
                    target: "../elsewhere".into(),
                };
            }),
        ),
        (
            "store boundary",
            Box::new(|p| {
                p.store_root_real = Some(PathBuf::from("/somewhere/OTHER-store"));
            }),
        ),
        (
            "floor path",
            Box::new(|p| {
                p.floor_paths = vec![PathBuf::from("/somewhere/OTHER-floor")];
            }),
        ),
        (
            "protected row",
            Box::new(|p| {
                p.protected_by_boundary = vec![("q.txt".into(), ".git".into())];
            }),
        ),
        (
            "inert row removed",
            Box::new(|p| {
                p.inert_by_boundary = vec![];
            }),
        ),
        (
            "root override added",
            Box::new(|p| {
                p.root_override = Some(checkpoint_restore::execute::RootOverrideEvidence {
                    expected_root_id: "aaa".into(),
                    actual_root_id: "bbb".into(),
                });
            }),
        ),
    ];

    for (name, mutate) in &mutations {
        let mut mutated = base_plan();
        mutate(&mut mutated);
        let control = t.0.join(format!("control-{name}").replace('/', "_"));
        std::fs::create_dir_all(&control).unwrap();
        let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
            &auth,
            &mutated,
            &args(&control, false),
            Some(&token),
            Some(&FakeRescue {
                panic_if_called: true,
            }),
            None,
            None,
            checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap_err();
        // Source-tip mutations may surface as EITHER a digest staleness or
        // the dedicated moved-source refusal — both refuse before effects.
        // Every binding-field mutation must produce a TYPED PRE-EFFECT
        // REFUSAL: digest staleness, a moved/unreadable source witness, or
        // an unwitnessable plan (the mutated field changed WHERE the
        // witness is verified). What is forbidden is success.
        let staled = matches!(
            err.code,
            "restore/stale-confirmation"
                | "restore/source-tip-moved"
                | "restore/source-head-read-failed"
                | "restore/source-unwitnessable"
        );
        assert!(
            staled,
            "mutation [{name}] did not refuse before effects ({})",
            err.code
        );
        assert!(
            !control.join("restore-intent.json").exists(),
            "mutation [{name}] wrote evidence"
        );
    }

    // AND THE BASE ITSELF STILL PASSES token validation (reaches the
    // rescue gate — the sink panics there, which is our sentinel).
    let control = t.0.join("control-base-ok");
    std::fs::create_dir_all(&control).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        checkpoint_restore::execute::execute_restore::<FakeRescue>(
            &auth,
            &base_plan(),
            &args(&control, false),
            Some(&token),
            Some(&FakeRescue {
                panic_if_called: true,
            }),
            None,
            None,
            checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        )
    }));
    assert!(
        result.is_err(),
        "base plan must reach rescue capture (sentinel panic)"
    );
}

#[test]
fn root_override_renders_in_dry_run_and_real_run_lines() {
    // OUTCOME-LEVEL PROOF (Wave-2 review #5): the confirmed different-root
    // fact is VISIBLE in both the dry run and the destructive run.
    let t = TempRoot::new("override");
    std::fs::write(t.0.join("f.txt"), b"x").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        root_override: Some(checkpoint_restore::execute::RootOverrideEvidence {
            expected_root_id: "captured-root-identity-1234".into(),
            actual_root_id: "live-root-identity-5678".into(),
        }),
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    // Dry run renders it.
    let dry = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &ExecuteArgs {
            control_dir: control.clone(),
            resume: false,
            dry_run: true,
        },
        None,
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    let diff_root = dry
        .lines
        .iter()
        .find(|l| l.contains("!! DIFFERENT ROOT"))
        .expect("dry run must render DIFFERENT ROOT");
    // The frozen renderer shows 12-char identity prefixes.
    assert!(diff_root.contains(&"captured-root-identity-1234"[..12]));
    assert!(diff_root.contains(&"live-root-identity-5678"[..12]));

    // Real run renders it too (before any consent refusal we confirm).
    let token = checkpoint_restore::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let outcome = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control, false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: false,
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    assert!(outcome
        .lines
        .iter()
        .any(|l| l.contains("!! DIFFERENT ROOT")));
}

#[test]
fn cannot_tell_error_detail_changes_the_consequence_receipt() {
    // DIRECT PROJECTION TEST: two cannot-tell deletes with identical
    // path/code/message but DIFFERENT canonical detail must produce
    // different consequence digests — and a receipt minted for one must
    // stale when only the detail changes.
    use checkpoint_format::{error::refusal, JsonObject, JsonValue};
    let err_a = refusal(
        "fs/type-mismatch",
        "ancestor is a symlink",
        JsonObject::from([("path", JsonValue::from("swap/deep.txt"))]),
    );
    let err_b = refusal(
        "fs/type-mismatch",
        "ancestor is a symlink",
        JsonObject::from([("path", JsonValue::from("swap/OTHER.txt"))]),
    );
    let mk = |e: &checkpoint_format::CheckpointError| {
        let mut a = Announcement {
            root: "/w".into(),
            ..Announcement::default()
        };
        a.cannot_tell_deletes
            .push(("swap/deep.txt".into(), e.clone()));
        let assessment = checkpoint_restore::announce::assess_delete_set(
            &a,
            None,
            checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        );
        RestorePlan::consequence_digest(&a, &assessment).unwrap()
    };
    assert_ne!(
        mk(&err_a),
        mk(&err_b),
        "detail must participate in the receipt"
    );
}

#[test]
fn out_of_range_announced_total_refuses_with_typed_code() {
    // PUBLIC RESULT PIN (Wave-2 review #6): the numeric refusal code
    // survives record_intent — it is NOT flattened into an opaque error.
    let dir = std::env::temp_dir().join(format!("ckpt-oob-intent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let auth_root = dir.join("root");
    std::fs::create_dir_all(&auth_root).unwrap();
    let auth = authority(&auth_root);
    let intent = RestoreIntent {
        phase: RestorePhase::Rescued,
        root: auth_root.to_string_lossy().to_string(),
        root_id: auth.identity_summary(),
        rescue_ref: "r".into(),
        rescue_head: None,
        announced: checkpoint_restore::describe::AnnouncedTotals {
            count: 0,
            total_bytes: u64::MAX, // <- wraps i64 if cast unchecked
            overwrite_count: 0,
            overwrite_bytes: 0,
        },
        confirmed_unusual: false,
        unusual_reasons: vec![],
        planned_deletes: vec![],
        planned_writes: vec![],
        plan_digest: None,
        started_at: "t".into(),
        finished_at: None,
    };
    let err = record_intent(&dir, &intent).unwrap_err();
    assert_eq!(err.code, "restore/consequence-out-of-range");
    assert!(!dir.join("restore-intent.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn canonical_announcement_serialization_is_mutation_complete() {
    // FIELD-ENUMERATION EVIDENCE (Wave-3 re-review P1): mutating ANY
    // typed field of the announcement changes the canonical JSON. A
    // second projection that drops a field would show up here as an
    // unchanged digest.
    use checkpoint_restore::announce::{
        Announcement, BlockedWrite, DeleteRow, OverwriteRow, RefusalKind, RefusedWrite,
        RootOverride,
    };
    let err = || {
        checkpoint_format::error::refusal(
            "restore/probe",
            "probe message",
            JsonObject::from([("k", JsonValue::from("v"))]),
        )
    };
    // Variant builders for the discriminator subfield mutants.
    let refusal_with = |code: &'static str| {
        checkpoint_format::error::refusal(
            code,
            "probe message",
            JsonObject::from([("k", JsonValue::from("v"))]),
        )
    };
    let refusal_with_msg = |msg: &str| {
        checkpoint_format::error::refusal(
            "restore/probe",
            msg,
            JsonObject::from([("k", JsonValue::from("v"))]),
        )
    };
    let base = || Announcement {
        root: "/r".into(),
        deletes: vec![DeleteRow {
            resolved: PathBuf::from("/r/d"),
            path: "d".into(),
            size: 5,
            is_link: false,
        }],
        overwrites: vec![OverwriteRow {
            path: "o".into(),
            bytes_at_risk: 7,
            new_size: Some(9),
            is_link: false,
        }],
        creates: vec!["c".into()],
        relinks: vec!["l".into()],
        verified_count: 1,
        emptied_dirs: vec!["e".into()],
        kept_dirs: vec![("k".into(), 2)],
        gone_deletes: vec!["g".into()],
        escaped_deletes: vec![("x".into(), PathBuf::from("/esc"))],
        boundary_escaped_deletes: vec![("b".into(), ".git".into(), PathBuf::from("/bg"))],
        directory_collisions: vec!["dc".into()],
        cannot_tell_deletes: vec![("u".into(), err())],
        orphan_staging: vec!["tmp/ours".into()],
        protected_by_boundary: vec![("p".into(), ".git".into())],
        inert_by_boundary: vec![("i".into(), "floor".into())],
        blocked_writes: vec![BlockedWrite {
            path: "bw".into(),
            resolved: PathBuf::from("/bw"),
        }],
        write_refused: vec![RefusedWrite {
            path: "wr".into(),
            kind: RefusalKind::OutsideRoot(PathBuf::from("/out")),
        }],
        root_override: Some(RootOverride {
            expected_root_id: "e1".into(),
            actual_root_id: "a1".into(),
        }),
    };
    let json_of = |a: &Announcement| {
        checkpoint_format::stringify_json(
            &checkpoint_restore::consequence_json::announcement_json(a).unwrap(),
        )
        .unwrap()
    };
    let baseline = json_of(&base());
    let mut mutated = base();
    mutated.root = "/OTHER".into();
    assert_ne!(baseline, json_of(&mutated), "root");
    for case in [
        ("delete path", {
            let mut m = base();
            m.deletes[0].path = "d2".into();
            m
        }),
        ("delete resolved", {
            let mut m = base();
            m.deletes[0].resolved = PathBuf::from("/r/d2");
            m
        }),
        ("delete size", {
            let mut m = base();
            m.deletes[0].size = 6;
            m
        }),
        ("delete is_link", {
            let mut m = base();
            m.deletes[0].is_link = true;
            m
        }),
        ("overwrite path", {
            let mut m = base();
            m.overwrites[0].path = "o2".into();
            m
        }),
        ("overwrite new_size", {
            let mut m = base();
            m.overwrites[0].new_size = Some(11);
            m
        }),
        ("overwrite new_size null", {
            let mut m = base();
            m.overwrites[0].new_size = None;
            m
        }),
        ("overwrite is_link", {
            let mut m = base();
            m.overwrites[0].is_link = true;
            m
        }),
        ("overwrites", {
            let mut m = base();
            m.overwrites[0].bytes_at_risk = 8;
            m
        }),
        ("creates", {
            let mut m = base();
            m.creates.push("c2".into());
            m
        }),
        ("relinks", {
            let mut m = base();
            m.relinks.clear();
            m
        }),
        ("verified_count", {
            let mut m = base();
            m.verified_count = 2;
            m
        }),
        ("emptied_dirs", {
            let mut m = base();
            m.emptied_dirs.push("e2".into());
            m
        }),
        ("kept_dirs", {
            let mut m = base();
            m.kept_dirs[0].1 = 3;
            m
        }),
        ("gone_deletes", {
            let mut m = base();
            m.gone_deletes.push("g2".into());
            m
        }),
        ("escaped_deletes", {
            let mut m = base();
            m.escaped_deletes[0].1 = PathBuf::from("/esc2");
            m
        }),
        ("boundary_escaped path", {
            let mut m = base();
            m.boundary_escaped_deletes[0].0 = "b2".into();
            m
        }),
        ("boundary_escaped boundary", {
            let mut m = base();
            m.boundary_escaped_deletes[0].1 = "store".into();
            m
        }),
        ("boundary_escaped resolved", {
            let mut m = base();
            m.boundary_escaped_deletes[0].2 = PathBuf::from("/bg2");
            m
        }),
        ("directory_collisions", {
            let mut m = base();
            m.directory_collisions.push("dc2".into());
            m
        }),
        ("cannot_tell_code", {
            let mut m = base();
            m.cannot_tell_deletes[0].1.code = "restore/other";
            m
        }),
        ("cannot_tell_message", {
            let mut m = base();
            m.cannot_tell_deletes[0].1.message = "DIFFERENT".into();
            m
        }),
        ("cannot_tell_detail", {
            let mut m = base();
            m.cannot_tell_deletes[0]
                .1
                .detail
                .set("k", JsonValue::from("v2"));
            m
        }),
        ("orphan_staging", {
            let mut m = base();
            m.orphan_staging.push("tmp/more".into());
            m
        }),
        ("protected_by_boundary", {
            let mut m = base();
            m.protected_by_boundary[0].1 = "floor".into();
            m
        }),
        ("inert_by_boundary", {
            let mut m = base();
            m.inert_by_boundary[0].0 = "i2".into();
            m
        }),
        ("blocked_writes", {
            let mut m = base();
            m.blocked_writes[0].resolved = PathBuf::from("/bw2");
            m
        }),
        ("write_refused", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::StructuralRefusal(err());
            m
        }),
        // EVERY DISCRIMINATOR SUBFIELD, independently (round-5 review):
        ("refusal row path", {
            let mut m = base();
            m.write_refused[0].path = "wr2".into();
            m
        }),
        ("outside-root resolved", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::OutsideRoot(PathBuf::from("/out2"));
            m
        }),
        ("boundary name", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::Boundary {
                boundary: "store".into(),
                resolved: PathBuf::from("/bg"),
            };
            m
        }),
        ("boundary resolved", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::Boundary {
                boundary: ".git".into(),
                resolved: PathBuf::from("/bg2"),
            };
            m
        }),
        ("structural error code", {
            let mut m = base();
            m.write_refused[0].kind =
                RefusalKind::StructuralRefusal(refusal_with("restore/other-code"));
            m
        }),
        ("structural error message", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::StructuralRefusal(refusal_with_msg("DIFFERENT"));
            m
        }),
        ("structural error detail", {
            let mut m = base();
            let mut e = err();
            e.detail.set("k", JsonValue::from("v2"));
            m.write_refused[0].kind = RefusalKind::StructuralRefusal(e);
            m
        }),
        ("content-unmeasurable error code", {
            let mut m = base();
            m.write_refused[0].kind =
                RefusalKind::ContentUnmeasurableButWritable(refusal_with("restore/cu-code"));
            m
        }),
        ("write_refused_error_message", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::ContentUnmeasurableButWritable({
                let e = err();
                checkpoint_format::error::refusal(
                    e.code,
                    format!("{}!", e.message),
                    e.detail.clone(),
                )
            });
            m
        }),
        ("root_override", {
            let mut m = base();
            m.root_override = None;
            m
        }),
    ] {
        assert_ne!(
            baseline,
            json_of(&case.1),
            "field {} must mutate the canonical JSON",
            case.0
        );
    }
}

#[test]
fn assessment_serialization_matches_frozen_never_captured_semantics() {
    // ORACLE-VALUE PARITY (Wave-3 re-review round 3): never_captured is
    // the delete targets ABSENT from the captured set — never the whole
    // set, and [] whenever there are no delete targets even when the set
    // could not be read.
    use checkpoint_restore::announce::{
        assess_delete_set, Announcement, CapturedPaths, DeleteRow, DeleteThresholds,
    };
    let thresholds = DeleteThresholds {
        max_deletes: 100,
        max_bytes: 50 * 1024 * 1024,
    };
    let row = |path: &str| DeleteRow {
        path: path.into(),
        resolved: PathBuf::from(format!("/r/{path}")),
        size: 1,
        is_link: false,
    };
    let announcement = |paths: &[&str]| Announcement {
        root: String::new(),
        deletes: paths.iter().map(|p| row(p)).collect(),
        ..Announcement::default()
    };
    let enumerated =
        |paths: &[&str]| CapturedPaths::Enumerated(paths.iter().map(|p| p.to_string()).collect());
    let js = |a: &Announcement, c: Option<&CapturedPaths>| {
        let assessed = assess_delete_set(a, c, thresholds);
        checkpoint_restore::consequence_json::assessment_json(&assessed).unwrap()
    };
    let never = |v: &JsonValue| -> Vec<String> {
        match v.as_object().and_then(|o| o.get("never_captured")) {
            Some(JsonValue::Array(rows)) => rows
                .iter()
                .filter_map(|r| r.as_str().map(str::to_string))
                .collect(),
            _ => panic!("never_captured must be an array here"),
        }
    };

    // captured "d", deleting "d" -> []  (the case my old test pinned WRONG)
    let out = js(&announcement(&["d"]), Some(&enumerated(&["d"])));
    assert_eq!(never(&out), Vec::<String>::new());
    // deleting "d", captured only "other" -> ["d"]
    let out = js(&announcement(&["d"]), Some(&enumerated(&["other"])));
    assert_eq!(never(&out), vec!["d".to_string()]);
    // deleting two, neither captured -> both named
    let out = js(&announcement(&["a", "b"]), Some(&enumerated(&[])));
    assert_eq!(never(&out), vec!["a".to_string(), "b".to_string()]);
    // EMPTY DELETE SET + cannot-enumerate -> [] (take's law), NOT null
    let cannot = CapturedPaths::CannotTell {
        reason: "boom".into(),
    };
    let out = js(&announcement(&[]), Some(&cannot));
    assert_eq!(never(&out), Vec::<String>::new());
    assert_eq!(
        out.as_object().unwrap().get("cannot_tell"),
        Some(&JsonValue::Bool(false)),
        "an empty delete set has nothing to be unsure about"
    );
    // NON-EMPTY deletes + cannot-enumerate -> null (an absent answer is
    // not an empty one)
    let out = js(&announcement(&["d"]), Some(&cannot));
    assert_eq!(
        out.as_object().unwrap().get("never_captured"),
        Some(&JsonValue::Null)
    );
    assert_eq!(
        out.as_object().unwrap().get("cannot_tell"),
        Some(&JsonValue::Bool(true))
    );
}

#[test]
fn execute_outcome_carries_the_durable_intents_rescue_head() {
    // READ-BACK (Wave-3 re-review P2): ExecuteOutcome.rescue_head equals
    // the rescue identity durably recorded in the intent — one rescue,
    // two discoverable spellings.
    let dir = std::env::temp_dir().join(format!("ckpt-outcome-head-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let control = dir.join("control");
    std::fs::create_dir_all(&control).unwrap();
    std::fs::write(dir.join("doomed.txt"), b"bye").unwrap();
    let t = TempDirGuard(dir);
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["doomed.txt".into()],
        entries: vec![checkpoint_restore::announce::ManifestEntry::Link {
            path: "link.txt".into(),
            target: "../elsewhere".into(),
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let authority = authority(&t.0);
    let token = confirm_plan(
        &authority,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let outcome = execute_restore(
        &authority,
        &plan,
        &ExecuteArgs {
            control_dir: control.clone(),
            resume: false,
            dry_run: false,
        },
        Some(&token),
        Some(&RescueProbe {
            head: Some("pre-load-0801".to_string()),
        }),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Complete(intent) => {
            assert_eq!(
                outcome.rescue_ref.as_deref(),
                Some(intent.rescue_ref.as_str())
            );
            assert_eq!(
                outcome.rescue_head.as_deref(),
                intent.rescue_head.as_deref()
            );
        }
        other => panic!("expected complete intent, got {other:?}"),
    }
}

struct TempDirGuard(std::path::PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct RescueProbe {
    head: Option<String>,
}
impl checkpoint_restore::rescue::RescueSink for RescueProbe {
    fn capture(
        &self,
        _root: &Path,
    ) -> Result<checkpoint_restore::rescue::RescueRef, CheckpointError> {
        Ok(checkpoint_restore::rescue::RescueRef {
            ref_: "outcome-head-rescue".to_string(),
            head: self.head.clone(),
        })
    }
}

#[test]
fn describe_delete_set_measures_the_real_resolved_landing_place() {
    // END-TO-END ORACLE VALUE (Wave-3 re-review round 4): the resolved
    // path in targets[] must be the ABSOLUTE handle-observed landing
    // place of a real file, not a hand-built literal.
    use checkpoint_restore::describe::describe_delete_set;
    let dir = std::env::temp_dir().join(format!("ckpt-resolved-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("doomed.txt"), b"bye").unwrap();
    let authority = authority(&dir);
    let announcement = describe_delete_set(
        &authority,
        &dir.display().to_string(),
        &["doomed.txt".to_string()],
        None,
        &[],
    );
    assert_eq!(announcement.deletes.len(), 1);
    let row = &announcement.deletes[0];
    assert_eq!(row.path, "doomed.txt");
    assert_eq!(
        row.resolved,
        dir.join("doomed.txt"),
        "resolved must be the real absolute landing place"
    );
}

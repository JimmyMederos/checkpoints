//! Wave 2 end-to-end proofs for the destructive restore: the full
//! happy path, consent gates, resume law, and the StoreRescue minted
//! against a REAL disposable store.

use std::path::{Path, PathBuf};

use checkpoint_format::CheckpointError;
use checkpoint_restore::announce::{CapturedPaths, ManifestEntry};
use checkpoint_restore::describe::{
    inspect_intent, record_intent, RestoreInspection, RestoreIntent, RestorePhase,
};
use checkpoint_restore::execute::{execute_restore, ExecuteArgs, RestorePlan};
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
    let token = checkpoint_restore::execute::confirm_plan(&auth, plan, true);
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
    let declined = checkpoint_restore::execute::confirm_plan(&auth, &plan, false);
    let err = checkpoint_restore::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control, false),
        Some(&declined),
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        Some(&enumerated),
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/unusual-delete-set");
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
        plan_digest: Some(plan.digest(&auth.identity_summary())),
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
    let foreign = checkpoint_restore::execute::confirm_plan(&authority(&other.0), &plan, true);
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
    let token = checkpoint_restore::execute::confirm_plan(&auth, &plan, true);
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
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&t.0);
    let token = checkpoint_restore::execute::confirm_plan(&auth, &plan, true);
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

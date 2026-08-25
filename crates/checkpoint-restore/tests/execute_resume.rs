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
        confirm_unusual: true,
    }
}

fn run(
    root: &TempRoot,
    plan: &RestorePlan,
    a: &ExecuteArgs,
    rescue: &FakeRescue,
    captured: Option<&CapturedPaths>,
) -> Result<checkpoint_restore::execute::ExecuteOutcome, checkpoint_format::CheckpointError> {
    execute_restore::<FakeRescue>(
        &authority(&root.0),
        plan,
        a,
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
    let mut a = args(&control, false);
    a.confirm_unusual = false;
    let err = run(
        &t,
        &plan,
        &a,
        &FakeRescue {
            panic_if_called: true,
        },
        Some(&enumerated),
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/unusual-delete-set");
    // Nothing was touched by the refusal.
    assert!(t.0.join("u0.txt").exists());
    assert!(!control.join("restore-intent.json").exists());
    // Confirmed, it proceeds.
    let mut a_confirmed = args(&control, false);
    a_confirmed.confirm_unusual = true;
    let outcome = run(
        &t,
        &plan,
        &a_confirmed,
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

    // A previous run died after the rescue: durable evidence says rescued.
    let prior = RestoreIntent {
        phase: RestorePhase::Rescued,
        root: t.0.to_string_lossy().to_string(),
        root_id: "rid".into(),
        rescue_ref: "carried@rescue".into(),
        rescue_head: Some("carried".into()),
        announced: Default::default(),
        confirmed_unusual: true,
        unusual_reasons: vec![],
        planned_deletes: vec!["f.txt".into()],
        planned_writes: vec![],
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
    let heads_reader = checkpoint_history::heads::HeadStoreReader::new(
        &checkpoint_format::layout(&store.0).heads_dir,
        &checkpoint_format::layout(&store.0).current_file,
    );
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
}

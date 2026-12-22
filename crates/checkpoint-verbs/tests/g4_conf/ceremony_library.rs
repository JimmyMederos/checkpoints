use checkpoint_reconcile::announce::CapturedPaths;
use checkpoint_reconcile::execute::{confirm_plan, execute_restore, RestorePlan};

use super::common::TempDir;
use super::support::{authority, FakeRescue, FixtureControl, THRESHOLDS};

// ---------------------------------------------------------------------------
// THE RESTORE CEREMONY — consent-bound plans:
// typed confirmation is REQUIRED, goes STALE when the measured consequence
// moves, and an unusual delete set demands the explicit second
// confirmation.
//
// SCOPE HONESTY: these are
// LIBRARY-level rungs only. The real-binary ceremony rung — a human-facing
// process actually prompted for consent — is covered by
// `ceremony_process.rs` (out-of-process runs of the same public verb) and by
// the CLI's own real-binary tests.
#[test]
fn ceremony_library_rungs_and_missing_cli() {
    // (a) confirmation=None refuses and touches nothing.
    let t = TempDir::new("ceremony-none");
    std::fs::write(t.0.join("doomed.txt"), b"x").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["doomed.txt".into()],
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
    let err = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        None,
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/no-confirmation");
    assert!(t.0.join("doomed.txt").exists(), "refusal touched nothing");

    // (b) a STALE token: valid when minted, then the doomed file's bytes
    // change so the measured consequence moves — execution refuses.
    let t2 = TempDir::new("ceremony-stale");
    std::fs::write(t2.0.join("doomed.txt"), b"before-consent").unwrap();
    let plan2 = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["doomed.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth2 = authority(&t2.0);
    let control2 = t2.0.join("control");
    std::fs::create_dir_all(&control2).unwrap();
    let token = confirm_plan(&auth2, &plan2, None, THRESHOLDS, true).unwrap();
    std::fs::write(t2.0.join("doomed.txt"), b"AFTER-consent-different-length").unwrap();
    let err = execute_restore::<FakeRescue>(
        &auth2,
        &plan2,
        &FixtureControl::new(&control2).args(false),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/stale-confirmation");
    assert!(t2.0.join("doomed.txt").exists());

    // (c) UNUSUAL delete set: deleting most of the directory escalates; the
    // ceremony refuses without the explicit second confirmation and admits it
    // with one. A path no checkpoint holds is no reason by itself: the rescue
    // holds it.
    let t3 = TempDir::new("ceremony-unusual");
    let doomed: Vec<String> = (0..11).map(|n| format!("never-captured-{n}.txt")).collect();
    for name in &doomed {
        std::fs::write(t3.0.join(name), b"unsaved").unwrap();
    }
    let plan3 = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: doomed.clone(),
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth3 = authority(&t3.0);
    let one = RestorePlan {
        delete_paths: doomed[..1].to_vec(),
        ..plan3.clone()
    };
    let enumerated = CapturedPaths::Enumerated(std::collections::BTreeSet::new());
    let declined = confirm_plan(&auth3, &plan3, Some(&enumerated), THRESHOLDS, false).unwrap_err();
    assert_eq!(declined.code, "restore/unusual-delete-set");
    assert!(t3.0.join(&doomed[0]).exists());
    assert!(confirm_plan(&auth3, &one, Some(&enumerated), THRESHOLDS, false).is_ok());
    let admitted = confirm_plan(&auth3, &plan3, Some(&enumerated), THRESHOLDS, true);
    assert!(admitted.is_ok(), "accept_unusual=true mints the receipt");
}

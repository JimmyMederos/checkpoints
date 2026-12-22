#[cfg(unix)]
use checkpoint_reconcile::announce::ManifestEntry;
use checkpoint_reconcile::execute::{confirm_plan, execute_restore, RestorePlan};

use super::common::{write_file, TempDir};
use super::support::{authority, FakeRescue, FixtureControl, THRESHOLDS};

// ---------------------------------------------------------------------------
// LINK ESCAPE — restore torture law 3 (TOCTOU). Two sides.
//
// WRITE SIDE: the tree moved between planning and effect. The plan was
// built while P/sub was a REAL directory; before execution it is swapped
// for a symlink pointing OUTSIDE the root. The executor refuses AT EFFECT
// TIME (typed refusal naming the parent) and nothing lands outside the root.
#[cfg(unix)]
#[test]
fn link_escape_refuses_at_effect_time() {
    let p = TempDir::new("linkescape");
    let outside = TempDir::new("linkescape-outside");
    // OUTSIDE SENTINEL: if any byte escapes, this changes.
    std::fs::write(outside.0.join("sentinel.txt"), b"untouched").unwrap();

    // Plan-time world: sub is a real directory.
    std::fs::create_dir_all(p.0.join("sub")).unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::Link {
            path: "sub/link.txt".into(),
            target: "../elsewhere".into(),
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };

    // THE SWAP, between planning and effect.
    std::fs::remove_dir_all(p.0.join("sub")).unwrap();
    std::os::unix::fs::symlink(&outside.0, p.0.join("sub")).unwrap();

    let auth = authority(&p.0);
    let control = p.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    // Confirm AFTER the swap: the receipt binds the CURRENT measured
    // consequence, so the only thing under test is the effect-time escape
    // guard, not consent staleness.
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let err = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap_err();

    // TYPED refusal, naming the swapped parent (R-G4-1: the handle refuses
    // a non-directory component rather than following the link).
    assert_eq!(err.code, "fs/type-mismatch", "got {:?}", err.message);
    assert!(
        err.message.contains("sub"),
        "refusal must name the path: {}",
        err.message
    );

    // NOTHING written outside: the sentinel is still alone out there.
    let mut names: Vec<String> = std::fs::read_dir(&outside.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["sentinel.txt".to_string()]);
}

/// DELETE SIDE: the same swap aimed at the
/// unlink pass. The plan deletes "sub/doomed.txt" — a REAL file under a
/// REAL directory at plan time; before execution P/sub becomes a symlink
/// to a directory OUTSIDE the root. The resolver refuses to follow the
/// swapped ancestor (R-G4-1: CannotTell beats classification — the handle
/// will not reveal where the link lands), execution errs, and the outside
/// sentinel is untouched.
#[cfg(unix)]
#[test]
fn link_escape_delete_side_refuses_at_effect_time() {
    use checkpoint_reconcile::resolve::resolve_for_unlink;

    let p = TempDir::new("linkescape-del");
    let outside = TempDir::new("linkescape-del-outside");
    // OUTSIDE SENTINEL: if any byte escapes, this changes.
    std::fs::write(outside.0.join("sentinel.txt"), b"untouched").unwrap();

    // Plan-time world: sub/doomed.txt is a real file under a real dir.
    std::fs::create_dir_all(p.0.join("sub")).unwrap();
    std::fs::write(p.0.join("sub").join("doomed.txt"), b"doomed").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["sub/doomed.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };

    // THE SWAP, between planning and effect.
    std::fs::remove_dir_all(p.0.join("sub")).unwrap();
    std::os::unix::fs::symlink(&outside.0, p.0.join("sub")).unwrap();

    let auth = authority(&p.0);
    let control = p.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    // Confirm AFTER the swap (same reasoning as the write-side rung).
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let err = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap_err();

    // The typed CANNOT-TELL passthrough: a symlinked ancestor means the
    // target may live OUTSIDE the root and the owned handle refuses to
    // guess where it lands (resolve_for_unlink's raw typed error).
    assert_eq!(err.code, "fs/type-mismatch", "got {:?}", err.message);
    assert!(
        err.message.contains("sub"),
        "refusal must name the swapped ancestor: {}",
        err.message
    );
    // And directly: the resolution never classifies as deletable.
    match resolve_for_unlink(&auth, "sub/doomed.txt", None, &[]) {
        checkpoint_reconcile::resolve::UnlinkResolution::CannotTell { error } => {
            assert_eq!(error.code, "fs/type-mismatch");
        }
        other => panic!("expected CannotTell, got {other:?}"),
    }

    // NOTHING was touched outside the root.
    let mut names: Vec<String> = std::fs::read_dir(&outside.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["sentinel.txt".to_string()]);
}

/// DELETE SIDE, THE ORDINARY LINK ROW (the remaining
/// rung): a symlink whose TARGET lives OUTSIDE the root is deleted AS A
/// LINK — the name goes, the outside target keeps its bytes byte-exact.
/// This is the non-adversarial twin of the swap probes above: links are
/// ordinary delete rows, never followed.
#[cfg(unix)]
#[test]
fn doomed_link_unlinked_as_link_target_survives() {
    let p = TempDir::new("doomlink");
    let outside = TempDir::new("doomlink-outside");
    let target_bytes = b"OUTSIDE-TARGET-BYTES";
    std::fs::write(outside.0.join("target.txt"), target_bytes).unwrap();
    std::os::unix::fs::symlink(outside.0.join("target.txt"), p.0.join("doomed-link")).unwrap();

    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["doomed-link".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&p.0);
    let control = p.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    // The MEASUREMENT already sees it as a link row (the renderer says so).
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap();

    // The LINK was deleted...
    assert_eq!(outcome.deleted, vec!["doomed-link".to_string()]);
    assert!(std::fs::symlink_metadata(p.0.join("doomed-link")).is_err());
    // ...and the OUTSIDE TARGET SURVIVES byte-exact.
    assert_eq!(
        std::fs::read(outside.0.join("target.txt")).unwrap(),
        target_bytes
    );
}

/// CONTAINMENT BATTERY for the delete pass's remaining shapes:
///   (a) `..` TRAVERSAL: a planned delete of "../evil" can never reach the
///       filesystem — path admission or the delete resolver refuses it
///       before any unlink;
///   (b) ABSENT PARENT: "ghost/f.txt" resolves as Gone (the parent chain
///       is absent, so the entry provably is too) and is SKIPPED, no error;
///   (c) SHARED-PREFIX TRAP: deleting "doomed.txt" must not touch
///       "doomed.txt.bak" — prefix sharing is not subtree deletion.
#[test]
fn containment_battery_dotdot_absent_prefix() {
    // ---- (a) ../evil refuses before unlink ----
    let a = TempDir::new("contain-dotdot");
    write_file(&a.0.join("precious.txt"), b"stay");
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["../evil".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&a.0);
    let control = a.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    // APFS checks the path shape during consent measurement. The other
    // backends reach the same refusal through the delete resolver.
    let err = confirm_plan(&auth, &plan, None, THRESHOLDS, true)
        .and_then(|token| {
            execute_restore::<FakeRescue>(
                &auth,
                &plan,
                &FixtureControl::new(&control).args(false),
                Some(&token),
                Some(&FakeRescue),
                None,
                None,
                THRESHOLDS,
            )
        })
        .unwrap_err();
    let expected = if auth.apfs_names().is_some() {
        "fs/apfs-name-unwritable"
    } else {
        "fs/path-invalid"
    };
    assert_eq!(
        err.code, expected,
        "the ..-shaped delete path must refuse before any syscall: {:?}",
        err.message
    );
    assert_eq!(std::fs::read(a.0.join("precious.txt")).unwrap(), b"stay");

    // ---- (b) absent parent is Gone, skipped without error ----
    let b = TempDir::new("contain-ghost");
    write_file(&b.0.join("real.txt"), b"here");
    let plan_b = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["ghost/f.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth_b = authority(&b.0);
    let control_b = b.0.join("control");
    std::fs::create_dir_all(&control_b).unwrap();
    let token_b = confirm_plan(&auth_b, &plan_b, None, THRESHOLDS, true).unwrap();
    let outcome_b = execute_restore::<FakeRescue>(
        &auth_b,
        &plan_b,
        &FixtureControl::new(&control_b).args(false),
        Some(&token_b),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap();
    assert!(outcome_b.deleted.is_empty());
    assert_eq!(outcome_b.skipped, vec!["ghost/f.txt".to_string()]);
    assert_eq!(std::fs::read(b.0.join("real.txt")).unwrap(), b"here");

    // ---- (c) shared-prefix trap: doomed.txt.bak survives doomed.txt ----
    let c = TempDir::new("contain-prefix");
    write_file(&c.0.join("doomed.txt"), b"die");
    write_file(&c.0.join("doomed.txt.bak"), b"survive-me");
    let plan_c = RestorePlan {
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
    let auth_c = authority(&c.0);
    let control_c = c.0.join("control");
    std::fs::create_dir_all(&control_c).unwrap();
    let token_c = confirm_plan(&auth_c, &plan_c, None, THRESHOLDS, true).unwrap();
    let outcome_c = execute_restore::<FakeRescue>(
        &auth_c,
        &plan_c,
        &FixtureControl::new(&control_c).args(false),
        Some(&token_c),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap();
    assert_eq!(outcome_c.deleted, vec!["doomed.txt".to_string()]);
    assert!(!c.0.join("doomed.txt").exists());
    assert_eq!(
        std::fs::read(c.0.join("doomed.txt.bak")).unwrap(),
        b"survive-me",
        "prefix sharing must never widen the delete"
    );
}

// ---------------------------------------------------------------------------
// CRASH RESUMABILITY — documentation-by-reference. Crash
// resumability of the materializer is proven by KILLING real processes at
// every declared phase seam: crates/checkpoint-verbs/tests/
// crash_seams_restore.rs (seven seams, RUNTIME-REGISTERED coverage law).
// Here we pin only that the seam register this crate's executor fires is
// populated — cheap, honest, and impossible to satisfy vacuously while the
// kill suite asserts its executed proofs equal the register
// (checkpoint_store::seam::RESTORE_CRASH_POINTS).
#[test]
fn crash_resumable_evidence_lives_in_the_kill_suite() {
    assert!(
        checkpoint_store::seam::RESTORE_CRASH_POINTS.len() >= 7,
        "restore phase seams must be registered; see \
         crates/checkpoint-verbs/tests/crash_seams_restore.rs for the \
         kill-suite proofs"
    );
}

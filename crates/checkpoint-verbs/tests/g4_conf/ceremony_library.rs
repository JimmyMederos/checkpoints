use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use checkpoint_format::{ContentHash, JsonObject, JsonValue, RecordId};
use checkpoint_restore::announce::{CapturedPaths, ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_restore::rescue::{RescueRef, RescueSink};
use checkpoint_restore::LiveTreeAuthority;

use super::common::{
    capture_files, current_name, epoch_ms, name_head, open_store, read_head, rescue_heads,
    seed_tree, set_current, write_file, FileRow, StoreFixture, TempDir,
};
use super::support::{args, authority, files_payload, put_blob, sha, FakeRescue, THRESHOLDS};

// ---------------------------------------------------------------------------
// restore-ceremony.mjs — consent-bound plans (GATE4-INTERFACES.md pin 6):
// typed confirmation is REQUIRED, goes STALE when the measured consequence
// moves, and an unusual delete set demands the explicit second
// confirmation.
//
// SCOPE HONESTY (renamed from ceremony_requires_typed_consent): these are
// LIBRARY-level rungs only. The real-binary ceremony rung — a human-facing
// process actually prompted for consent — awaits Gate-5 CLI wiring and does
// NOT exist yet; the board carries restore-ceremony.mjs as rust-partial
// for exactly this reason.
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
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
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
    };
    let auth2 = authority(&t2.0);
    let control2 = t2.0.join("control");
    std::fs::create_dir_all(&control2).unwrap();
    let token = confirm_plan(&auth2, &plan2, None, THRESHOLDS, true).unwrap();
    std::fs::write(t2.0.join("doomed.txt"), b"AFTER-consent-different-length").unwrap();
    let err = execute_restore::<FakeRescue>(
        &auth2,
        &plan2,
        &args(&control2),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/stale-confirmation");
    assert!(t2.0.join("doomed.txt").exists());

    // (c) UNUSUAL delete set: deleting a path NO checkpoint ever captured
    // escalates; the ceremony refuses without the explicit second
    // confirmation and admits it with one.
    let t3 = TempDir::new("ceremony-unusual");
    std::fs::write(t3.0.join("never-captured.txt"), b"only-copy").unwrap();
    let plan3 = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["never-captured.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth3 = authority(&t3.0);
    let enumerated = CapturedPaths::Enumerated(std::collections::BTreeSet::new());
    let declined = confirm_plan(&auth3, &plan3, Some(&enumerated), THRESHOLDS, false).unwrap_err();
    assert_eq!(declined.code, "restore/unusual-delete-set");
    assert!(t3.0.join("never-captured.txt").exists());
    let admitted = confirm_plan(&auth3, &plan3, Some(&enumerated), THRESHOLDS, true);
    assert!(admitted.is_ok(), "accept_unusual=true mints the receipt");
}

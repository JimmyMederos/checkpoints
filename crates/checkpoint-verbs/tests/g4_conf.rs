//! G4-CONF evidence lane (GATE4-INTERFACES.md Wave 4): the restore torture
//! probes, each proven by a test NAMED after the probe it stands for.
//! Disposable roots only; every destructive run goes through the public
//! consent ceremony (`confirm_plan` -> `ConsentToken`); typed refusal codes
//! are asserted EXACTLY.
//!
//! This lane lives in checkpoint-verbs because the PLANNER-level refusals
//! are callable here: checkpoint-verbs depends on reconcile + restore +
//! store, so `checkpoint_verbs::plan::build_restore_plan` and
//! `checkpoint_reconcile::plan_reconcile` are both in reach — the planner
//! halves of wrong-root and case-collision no longer have to be
//! documented-by-reference from a crate that cannot call them.
//!
//! Probe mapping (rust-campaign/board/fragments/test-tree.json ids):
//!   restore-wrong-root.mjs        -> planner rungs (root-mismatch, absent
//!                                    root_id, matching control) +
//!                                    wrong_root_refuses_and_override_announces
//!   restore-link-escape.mjs       -> link_escape_refuses_at_effect_time
//!                                    (write side) +
//!                                    link_escape_delete_side_... (delete side)
//!   restore-crash-resumable.mjs   -> crash_resumable_evidence_lives_in_the_kill_suite
//!   restore-case-collision.mjs    -> case_collision_planner_rungs + the
//!                                    case-sensitive executor half
//!   restore-rescue-rule.mjs       -> rescue_rule_no_sink_no_deletion +
//!                                    rescue_rule_real_bytes_... (REAL
//!                                    store-backed rescue bytes, proven
//!                                    independently recoverable)
//!   restore-ceremony.mjs      -> ceremony_library_rungs_and_missing_cli +
//!                                    ceremony_real_binary_rungs (the
//!                                    user-visible rungs reproduced
//!                                    OUT-OF-PROCESS below)
//!   restore-ignore-set-drift.mjs -> ignore_drift_executor_half_...,
//!                                    capture_ignores_across_live_changes
//!                                    and missing_ignore_metadata_refuses
//!
//! Platform lanes runnable on Linux today: hardlink restore, restore over
//! an open write handle, unreadable-path delete passthrough, and protected-
//! boundary delete (the latter is portable and unguarded).
//!
//! Oracle semantics: packages/checkpoint-engine/src/files-lane.mjs +
//! files-restore.mjs (manifest authority, resolve-before-touch, rescue
//! rule, measured-consequence ceremony).
//!
//! RUNNER SHAPE (Cargo.toml compiles this file TWICE): the standard
//! `g4_conf` libtest lane runs every `#[test]` rung; the `g4_conf_runner`
//! compilation (`harness = false`, like crash_seams_restore.rs) is a
//! mini-runner whose `main` self-spawns ITSELF as the out-of-process
//! ceremony child (`--ceremony-probe`) and otherwise drives
//! ceremony_real_binary_rungs end-to-end. The TS probe's "user typed yes at
//! a prompt" rung is reproduced by a REAL SECOND PROCESS running the same
//! consent ceremony the future CLI will drive; there is no CLI binary yet,
//! so the mapping is: CLI `checkpoint load <name> --root <dir> [--yes]`
//! <=> here `load_save_file(publisher, now, name, Some(root), ..., yes)`
//! invoked in a process the test did not share memory with.
//!
//! In the runner compilation every `#[test]` fn is stripped (rustc only
//! keeps them under cfg(test)), which is why the runner drives the probe
//! bodies directly; the blanket allow below keeps that compilation
//! warning-clean for code only the stripped lane uses.

// This file compiles TWICE from one source (see Cargo.toml): the libtest
// lane keeps every #[test] fn, while the runner compilation (`harness =
// false`) strips them — cargo still passes --cfg test there, so the
// helpers/imports only the stripped rungs call would trip its -D warnings
// gate. A scoped cfg_attr cannot tell the two compilations apart, so this
// lane carries the same blanket allow common/mod.rs already carries.
#![allow(dead_code, unused_imports)]

mod common;

use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use checkpoint_format::{ContentHash, JsonObject, JsonValue, RecordId};

use checkpoint_restore::announce::{CapturedPaths, ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_restore::rescue::{RescueRef, RescueSink};
use checkpoint_restore::LiveTreeAuthority;

use common::*;

const THRESHOLDS: checkpoint_restore::announce::DeleteThresholds = DEFAULT_DELETE_THRESHOLDS;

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

struct FakeRescue;
impl RescueSink for FakeRescue {
    fn capture(&self, _root: &Path) -> Result<RescueRef, checkpoint_format::CheckpointError> {
        Ok(RescueRef {
            ref_: "g4-conf-rescue@cafe".to_string(),
            head: Some("g4-conf-rescue".to_string()),
        })
    }
}

fn args(control: &Path) -> ExecuteArgs {
    ExecuteArgs {
        control_dir: control.to_path_buf(),
        resume: false,
        dry_run: false,
    }
}

/// Store CAS blob by layout shape (objects/<hh>/<hash>) — read back through
/// the REAL BlobReader the executor consumes.
fn put_blob(store: &Path, bytes: &[u8]) -> String {
    let hash = sha(bytes);
    let shard = checkpoint_format::layout(store)
        .objects_dir
        .join(&hash[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&hash), bytes).unwrap();
    hash
}

/// A saved record's FILES-lane payload, read back through the store's own
/// read model (same doors `checkpoint_verbs::plan` reads through).
fn files_payload(fixture: &StoreFixture, record_id: &str) -> JsonValue {
    use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
    let reader = checkpoint_history::store::StoreReader::new(&fixture.store_root);
    let resolved = reader.resolve(Some(record_id)).unwrap();
    let id = RecordId::new(&resolved.id).unwrap();
    let record = reader.records.read(&id).unwrap();
    read_manifest(
        &reader.blobs,
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .unwrap()
}

// ---------------------------------------------------------------------------
// restore-wrong-root.mjs — §2a law 2. THREE planner rungs through the REAL
// bridge (`checkpoint_verbs::plan::build_restore_plan`, which plans THROUGH
// `checkpoint_reconcile::plan_reconcile`), then the executor half.
// ---------------------------------------------------------------------------

/// Rung (a): payload root_id captured from directory A, target B,
/// accept_different_root=false -> typed `files/root-mismatch`.
#[test]
fn wrong_root_planner_refuses_files_root_mismatch() {
    let base = TempDir::new("wr-planner");
    let dir_a = base.0.join("captured-a");
    seed_tree(&dir_a, &[FileRow::File("kept.txt", b"captured-tree")]);
    let store = open_store(&base.0);
    let record = capture_files(&store, &dir_a);
    let payload = files_payload(&store, &record);
    assert!(
        payload.as_object().and_then(|o| o.get("root_id")).is_some(),
        "fixture sanity: a real capture carries its root id"
    );

    // Directory B: a DIFFERENT live directory with a different identity.
    let dir_b = base.0.join("target-b");
    seed_tree(&dir_b, &[FileRow::File("kept.txt", b"already-in-b")]);
    let auth_b = authority(&dir_b);

    let err = checkpoint_verbs::plan::build_restore_plan(
        &store.publisher,
        &payload,
        &dir_b,
        &auth_b,
        None,
        Vec::new(),
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(err.code, "files/root-mismatch", "got {}", err.message);
}

/// Rung (b): payload WITHOUT root_id + target given -> still plans. No cwd
/// fallback invents an expected identity; planning succeeds precisely
/// because the CALLER named the target root by opening the authority over
/// it — and the plan echoes that named target back.
#[test]
fn payload_without_root_id_plans_against_the_callers_named_target() {
    let base = TempDir::new("wr-noroot");
    let dir_a = base.0.join("captured-a");
    seed_tree(&dir_a, &[FileRow::File("kept.txt", b"captured-tree")]);
    let store = open_store(&base.0);
    let record = capture_files(&store, &dir_a);
    let mut payload = files_payload(&store, &record);
    // Strip root_id, preserving every other field's order.
    let stripped = {
        let obj = payload.as_object().unwrap();
        let mut rebuilt = JsonObject::new();
        for (key, value) in obj.iter() {
            if key != "root_id" {
                rebuilt.set(key, value.clone());
            }
        }
        JsonValue::Object(rebuilt)
    };
    payload = stripped;

    let dir_b = base.0.join("target-b");
    seed_tree(&dir_b, &[FileRow::File("kept.txt", b"already-in-b")]);
    let auth_b = authority(&dir_b);

    let planned = checkpoint_verbs::plan::build_restore_plan(
        &store.publisher,
        &payload,
        &dir_b,
        &auth_b,
        None,
        Vec::new(),
        None,
        false,
    )
    .unwrap();
    // THE NAMED TARGET IS ECHOED, lexically resolved.
    assert_eq!(
        planned.target_root,
        checkpoint_capture::walk::lexical_resolve(&dir_b)
    );
    assert!(planned.files_root_id.is_none());
    assert!(planned.plan.root_override.is_none());
    assert_eq!(
        planned
            .plan
            .entries
            .iter()
            .map(|e| e.path())
            .collect::<Vec<_>>(),
        vec!["kept.txt"]
    );
}

/// Rung (c): CORRECT-ROOT CONTROL — matching roots plan Ok, no override.
#[test]
fn correct_root_control_plans_ok() {
    let base = TempDir::new("wr-control");
    let dir_a = base.0.join("captured-a");
    seed_tree(
        &dir_a,
        &[
            FileRow::File("kept.txt", b"captured-tree"),
            FileRow::File("sub/b.txt", b"beta"),
        ],
    );
    let store = open_store(&base.0);
    let record = capture_files(&store, &dir_a);
    let payload = files_payload(&store, &record);

    // The SAME directory, unchanged since capture.
    let auth_a = authority(&dir_a);
    let planned = checkpoint_verbs::plan::build_restore_plan(
        &store.publisher,
        &payload,
        &dir_a,
        &auth_a,
        None,
        Vec::new(),
        None,
        false,
    )
    .unwrap();
    assert!(planned.plan.root_override.is_none());
    assert!(planned.plan.delete_paths.is_empty());
    assert_eq!(
        planned.files_root_id.as_deref(),
        payload
            .as_object()
            .and_then(|o| o.get("root_id"))
            .and_then(JsonValue::as_str)
    );
}

/// EXECUTOR HALF: WITH accept_different_root consent recorded in the plan
/// as typed evidence, a real destructive run into the foreign directory
/// announces the override on the outcome announcement (and renders the
/// loudest line) — the operator sees exactly what was set aside.
#[test]
fn wrong_root_refuses_and_override_announces() {
    // Directory A: the directory the checkpoint was captured for.
    let a = TempDir::new("wrongroot-captured");
    std::fs::write(a.0.join("payload.txt"), b"captured-tree").unwrap();
    // Directory B: the DIFFERENT live directory the restore targets.
    let b = TempDir::new("wrongroot-live");
    let stable = b"already-correct-in-b";
    std::fs::write(b.0.join("kept.txt"), stable).unwrap();

    let plan = RestorePlan {
        source_tip: None,
        root_override: Some(checkpoint_restore::execute::RootOverrideEvidence {
            expected_root_id: format!("captured-for-{}", a.0.display()),
            actual_root_id: format!("live-target-{}", b.0.display()),
        }),
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "kept.txt".into(),
            digest: sha(stable),
            size: stable.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&b.0);
    let control = b.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    // Zero deletes: the assessment has nothing to escalate; the override
    // fact alone is what this run proves.
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap();

    let ro = outcome
        .announcement
        .root_override
        .as_ref()
        .expect("override announced on the real run");
    assert_eq!(
        ro.expected_root_id,
        plan.root_override.as_ref().unwrap().expected_root_id
    );
    assert_eq!(
        ro.actual_root_id,
        plan.root_override.as_ref().unwrap().actual_root_id
    );
    assert!(outcome
        .lines
        .iter()
        .any(|l| l.contains("!! DIFFERENT ROOT")));
    // The run was otherwise ordinary: the verified file survived untouched.
    assert_eq!(outcome.verified, vec!["kept.txt".to_string()]);
}

// ---------------------------------------------------------------------------
// restore-link-escape.mjs — §2a law 3 (TOCTOU). Two sides.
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
        &args(&control),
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

/// DELETE SIDE (adversarial-review correction): the same swap aimed at the
/// unlink pass. The plan deletes "sub/doomed.txt" — a REAL file under a
/// REAL directory at plan time; before execution P/sub becomes a symlink
/// to a directory OUTSIDE the root. The resolver refuses to follow the
/// swapped ancestor (R-G4-1: CannotTell beats classification — the handle
/// will not reveal where the link lands), execution errs, and the outside
/// sentinel is untouched.
#[cfg(unix)]
#[test]
fn link_escape_delete_side_refuses_at_effect_time() {
    use checkpoint_restore::resolve::resolve_for_unlink;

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
        &args(&control),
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
        checkpoint_restore::resolve::UnlinkResolution::CannotTell { error } => {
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

/// DELETE SIDE, THE ORDINARY LINK ROW (restore-link-escape.mjs remaining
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
    };
    let auth = authority(&p.0);
    let control = p.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    // The MEASUREMENT already sees it as a link row (the renderer says so).
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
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
///       filesystem — the C5 gate refuses the shape (`fs/path-invalid`)
///       through resolve-before-touch at effect time, before any unlink;
///   (b) ABSENT PARENT: "ghost/f.txt" resolves as Gone (the parent chain
///       is absent, so the entry provably is too) and is SKIPPED, no error;
///   (c) SHARED-PREFIX TRAP: deleting "doomed.txt" must not touch
///       "doomed.txt.bak" — prefix sharing is not subtree deletion.
#[test]
fn containment_battery_dotdot_absent_prefix() {
    // ---- (a) ../evil refuses at effect time, outside-root family ----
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
    };
    let auth = authority(&a.0);
    let control = a.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    // accept_unusual=true: the ONLY thing under test is the effect-time
    // traversal refusal, not the cannot-assess escalation (which fires
    // first, separately pinned by the ceremony rungs).
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let err = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(
        err.code, "fs/path-invalid",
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
    };
    let auth_b = authority(&b.0);
    let control_b = b.0.join("control");
    std::fs::create_dir_all(&control_b).unwrap();
    let token_b = confirm_plan(&auth_b, &plan_b, None, THRESHOLDS, true).unwrap();
    let outcome_b = execute_restore::<FakeRescue>(
        &auth_b,
        &plan_b,
        &args(&control_b),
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
    };
    let auth_c = authority(&c.0);
    let control_c = c.0.join("control");
    std::fs::create_dir_all(&control_c).unwrap();
    let token_c = confirm_plan(&auth_c, &plan_c, None, THRESHOLDS, true).unwrap();
    let outcome_c = execute_restore::<FakeRescue>(
        &auth_c,
        &plan_c,
        &args(&control_c),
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
// restore-crash-resumable.mjs — documentation-by-reference. Crash
// resumability of the materializer is proven by KILLING real processes at
// every declared phase seam: crates/checkpoint-restore/tests/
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
         crates/checkpoint-restore/tests/crash_seams_restore.rs for the \
         kill-suite proofs"
    );
}

// ---------------------------------------------------------------------------
// restore-case-collision.mjs — §2a law 5. PLANNER RUNGS called DIRECTLY
// (`checkpoint_reconcile::plan_reconcile`; this crate's dependency edge
// allows it), then the case-sensitive executor half.
// ---------------------------------------------------------------------------

/// A minimal files payload holding the given entry paths — entries that
/// fold together on a case-insensitive destination.
fn collision_payload(paths: &[&str]) -> JsonValue {
    let entry = |path: &str| {
        JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(path)),
            ("kind", JsonValue::from("file")),
            (
                "hash",
                JsonValue::from("00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"),
            ),
            ("size", JsonValue::Int(3)),
        ]))
    };
    JsonValue::Object(JsonObject::from([
        (
            "ignore",
            JsonValue::Object(JsonObject::from([("patterns", JsonValue::Array(vec![]))])),
        ),
        (
            "entries",
            JsonValue::Array(paths.iter().map(|p| entry(p)).collect()),
        ),
    ]))
}

/// Rung (a): under a case-INSENSITIVE policy the pure planner refuses with
/// typed `files/case-collision` BEFORE any per-entry planning, and the
/// detail NAMES the folded group — parsed as JSON and asserted EXACTLY.
///
/// Detail shape (read back from checkpoint-reconcile plan.rs, the actual
/// emitted shape): `detail` is `{collisions: [{folded, paths}]}` — one
/// object per adjacent folded pair, `paths` holding exactly the two
/// colliding manifest names. (The shorthand `detail["paths"]` corresponds
/// to `detail["collisions"][0]["paths"]`; asserted against the shape the
/// planner really emits.)
#[test]
fn case_collision_planner_refuses_and_names_the_folded_group() {
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_reconcile::plan::plan_reconcile;
    use checkpoint_reconcile::policy::ReconcilePolicy;

    let manifest =
        TreeManifest::from_payload(&collision_payload(&["Flag.txt", "flag.txt"])).unwrap();
    // Minimal observation: nothing on the dest side can change the folded
    // collision verdict, which fires before per-entry planning.
    let observation = checkpoint_reconcile::manifest::TreeObservation::empty();
    let policy = ReconcilePolicy {
        case_insensitive: true,
        ..ReconcilePolicy::default()
    };
    let err = plan_reconcile(&manifest, &observation, &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision", "got {}", err.message);

    // EXACT GROUP: one collision row, paths EXACTLY the two folded names.
    let collisions = err
        .detail
        .get("collisions")
        .and_then(|c| c.as_array())
        .unwrap_or_else(|| panic!("detail carries no collisions array: {:?}", err.detail));
    assert_eq!(collisions.len(), 1, "exactly one group: {collisions:?}");
    let group = collisions[0].as_object().expect("group is an object");
    let named: Vec<&str> = group
        .get("paths")
        .and_then(|p| p.as_array())
        .expect("group names its paths")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(named, vec!["Flag.txt".to_string(), "flag.txt".to_string()]);
}

/// Rung (a2), second fixture: FOUR paths folding into TWO groups — the
/// detail must name BOTH groups, each with its full pair.
#[test]
fn case_collision_two_groups_both_named_with_all_four_paths() {
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_reconcile::plan::plan_reconcile;
    use checkpoint_reconcile::policy::ReconcilePolicy;

    let manifest =
        TreeManifest::from_payload(&collision_payload(&["A.txt", "a.txt", "B.txt", "b.txt"]))
            .unwrap();
    let observation = checkpoint_reconcile::manifest::TreeObservation::empty();
    let policy = ReconcilePolicy {
        case_insensitive: true,
        ..ReconcilePolicy::default()
    };
    let err = plan_reconcile(&manifest, &observation, &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision", "got {}", err.message);
    let collisions = err
        .detail
        .get("collisions")
        .and_then(|c| c.as_array())
        .unwrap_or_else(|| panic!("detail carries no collisions array: {:?}", err.detail));
    // BOTH groups present; the planner sorts by folded name, so a-group
    // then b-group, each listing BOTH of its members.
    let groups: Vec<(String, Vec<String>)> = collisions
        .iter()
        .map(|g| {
            let o = g.as_object().expect("group is an object");
            (
                o.get("folded")
                    .and_then(|f| f.as_str())
                    .unwrap_or_default()
                    .to_string(),
                o.get("paths")
                    .and_then(|p| p.as_array())
                    .expect("group names its paths")
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect::<Vec<String>>(),
            )
        })
        .collect();
    assert_eq!(
        groups,
        vec![
            (
                "a.txt".to_string(),
                vec!["A.txt".to_string(), "a.txt".to_string()]
            ),
            (
                "b.txt".to_string(),
                vec!["B.txt".to_string(), "b.txt".to_string()]
            ),
        ],
        "both folded groups must be named with all four paths"
    );
}

/// Rung (b) — CONTROL: the SAME manifest under the case-SENSITIVE policy
/// plans OK and keeps BOTH entries distinct (two create effects).
#[test]
fn case_collision_control_plans_ok_keeping_both_distinct() {
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_reconcile::plan::{plan_reconcile, Effect};
    use checkpoint_reconcile::policy::ReconcilePolicy;

    let manifest =
        TreeManifest::from_payload(&collision_payload(&["Flag.txt", "flag.txt"])).unwrap();
    let observation = checkpoint_reconcile::manifest::TreeObservation::empty();
    let policy = ReconcilePolicy {
        case_insensitive: false,
        ..ReconcilePolicy::default()
    };
    let rp = plan_reconcile(&manifest, &observation, &policy).unwrap();
    let mut created: Vec<String> = rp
        .effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::CreateFile { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    created.sort();
    assert_eq!(
        created,
        vec!["Flag.txt".to_string(), "flag.txt".to_string()]
    );
}

/// EXECUTOR HALF: on THIS (case-sensitive) platform two entries differing
/// only in case are TWO DISTINCT FILES, each restored BYTE-CORRECT against
/// ITS OWN digest, through the real executor and the real CAS reader.
#[test]
fn case_collision_stays_distinct_on_case_sensitive_platforms() {
    let upper = b"FLAG UPPER BYTES";
    let lower = b"flag lower bytes";
    // A real store holding both blobs; the executor reads content ONLY
    // through BlobReader.
    let store = TempDir::new("casecoll-store");
    let upper_hash = put_blob(&store.0, upper);
    let lower_hash = put_blob(&store.0, lower);

    let p = TempDir::new("casecoll");
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![
            ManifestEntry::File {
                path: "Flag.txt".into(),
                digest: upper_hash.clone(),
                size: upper.len() as u64,
                mode: None,
            },
            ManifestEntry::File {
                path: "flag.txt".into(),
                digest: lower_hash.clone(),
                size: lower.len() as u64,
                mode: None,
            },
        ],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&p.0);
    let control = p.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.0));
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        Some(&blobs),
        None,
        THRESHOLDS,
    )
    .unwrap();

    // BOTH landed, as WRITES (creates), not folded into one another.
    let mut written = outcome.written.clone();
    written.sort();
    assert_eq!(
        written,
        vec!["Flag.txt".to_string(), "flag.txt".to_string()]
    );
    // Byte-correct PER NAME: each file carries its OWN entry's bytes.
    assert_eq!(std::fs::read(p.0.join("Flag.txt")).unwrap(), upper);
    assert_eq!(std::fs::read(p.0.join("flag.txt")).unwrap(), lower);
}

// ---------------------------------------------------------------------------
// restore-rescue-rule.mjs — THE RESCUE RULE (§2a law 1).
//
// Rung (a): no sink, no deletion — refusal BEFORE any effect.
#[test]
fn rescue_rule_no_sink_no_deletion() {
    let t = TempDir::new("rescuerule");
    std::fs::write(t.0.join("doomed.txt"), b"still-here").unwrap();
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
        None, // NO rescue sink — the only door refuses
        None,
        None,
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/no-rescue");
    assert!(t.0.join("doomed.txt").exists(), "refusal touched nothing");
}

/// Rung (b) — REAL BYTES (adversarial-review correction): the rescue is a
/// REAL store-backed capture. After the destructive run, the pre-conf
/// rescue HEAD exists, ITS record's files manifest carries doomed.txt, and
/// the CAS blob behind it holds the EXACT pre-delete bytes. Then the probe
/// proves INDEPENDENT recoverability: the rescue head is loadable back
/// into a FRESH directory without any knowledge of this test's fixtures.
#[test]
fn rescue_rule_real_bytes_captured_and_independently_recoverable() {
    let base = TempDir::new("rescue-real");
    let project = base.0.join("project");
    write_file(&project.join("doomed.txt"), b"DOOMED-BYTES");
    write_file(&project.join("keeper.txt"), b"KEEPER-BYTES");
    let store = open_store(&base.0);
    // A current tip so the rescue can fork off it (main never moves).
    let tip = capture_files(&store, &project);
    name_head(&store, "main", &tip);
    set_current(&store, "main");

    // Plan: delete doomed.txt; rewrite keeper.txt to its checkpoint bytes
    // (the live copy has drifted, so the write pass exercises BlobReader).
    write_file(&project.join("keeper.txt"), b"DRIFTED-AFTER-CAPTURE");
    let keeper_bytes = b"KEEPER-BYTES";
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["doomed.txt".into()],
        entries: vec![ManifestEntry::File {
            path: "keeper.txt".into(),
            digest: sha(keeper_bytes),
            size: keeper_bytes.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&project);
    // Control lives OUTSIDE the project root so the rescue manifest holds
    // exactly the captured tree.
    let control = base.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    let rescue = checkpoint_restore::rescue::StoreRescue {
        store_root: store.store_root.clone(),
        basis: "conf".to_string(),
        floor_paths: vec![],
        ignore: None,
    };
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.store_root));
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let outcome = execute_restore::<checkpoint_restore::rescue::StoreRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&rescue),
        Some(&blobs),
        None,
        THRESHOLDS,
    )
    .unwrap();

    // The destructive effects landed...
    assert_eq!(outcome.deleted, vec!["doomed.txt".to_string()]);
    assert!(!project.join("doomed.txt").exists());
    assert_eq!(
        std::fs::read(project.join("keeper.txt")).unwrap(),
        keeper_bytes
    );

    // ...AND THE RESCUE HOLDS THE REAL PRE-DELETE BYTES: a discoverable
    // pre-conf-* head whose own record's files manifest names doomed.txt
    // with a CAS-readable blob of the exact bytes.
    let heads = rescue_heads(&store, "conf");
    assert!(!heads.is_empty(), "a pre-conf rescue head must exist");
    let head_name = &heads[0];
    let head = read_head(&store, head_name);
    let record_id = head_checkpoint_id(&head);
    let payload = files_payload(&store, &record_id);
    let entries = payload
        .as_object()
        .and_then(|o| o.get("entries"))
        .and_then(JsonValue::as_array)
        .unwrap();
    let doomed_entry = entries
        .iter()
        .find(|e| {
            e.as_object()
                .and_then(|o| o.get("path"))
                .and_then(JsonValue::as_str)
                == Some("doomed.txt")
        })
        .unwrap_or_else(|| panic!("rescue manifest lost doomed.txt: {entries:?}"));
    let doomed_hash = doomed_entry
        .as_object()
        .and_then(|o| o.get("hash"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let rescued_bytes =
        checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.store_root))
            .read_bytes(&ContentHash::new(&doomed_hash).unwrap())
            .unwrap();
    assert_eq!(rescued_bytes, b"DOOMED-BYTES");

    // INDEPENDENT RECOVERABILITY: name the rescue head back and load it
    // into a FRESH directory — doomed.txt comes back byte-exact.
    let fresh = TempDir::new("rescue-fresh");
    checkpoint_verbs::load::load_save_file(
        &store.publisher,
        epoch_ms,
        head_name,
        Some(&fresh.0),
        None,
        true, // yes
        true, // confirm_unusual
        true, // accept_different_root: the fresh dir is not the captured root
        false,
        THRESHOLDS,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(fresh.0.join("doomed.txt")).unwrap(),
        b"DOOMED-BYTES"
    );
}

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

// ---------------------------------------------------------------------------
// restore-ignore-set-drift.mjs — §2a law 1, split into its honest halves.
//
// (a) EXECUTOR HALF: the executor is MANIFEST-authoritative. A
// `.secodeignore` appearing in the TARGET tree after capture grants
// NOTHING; a manifest-deleted file is deleted. The machine's current ignore
// set is never consulted (files-lane.mjs:887 "ignore-set-from-machine").
#[test]
fn ignore_drift_executor_half_manifest_is_authoritative() {
    let t = TempDir::new("ignoredrift");
    std::fs::write(t.0.join("a.txt"), b"kept").unwrap();
    std::fs::write(t.0.join("extra.txt"), b"doomed-by-the-manifest").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        // Hand-built plan: entries=[] and extra.txt in the delete set —
        // exactly what a whole-root capture without extra.txt yields.
        delete_paths: vec!["extra.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let enumerated =
        CapturedPaths::Enumerated(["extra.txt"].iter().map(|s| s.to_string()).collect());
    let token = confirm_plan(&auth, &plan, Some(&enumerated), THRESHOLDS, true).unwrap();

    // THE DRIFT: an ignore file appears in the target AFTER the plan was
    // built. It must not spare the doomed file.
    std::fs::write(t.0.join(".secodeignore"), b"extra.txt\n").unwrap();

    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        None,
        Some(&enumerated),
        THRESHOLDS,
    )
    .unwrap();
    assert_eq!(outcome.deleted, vec!["extra.txt".to_string()]);
    assert!(
        !t.0.join("extra.txt").exists(),
        "drift did not grant authority"
    );
    assert_eq!(std::fs::read(t.0.join("a.txt")).unwrap(), b"kept");
}

/// (b) CAPTURE-TIME AUTHORITY, mechanically: the IgnoreSet the rescue
/// consumes IS checkpoint_capture's own public type — a compile-time proof
/// that rescue-time ignore handling cannot drift away from the capture
/// machinery that defines it. The BEHAVIORAL capture-time ignore suite is
/// `capture_ignores_across_live_changes` below.
#[test]
fn ignore_capture_authority_is_checkpoint_captures_own_type() {
    let ignore = checkpoint_capture::IgnoreSet::explicit(
        Some(".secodeignore".to_string()),
        vec!["node_modules".to_string(), "*.pem".to_string()],
    );
    // Type-checks ONLY because StoreRescue.ignore is
    // checkpoint_capture::ignore::IgnoreSet — the same authority capture
    // itself walks with.
    let rescue = checkpoint_restore::rescue::StoreRescue {
        store_root: std::env::temp_dir().join("ckpt-g4conf-ignore-proof-unused"),
        basis: "conf".to_string(),
        floor_paths: vec![],
        ignore: Some(ignore),
    };
    drop(rescue); // never executed; type-level proof only
}

/// The manifest entry paths of a files payload, read back through the
/// store's read model.
fn manifest_paths(payload: &JsonValue) -> Vec<String> {
    payload
        .as_object()
        .and_then(|o| o.get("entries"))
        .and_then(JsonValue::as_array)
        .unwrap_or_else(|| panic!("files payload carries no entries array"))
        .iter()
        .filter_map(|e| {
            e.as_object()
                .and_then(|o| o.get("path"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .collect()
}

/// (c) CAPTURE-TIME IGNORE SUITE (restore-ignore-set-drift.mjs, the half
/// that watches the CAPTURE side of the drift): the ignore set is read
/// LIVE at each capture — changing `.secodeignore` between captures
/// changes what the manifest holds — while RESTORE stays bound to the
/// ignore set captured WITH the checkpoint.
///
/// Rungs:
///   1. capture with `.secodeignore` naming secret.txt -> manifest LACKS it;
///   2. rewrite the ignore file EMPTY, capture again -> manifest now HAS it
///      (a live ignore change is honored at capture time, never frozen);
///   3. THE DRIFT LAW (the TS probe's claim verbatim): restoring the FIRST
///      checkpoint over the tree that now contains secret.txt must NEVER
///      delete it — absence-because-ignored and absence-because-deleted
///      are different facts, and the ignore set captured WITH the manifest
///      is part of the checkpoint. The planner lists no delete row for it,
///      and the executor (through the public load verb) leaves it standing
///      byte-exact. (A looser live ignore set cannot turn "never had an
///      opinion" into "delete it" — test/probes/restore-ignore-set-drift.mjs.)
#[test]
fn capture_ignores_across_live_changes() {
    let base = TempDir::new("ignoredrift-capture");
    let project = base.0.join("project");
    seed_tree(
        &project,
        &[
            FileRow::File("a.txt", b"kept"),
            FileRow::File("secret.txt", b"hush"),
        ],
    );
    write_file(
        &project.join(".secodeignore"),
        b"secret.txt
",
    );
    let store = open_store(&base.0);

    // RUNG 1: capture honors the live ignore file — secret.txt excluded.
    let first = capture_files(&store, &project);
    let first_paths = manifest_paths(&files_payload(&store, &first));
    assert!(
        !first_paths.iter().any(|p| p == "secret.txt"),
        "first capture must LACK the ignored file: {first_paths:?}"
    );
    assert!(first_paths.iter().any(|p| p == "a.txt"));

    // RUNG 2: THE LIVE DRIFT — the ignore file rewritten empty; the NEXT
    // capture sees secret.txt. Nothing about the ignore set is frozen.
    write_file(&project.join(".secodeignore"), b"");
    let second = capture_files(&store, &project);
    let second_paths = manifest_paths(&files_payload(&store, &second));
    assert!(
        second_paths.iter().any(|p| p == "secret.txt"),
        "capture must honor the LIVE ignore change: {second_paths:?}"
    );

    // Heads for the restore rung: current stands on the SECOND state.
    name_head(&store, "first", &first);
    name_head(&store, "second", &second);
    set_current(&store, "second");

    // RUNG 3a: the PLANNER never lists secret.txt as a delete when
    // restoring the FIRST checkpoint — its captured ignore set protects
    // the path no matter what the machine's ignore file says today.
    let payload = files_payload(&store, &first);
    let auth = authority(&project);
    let planned = checkpoint_verbs::plan::build_restore_plan(
        &store.publisher,
        &payload,
        &project,
        &auth,
        None,
        Vec::new(),
        None,
        false,
    )
    .unwrap();
    assert!(
        !planned.plan.delete_paths.iter().any(|p| p == "secret.txt"),
        "a capture-time-ignored path must never be planned for deletion: {:?}",
        planned.plan.delete_paths
    );

    // RUNG 3b: EXECUTOR HALF through the PUBLIC load verb — nothing is
    // deleted, secret.txt survives byte-exact, and the rescue minted
    // before the write pass exists as a discoverable pre-load-* head.
    let outcome = checkpoint_verbs::load::load_save_file(
        &store.publisher,
        epoch_ms,
        "first",
        Some(&project),
        None,
        true,  // yes
        true,  // confirm_unusual
        false, // accept_different_root
        false, // dry_run
        THRESHOLDS,
    )
    .unwrap();
    assert!(
        outcome.deleted.is_empty(),
        "nothing may be deleted under a loosened live ignore set: {:?}",
        outcome.deleted
    );
    assert_eq!(
        std::fs::read(project.join("secret.txt")).unwrap(),
        b"hush",
        "secret.txt must survive the restore"
    );
    assert!(!rescue_heads(&store, "load").is_empty());
}

/// (d) MISSING IGNORE METADATA REFUSES (restore-ignore-set-drift.mjs): a
/// files-lane payload WITHOUT the ignore key is a manifest whose authority
/// nobody can state — the lane codec refuses it with the EXACT typed code
/// rather than silently widening to "no opinion".
#[test]
fn missing_ignore_metadata_refuses() {
    // Hand-built files-lane payload shape: entries present, `ignore` absent.
    let payload = JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from("a.txt")),
            ("kind", JsonValue::from("file")),
            (
                "hash",
                JsonValue::from("00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"),
            ),
            ("size", JsonValue::Int(5)),
        ]))]),
    )]));
    let err = checkpoint_history::lanes::decode_lane_payload("files", Some(payload)).unwrap_err();
    assert_eq!(err.code_string(), "files/no-ignore-set", "got {err}");
    // And it is the TYPED refusal, not an OS passthrough.
    assert!(matches!(err, checkpoint_history::Error::Checkpoint(_)));
}

// ---------------------------------------------------------------------------
// PLATFORM LANES (Linux-runnable now; guarded #[cfg(unix)] where the
// probe depends on POSIX semantics).
// ---------------------------------------------------------------------------

/// HARDLINK RESTORE: the manifest entry's target currently exists as a
/// HARDLINK to another path. The staged rename replaces THE LINK — the
/// other name keeps the OLD bytes, untouched.
#[cfg(unix)]
#[test]
fn hardlink_restore_replaces_only_the_named_link() {
    let t = TempDir::new("hardlink");
    std::fs::write(t.0.join("shared.txt"), b"ORIGINAL-BYTES").unwrap();
    std::fs::hard_link(t.0.join("shared.txt"), t.0.join("target.txt")).unwrap();
    let fresh = b"FRESH-BYTES-FROM-THE-CHECKPOINT";
    let store = TempDir::new("hardlink-store");
    let digest = put_blob(&store.0, fresh);

    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "target.txt".into(),
            digest,
            size: fresh.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.0));
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        Some(&blobs),
        None,
        THRESHOLDS,
    )
    .unwrap();
    assert_eq!(outcome.written, vec!["target.txt".to_string()]);
    // The named link carries NEW bytes...
    assert_eq!(std::fs::read(t.0.join("target.txt")).unwrap(), fresh);
    // ...and the OTHER hardlink keeps the OLD inode's bytes, untouched.
    assert_eq!(
        std::fs::read(t.0.join("shared.txt")).unwrap(),
        b"ORIGINAL-BYTES"
    );
}

/// LOCKED-FILE RESTORE: the target held open for WRITE in-process. The
/// staged rename does not care — restore succeeds; the disk reads NEW
/// bytes while the retained open handle still reads the OLD inode (the
/// atomicity law, observed from both sides).
#[cfg(unix)]
#[test]
fn locked_file_restore_succeeds_over_an_open_write_handle() {
    let t = TempDir::new("lockedfile");
    std::fs::write(t.0.join("target.txt"), b"ORIGINAL-BYTES").unwrap();
    let mut handle = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(t.0.join("target.txt"))
        .unwrap();

    let fresh = b"REPLACED-BYTES-FROM-THE-CHECKPOINT";
    let store = TempDir::new("lockedfile-store");
    let digest = put_blob(&store.0, fresh);
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "target.txt".into(),
            digest,
            size: fresh.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.0));
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        Some(&blobs),
        None,
        THRESHOLDS,
    )
    .unwrap();
    assert_eq!(outcome.written, vec!["target.txt".to_string()]);

    // NEW bytes on disk...
    assert_eq!(std::fs::read(t.0.join("target.txt")).unwrap(), fresh);
    // ...while the OPEN HANDLE seek-reads the OLD inode it pinned.
    handle.seek(SeekFrom::Start(0)).unwrap();
    let mut old = Vec::new();
    handle.read_to_end(&mut old).unwrap();
    assert_eq!(old, b"ORIGINAL-BYTES");
}

/// Effective uid via /proc/self/status (std-only); u32::MAX treated as
/// "not root" (the safe direction: never skip coverage silently).
fn euid() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(field) = rest.split_whitespace().nth(1) {
                    if let Ok(euid) = field.parse() {
                        return euid;
                    }
                }
            }
        }
    }
    u32::MAX
}

/// UNREADABLE-PATH DELETE: the doomed file sits inside a directory made
/// non-traversable AFTER consent. resolve_for_unlink cannot look THROUGH
/// it, and CannotTell propagates the RAW typed error — the executor errs,
/// the file still exists, and permissions are restored for cleanup.
/// (The 0o000 lands on the containing directory because lstat of the file
/// itself needs no read permission — chmod-ing only the file would still
/// unlink cleanly, which would prove nothing.)
#[cfg(unix)]
#[test]
fn unreadable_path_delete_refuses_and_preserves() {
    use std::os::unix::fs::PermissionsExt;

    if euid() == 0 {
        // chmod-based denial is a no-op for root — FAIL LOUDLY rather than
        // let root CI claim a rung it never executed (a silent skip would
        // report this lane green while proving nothing).
        panic!("unreadable-path evidence cannot execute as root; run the suite as a non-root user");
    }
    let t = TempDir::new("unreadable");
    std::fs::create_dir_all(t.0.join("sub")).unwrap();
    std::fs::write(t.0.join("sub").join("doomed.txt"), b"survives").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["sub/doomed.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    // THE LOCK: sub becomes untraversable BEFORE the ceremony, so the
    // receipt binds the exact (already-unmeasurable) consequence — the
    // cannot-tell row is part of what accept_unusual=true confirms.
    let sub = t.0.join("sub");
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let result = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    );
    // RESTORE PERMISSIONS FIRST — cleanup must be able to remove the tree.
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let err = result.unwrap_err();
    // The raw typed error passes through UNCHANGED (no re-wrap): the io
    // error's errno spelling IS the code.
    assert_eq!(err.code, "EACCES", "got {:?}", err.message);
    assert!(
        err.message.contains("doomed.txt"),
        "refusal must name what could not be measured: {}",
        err.message
    );
    // NOTHING was deleted.
    assert_eq!(
        std::fs::read(t.0.join("sub").join("doomed.txt")).unwrap(),
        b"survives"
    );
}

/// PROTECTED-BOUNDARY DELETE: a delete list hitting a `.git/config`-style
/// path INSIDE the root refuses with `restore/boundary-escape` and the
/// file stays intact. (Portable: boundary classification is by NAME, so
/// no unix guard is needed.)
#[test]
fn protected_boundary_delete_refuses_inside_root() {
    let t = TempDir::new("boundary");
    std::fs::create_dir_all(t.0.join(".git")).unwrap();
    std::fs::write(t.0.join(".git").join("config"), b"[core]").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![".git/config".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let err = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/boundary-escape", "got {:?}", err.message);
    // FILE INTACT.
    assert_eq!(
        std::fs::read(t.0.join(".git").join("config")).unwrap(),
        b"[core]"
    );
}

// ---------------------------------------------------------------------------
// ENGINE BOUNDARY: THE ROOT IS NEVER INVENTED (Wave-4 correction). Neither
// composition verb falls back to the process cwd when a root is omitted —
// both refuse with their own typed code. A silent cwd fallback would make
// "where am I?" decide which tree gets destroyed.
//
// FUTURE CLI WIRING (documented, not yet executable): when the Gate-5 CLI
// binary exists, its arg-wiring test belongs HERE too — `checkpoint load
// <name>` with no --root must surface THIS refusal to the user rather than
// defaulting to cwd. The library law below pins everything the CLI can
// inherit; only the argv->Option<&Path> plumbing remains.
#[test]
fn engine_boundary_omitted_root_refuses() {
    // load: a real store whose head carries a files lane; root=None.
    let base = TempDir::new("noroot-load");
    let project = base.0.join("project");
    seed_tree(&project, &[FileRow::File("a.txt", b"alpha")]);
    let store = open_store(&base.0);
    let record = capture_files(&store, &project);
    name_head(&store, "main", &record);
    set_current(&store, "main");

    let err = checkpoint_verbs::load::load_save_file(
        &store.publisher,
        epoch_ms,
        "main",
        None, // <- NO root: never invented from cwd
        None,
        true,  // yes
        true,  // confirm_unusual
        false, // accept_different_root
        false, // dry_run
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "load/no-root", "got {}", err.message);

    // take: same law, its own vocabulary.
    let err = checkpoint_verbs::take::take_files(
        &store.publisher,
        "main",
        None, // <- NO root
        &["a.txt"],
        true,  // yes
        true,  // confirm_unusual
        false, // accept_different_root
        false, // dry_run
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "take/no-root", "got {}", err.message);
}

// ---------------------------------------------------------------------------
// restore-ceremony.mjs — THE REAL-BINARY RUNGS. The TS probe's evidence is
// USER-VISIBLE behavior in a process the harness does not share memory
// with: the measured consequence printed by a dry run, the refusal
// sentence when no yes was given, and the rescue line plus pointer move
// after a consented run. There is no CLI binary yet, so this lane maps
// those rungs onto OUT-OF-PROCESS invocations of the same public verb the
// CLI will call (`checkpoint load <name> --root <dir> [--yes]` <=>
// `load_save_file(publisher, now, name, Some(root), ..., yes)`): the test
// spawns the runner compilation of ITSELF (`--ceremony-probe <store_root>
// <project_root> <phase>`) and asserts on the child's STDOUT.

/// The drift file's bytes: the measured delete count/bytes on the dry-run
/// announcement are computed from THIS file on disk.
const DRIFT_BYTES: &[u8] = b"doomed-drift\n";

struct CeremonyWorld {
    base: TempDir,
    store: StoreFixture,
    project: std::path::PathBuf,
}

/// Snapshot-then-diverge: head "main" holds the snapshot; the SAME tree is
/// then diverged (a.txt edited + drift.txt added) and captured as "later";
/// current stands on "later". Loading "main" therefore has one real delete
/// (drift.txt) and one overwrite (a.txt), and the pointer genuinely moves
/// back from "later" to "main".
fn ceremony_world() -> CeremonyWorld {
    let base = TempDir::new("ceremony-real");
    let project = base.0.join("project");
    seed_tree(
        &project,
        &[
            FileRow::File("a.txt", b"ALPHA\n"),
            FileRow::File("kept.txt", b"kept\n"),
        ],
    );
    let store = open_store(&base.0);
    let main_record = capture_files(&store, &project);
    name_head(&store, "main", &main_record);
    set_current(&store, "main");
    // Diverge, then capture the diverged state on its own head.
    write_file(&project.join("a.txt"), b"CHANGED\n");
    write_file(&project.join("drift.txt"), DRIFT_BYTES);
    let later_record = capture_files(&store, &project);
    name_head(&store, "later", &later_record);
    set_current(&store, "later");
    CeremonyWorld {
        base,
        store,
        project,
    }
}

/// Rescue-head names over an ALREADY-OPEN publisher (the child process
/// re-opens the parent's disposable store, so the common fixture's open
/// door is not usable here).
fn rescue_head_names(publisher: &checkpoint_store::Publisher, basis: &str) -> Vec<String> {
    use checkpoint_history::heads::HeadStoreReader;
    let reader = HeadStoreReader::new(
        &publisher.paths().heads_dir,
        &publisher.paths().current_file,
    );
    reader
        .list()
        .unwrap()
        .into_iter()
        .filter_map(|h| match h.as_object().and_then(|o| o.get("name")) {
            Some(JsonValue::Str(n)) if n.starts_with(&format!("pre-{basis}-")) => Some(n.clone()),
            _ => None,
        })
        .collect()
}

/// The child half of the ceremony probe: runs ONE phase of the real
/// ceremony against the fixture world the parent built, printing the same
/// user-visible lines the TS probe asserts on. Exit code 0 = rung held.
fn ceremony_child(store_root_str: &str, project_str: &str, phase: &str) -> i32 {
    let store_root = Path::new(store_root_str);
    let project = Path::new(project_str);
    let publisher = match checkpoint_store::Publisher::open(store_root) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("child cannot open store: {} ({})", e.code, e.message);
            return 2;
        }
    };

    match phase {
        "dry" => {
            let outcome = match checkpoint_verbs::load::load_save_file(
                &publisher,
                epoch_ms,
                "main",
                Some(project),
                None,
                false, // yes: a dry run needs no consent...
                true,  // confirm_unusual
                false,
                true, // dry_run
                THRESHOLDS,
            ) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("dry run refused unexpectedly: {} ({})", e.code, e.message);
                    return 3;
                }
            };
            assert!(outcome.dry_run);
            // MEASURED CONSEQUENCE: the lines carry the measured delete
            // count and byte total (render_announcement output).
            assert!(
                outcome
                    .lines
                    .iter()
                    .any(|l| l.contains("DELETE") && l.contains("1 file(s)")),
                "dry lines must carry the measured count: {:?}",
                outcome.lines
            );
            assert!(
                outcome
                    .lines
                    .iter()
                    .any(|l| l.contains(&format!("{} bytes", DRIFT_BYTES.len()))),
                "dry lines must carry the measured bytes: {:?}",
                outcome.lines
            );
            for line in &outcome.lines {
                println!("{line}");
            }
            // THE TREE IS UNCHANGED and NO RESCUE HEAD was minted.
            assert_eq!(std::fs::read(project.join("a.txt")).unwrap(), b"CHANGED\n");
            assert!(project.join("drift.txt").exists());
            assert!(
                rescue_head_names(&publisher, "load").is_empty(),
                "a dry run must mint no rescue head"
            );
        }
        "refuse" => {
            let err = match checkpoint_verbs::load::load_save_file(
                &publisher,
                epoch_ms,
                "main",
                Some(project),
                None,
                false, // yes=false -> the ceremony refuses
                true,
                false,
                false,
                THRESHOLDS,
            ) {
                Ok(_) => {
                    eprintln!("destructive load ran WITHOUT yes");
                    return 3;
                }
                Err(e) => e,
            };
            assert_eq!(err.code, "ceremony/confirmation-required");
            assert!(
                err.message.contains("RESTORES YOUR FILES"),
                "the refusal sentence must be the loud one: {}",
                err.message
            );
            println!("REFUSAL: {}", err.message);
            // Nothing happened.
            assert_eq!(std::fs::read(project.join("a.txt")).unwrap(), b"CHANGED\n");
            assert!(project.join("drift.txt").exists());
            assert!(rescue_head_names(&publisher, "load").is_empty());
        }
        "exec" => {
            // THE POINTER IS OBSERVED THROUGH THE STORE, in-process: where
            // current stands before and after the consented load.
            use checkpoint_history::heads::HeadStoreReader;
            let pointer = || {
                let reader = HeadStoreReader::new(
                    &publisher.paths().heads_dir,
                    &publisher.paths().current_file,
                );
                match reader.current().unwrap() {
                    checkpoint_history::heads::CurrentHead::Name(v) => {
                        v.as_str().map(str::to_string)
                    }
                    _ => None,
                }
            };
            let before = pointer().unwrap_or_default();
            let outcome = match checkpoint_verbs::load::load_save_file(
                &publisher,
                epoch_ms,
                "main",
                Some(project),
                None,
                true, // yes=true -> the rung goes through
                true,
                false,
                false,
                THRESHOLDS,
            ) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("consented load refused: {} ({})", e.code, e.message);
                    return 3;
                }
            };
            for line in &outcome.lines {
                println!("{line}");
            }
            println!("PREVIOUS {before}");
            println!("CURRENT {}", pointer().unwrap_or_default());
            // FILES FIRST, THEN POINTER: the tree is back at the snapshot
            // and the drift file is gone...
            assert_eq!(outcome.deleted, vec!["drift.txt".to_string()]);
            assert_eq!(std::fs::read(project.join("a.txt")).unwrap(), b"ALPHA\n");
            assert!(!project.join("drift.txt").exists());
            // ...and only THEN is current the loaded save file's head.
            assert_eq!(outcome.current.as_deref(), Some("main"));
        }
        other => {
            eprintln!("unknown ceremony probe phase: {other}");
            return 2;
        }
    }
    0
}

/// Locate the harness=false runner compilation of THIS SAME FILE. It shares
/// the deps directory with every test binary; the name is stable up to
/// cargo's hash suffix, so pick the newest match. The child MUST be the
/// runner build: only its `main` understands `--ceremony-probe` (a libtest
/// binary would refuse the unknown flag).
fn runner_exe() -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe
        .parent()
        .expect("current_exe has a parent")
        .to_path_buf();
    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    for entry in std::fs::read_dir(&dir).expect("deps dir readable") {
        let p = entry.expect("deps entry").path();
        if !p.is_file() {
            continue;
        }
        let name_ok = p
            .file_stem()
            .map(|n| n.to_string_lossy().starts_with("g4_conf_runner-"))
            .unwrap_or(false);
        let ext_ok = matches!(
            p.extension().map(|e| e.to_string_lossy()).as_deref(),
            None | Some("exe")
        );
        if !(name_ok && ext_ok) {
            continue;
        }
        let mtime = p.metadata().expect("runner metadata").modified().unwrap();
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, p));
        }
    }
    best.expect("g4_conf_runner binary not found next to this test")
        .1
}

// The libtest lane runs the identical parent probe through this shim (the
// runner compilation strips it and calls the body from main directly).
#[cfg(test)]
#[test]
fn ceremony_real_binary_rungs() {
    ceremony_real_binary_rungs_probe();
}

/// The parent half: builds the fixture world, then drives the REAL
/// out-of-process rungs in order, asserting on the child's stdout.
fn ceremony_real_binary_rungs_probe() {
    use std::process::Command;

    let w = ceremony_world();
    let exe = runner_exe();
    let run_phase = |phase: &str| {
        let out = Command::new(&exe)
            .args([
                "--ceremony-probe",
                w.store.store_root.to_str().unwrap(),
                w.project.to_str().unwrap(),
                phase,
            ])
            .output()
            .expect("spawn ceremony probe child");
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };

    // RUNG dry: another PROCESS prints the measured consequence.
    let (ok, text) = run_phase("dry");
    assert!(ok, "dry-phase child failed:\n{text}");
    assert!(
        text.contains("1 file(s)") && text.contains("DELETE"),
        "stdout must carry the measured delete count:\n{text}"
    );
    assert!(
        text.contains(&format!("{} bytes", DRIFT_BYTES.len())),
        "stdout must carry the measured byte total:\n{text}"
    );

    // RUNG refuse: without yes, the loud sentence comes out of a real
    // process and nothing was touched (child asserted that internally).
    let (ok, text) = run_phase("refuse");
    assert!(ok, "refuse-phase child failed:\n{text}");
    assert!(
        text.contains("RESTORES YOUR FILES"),
        "stdout must carry the refusal sentence:\n{text}"
    );

    // RUNG exec: yes mints the rescue BEFORE writing and moves the pointer.
    let before = current_name(&w.store);
    let (ok, text) = run_phase("exec");
    assert!(ok, "exec-phase child failed:\n{text}");
    assert!(
        text.contains("rescued the pre-load tree as checkpoint pre-load-"),
        "stdout must carry the rescue line:\n{text}"
    );
    assert!(text.contains("PREVIOUS later"), "\n{text}");
    // AND THE MAIN HEAD MOVED: current left "later" onto the loaded head.
    assert_eq!(before.as_deref(), Some("later"));
    assert_eq!(current_name(&w.store).as_deref(), Some("main"));
}

// ---------------------------------------------------------------------------
// THE MINI-RUNNER (the `g4_conf_runner` compilation, `harness = false`,
// modeled on crash_seams_restore.rs): main dispatches the out-of-process
// ceremony child, and with no probe args drives the parent rung itself.
pub fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 5 && args[1] == "--ceremony-probe" {
        std::process::exit(ceremony_child(&args[2], &args[3], &args[4]));
    }
    ceremony_real_binary_rungs_probe();
    println!("ok - ceremony_real_binary_rungs");
}

#[test]
fn leaving_clause_names_the_previous_head_regression() {
    // REGRESSION GUARD (found by the ceremony probe): CurrentHead::Name
    // carries the bare name value; misreading it silently dropped
    // LoadOutcome.previous and degraded the leaving clause.
    let base = TempDir::new("leaving");
    let project = base.0.join("project");
    seed_tree(&project, &[FileRow::File("a.txt", b"alpha\n")]);
    let store = open_store(&base.0);
    let record = capture_files(&store, &project);
    name_head(&store, "main", &record);
    name_head(&store, "PREVIOUS", &record);
    set_current(&store, "PREVIOUS");
    std::fs::write(project.join(".secodeignore"), "").unwrap();
    let out = checkpoint_verbs::load::load_save_file(
        &store.publisher,
        epoch_ms,
        "main",
        Some(&project),
        None,
        false,
        true,
        false,
        true, // dry run: pointer not yet moved
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_or_else(|e| panic!("dry load refused: {} {}", e.code, e.message));
    assert!(
        out.lines[0].contains("you are leaving"),
        "leaving clause lost: {:?}",
        out.lines[0]
    );
    assert!(out.lines[0].contains("PREVIOUS"));
}

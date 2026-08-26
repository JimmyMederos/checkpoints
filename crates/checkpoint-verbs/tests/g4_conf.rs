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
//!   restore-ceremony.mjs          -> ceremony_library_rungs_and_missing_cli
//!                                    (the real-binary rung awaits Gate-5
//!                                    CLI wiring)
//!   restore-ignore-set-drift.mjs  -> ignore_drift_executor_half_... plus a
//!                                    compile-time capture-authority proof;
//!                                    the capture-time ignore SUITE is
//!                                    future work (board says rust-partial)
//!
//! Platform lanes runnable on Linux today: hardlink restore, restore over
//! an open write handle, unreadable-path delete passthrough, and protected-
//! boundary delete (the latter is portable and unguarded).
//!
//! Oracle semantics: packages/checkpoint-engine/src/files-lane.mjs +
//! files-restore.mjs (manifest authority, resolve-before-touch, rescue
//! rule, measured-consequence ceremony).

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

/// A minimal files payload holding Flag.txt and flag.txt — two entries
/// that fold together on a case-insensitive destination.
fn collision_payload() -> JsonValue {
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
            JsonValue::Array(vec![entry("Flag.txt"), entry("flag.txt")]),
        ),
    ]))
}

/// Rung (a): under a case-INSENSITIVE policy the pure planner refuses with
/// typed `files/case-collision` BEFORE any per-entry planning, and the
/// detail NAMES the folded group.
#[test]
fn case_collision_planner_refuses_and_names_the_folded_group() {
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_reconcile::plan::plan_reconcile;
    use checkpoint_reconcile::policy::ReconcilePolicy;

    let manifest = TreeManifest::from_payload(&collision_payload()).unwrap();
    // Minimal observation: nothing on the dest side can change the folded
    // collision verdict, which fires before per-entry planning.
    let observation = checkpoint_reconcile::manifest::TreeObservation::empty();
    let policy = ReconcilePolicy {
        case_insensitive: true,
        ..ReconcilePolicy::default()
    };
    let err = plan_reconcile(&manifest, &observation, &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision", "got {}", err.message);
    let detail = format!("{:?}", err.detail.get("collisions"));
    assert!(
        detail.contains("flag.txt"),
        "detail must name the folded group: {detail}"
    );
}

/// Rung (b) — CONTROL: the SAME manifest under the case-SENSITIVE policy
/// plans OK and keeps BOTH entries distinct (two create effects).
#[test]
fn case_collision_control_plans_ok_keeping_both_distinct() {
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_reconcile::plan::{plan_reconcile, Effect};
    use checkpoint_reconcile::policy::ReconcilePolicy;

    let manifest = TreeManifest::from_payload(&collision_payload()).unwrap();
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

/// (b) CAPTURE-TIME AUTHORITY, mechanically (partial scope, renamed):
/// the IgnoreSet the rescue consumes IS checkpoint_capture's own public
/// type — a compile-time proof that rescue-time ignore handling cannot
/// drift away from the capture machinery that defines it. The full
/// capture-time ignore SUITE (behavioral drift evidence across capture
/// and restore) remains future work; the board says rust-partial.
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
        // chmod-based denial is a no-op for root — skip loudly.
        eprintln!("skipped: running as root, chmod denial unenforceable");
        return;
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

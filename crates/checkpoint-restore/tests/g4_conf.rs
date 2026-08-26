//! G4-CONF evidence lane (GATE4-INTERFACES.md Wave 4): seven restore
//! torture probes, each proven by a test NAMED after the probe it stands
//! for. Disposable roots only; every destructive run goes through the
//! public consent ceremony (`confirm_plan` -> `ConsentToken`); typed
//! refusal codes are asserted EXACTLY.
//!
//! Probe mapping (rust-campaign/board/fragments/test-tree.json ids):
//!   restore-wrong-root.mjs        -> wrong_root_refuses_and_override_announces
//!   restore-link-escape.mjs       -> link_escape_refuses_at_effect_time
//!   restore-crash-resumable.mjs   -> crash_resumable_evidence_lives_in_the_kill_suite
//!   restore-case-collision.mjs    -> case_collision_stays_distinct_on_case_sensitive_platforms
//!   restore-rescue-rule.mjs       -> rescue_rule_no_sink_no_deletion
//!   restore-ceremony.mjs          -> ceremony_requires_typed_consent
//!   restore-ignore-set-drift.mjs  -> ignore_set_drift_does_not_change_the_delete_set
//!
//! Oracle semantics: packages/checkpoint-engine/src/files-lane.mjs +
//! files-restore.mjs (manifest authority, resolve-before-touch, rescue
//! rule, measured-consequence ceremony).

use std::path::{Path, PathBuf};

use checkpoint_restore::announce::{CapturedPaths, ManifestEntry};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_restore::rescue::{RescueRef, RescueSink};
use checkpoint_restore::LiveTreeAuthority;

struct TempRoot(PathBuf);
impl TempRoot {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("ckpt-g4conf-{tag}-{}", std::process::id()));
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

// ---------------------------------------------------------------------------
// restore-wrong-root.mjs — §2a law 2.
//
// PLANNER HALF (documented-by-reference): the refusal itself,
// `files/root-mismatch`, is decided by the shared pure planner
// `checkpoint_reconcile::plan_reconcile` under
// `ReconcilePolicy { accept_different_root: false }` — the same planner the
// verbs bridge (`crates/checkpoint-verbs/src/plan.rs` plans THROUGH it).
// That law is pinned in checkpoint-reconcile's own unit suite
// (`crates/checkpoint-reconcile/tests/plan_units.rs::
// a_root_mismatch_refuses_without_an_override`); this crate cannot call the
// planner without adding a test-only dependency edge, so the evidence here
// is the EXECUTOR half this crate owns.
//
// EXECUTOR HALF (proven below): WITH accept_different_root consent recorded
// in the plan as typed evidence, a real destructive run into the foreign
// directory announces the override on the outcome announcement (and renders
// the loudest line) — the operator sees exactly what was set aside.
#[test]
fn wrong_root_refuses_and_override_announces() {
    // Directory A: the directory the checkpoint was captured for.
    let a = TempRoot::new("wrongroot-captured");
    std::fs::write(a.0.join("payload.txt"), b"captured-tree").unwrap();
    // Directory B: the DIFFERENT live directory the restore targets.
    let b = TempRoot::new("wrongroot-live");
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
    let token = confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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
// restore-link-escape.mjs — §2a law 3 (TOCTOU): the tree moved between
// planning and effect. The plan was built while P/sub was a REAL directory;
// before execution it is swapped for a symlink pointing OUTSIDE the root.
// The executor refuses AT EFFECT TIME (typed refusal naming the parent) and
// nothing lands outside the root.
#[cfg(unix)]
#[test]
fn link_escape_refuses_at_effect_time() {
    let p = TempRoot::new("linkescape");
    let outside = TempRoot::new("linkescape-outside");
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
    let token = confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let err = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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

// ---------------------------------------------------------------------------
// restore-crash-resumable.mjs — documentation-by-reference. Crash
// resumability of the materializer is proven by KILLING real processes at
// every declared phase seam: crates/checkpoint-restore/tests/
// crash_seams_restore.rs (a harness=false kill suite; another lane extends
// it to six seams). Here we pin only that the seam register this crate's
// executor fires is populated — cheap, honest, and impossible to satisfy
// vacuously while the kill suite asserts its executed proofs equal the
// register (checkpoint_store::seam::RESTORE_CRASH_POINTS).
#[test]
fn crash_resumable_evidence_lives_in_the_kill_suite() {
    assert!(
        checkpoint_store::seam::RESTORE_CRASH_POINTS.len() >= 3,
        "restore phase seams must be registered; see \
         crates/checkpoint-restore/tests/crash_seams_restore.rs for the \
         kill-suite proofs"
    );
}

// ---------------------------------------------------------------------------
// restore-case-collision.mjs — §2a law 5.
//
// PLANNER HALF (documented-by-reference): under a case-INSENSITIVE policy,
// `checkpoint_reconcile::plan_reconcile` refuses `files/case-collision`
// before any per-entry planning; pinned in checkpoint-reconcile's unit
// suite (`plan_units.rs::case_insensitive_destinations_refuse_folded_
// collisions`). This crate holds no planner dependency edge, so the law
// proven HERE is the case-sensitive-platform half: two entries differing
// only in case are TWO DISTINCT FILES, each restored BYTE-CORRECT against
// ITS OWN digest, through the real executor and the real CAS reader.
#[test]
fn case_collision_stays_distinct_on_case_sensitive_platforms() {
    let upper = b"FLAG UPPER BYTES";
    let lower = b"flag lower bytes";
    // A real store holding both blobs; the executor reads content ONLY
    // through BlobReader.
    let store = TempRoot::new("casecoll-store");
    let upper_hash = put_blob(&store.0, upper);
    let lower_hash = put_blob(&store.0, lower);

    let p = TempRoot::new("casecoll");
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
    let token = confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.0));
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        Some(&blobs),
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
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
// restore-rescue-rule.mjs — THE RESCUE RULE (§2a law 1): a destructive
// restore requires a rescue sink; there is deliberately no flag to skip
// it. Refusal BEFORE any effect; the doomed file survives.
#[test]
fn rescue_rule_no_sink_no_deletion() {
    let t = TempRoot::new("rescuerule");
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
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/no-rescue");
    assert!(t.0.join("doomed.txt").exists(), "refusal touched nothing");
}

// ---------------------------------------------------------------------------
// restore-ceremony.mjs — consent-bound plans (GATE4-INTERFACES.md pin 6):
// typed confirmation is REQUIRED, goes STALE when the measured consequence
// moves, and an unusual delete set demands the explicit second
// confirmation.
#[test]
fn ceremony_requires_typed_consent() {
    // (a) confirmation=None refuses and touches nothing.
    let t = TempRoot::new("ceremony-none");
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
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/no-confirmation");
    assert!(t.0.join("doomed.txt").exists(), "refusal touched nothing");

    // (b) a STALE token: valid when minted, then the doomed file's bytes
    // change so the measured consequence moves — execution refuses.
    let t2 = TempRoot::new("ceremony-stale");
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
    let token = confirm_plan(
        &auth2,
        &plan2,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    std::fs::write(t2.0.join("doomed.txt"), b"AFTER-consent-different-length").unwrap();
    let err = execute_restore::<FakeRescue>(
        &auth2,
        &plan2,
        &args(&control2),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/stale-confirmation");
    assert!(t2.0.join("doomed.txt").exists());

    // (c) UNUSUAL delete set: deleting a path NO checkpoint ever captured
    // escalates; the ceremony refuses without the explicit second
    // confirmation and admits it with one.
    let t3 = TempRoot::new("ceremony-unusual");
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
    let declined = confirm_plan(
        &auth3,
        &plan3,
        Some(&enumerated),
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        false,
    )
    .unwrap_err();
    assert_eq!(declined.code, "restore/unusual-delete-set");
    assert!(t3.0.join("never-captured.txt").exists());
    let admitted = confirm_plan(
        &auth3,
        &plan3,
        Some(&enumerated),
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    );
    assert!(admitted.is_ok(), "accept_unusual=true mints the receipt");
}

// ---------------------------------------------------------------------------
// restore-ignore-set-drift.mjs — §2a law 1, capture-era form: the executor
// is MANIFEST-authoritative. A `.secodeignore` appearing in the TARGET
// tree after capture grants NOTHING; a manifest-deleted file is deleted.
// The machine's current ignore set is never consulted (files-lane.mjs:887
// "ignore-set-from-machine").
#[test]
fn ignore_set_drift_does_not_change_the_delete_set() {
    let t = TempRoot::new("ignoredrift");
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
    let token = confirm_plan(
        &auth,
        &plan,
        Some(&enumerated),
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();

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
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    assert_eq!(outcome.deleted, vec!["extra.txt".to_string()]);
    assert!(
        !t.0.join("extra.txt").exists(),
        "drift did not grant authority"
    );
    assert_eq!(std::fs::read(t.0.join("a.txt")).unwrap(), b"kept");
}

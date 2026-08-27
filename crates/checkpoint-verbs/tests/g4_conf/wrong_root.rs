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

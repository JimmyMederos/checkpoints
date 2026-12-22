use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_reconcile::announce::CapturedPaths;
use checkpoint_reconcile::execute::{confirm_plan, execute_restore, RestorePlan};

use super::common::{
    capture_files, epoch_ms, name_head, open_store, rescue_heads, seed_tree, set_current,
    write_file, FileRow, TempDir,
};
use super::support::{authority, files_payload, FakeRescue, FixtureControl, THRESHOLDS};

// ---------------------------------------------------------------------------
// IGNORE-SET DRIFT — restore torture law 1, split into its honest halves.
//
// (a) EXECUTOR HALF: the executor is MANIFEST-authoritative. A
// `.ckptignore` appearing in the TARGET tree after capture grants
// NOTHING: the machine's current ignore set is never consulted to spare a
// file ("ignore-set-from-machine").
//
// AND (PR #4 review 2, S2-1): a restore deletes only what its rescue holds.
// The rescue is taken with the ignore set the machine has NOW, so a file that
// the drifted set ignores is not in the rescue, and the restore stops at it
// untouched instead of deleting bytes that exist nowhere else.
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
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let enumerated =
        CapturedPaths::Enumerated(["extra.txt"].iter().map(|s| s.to_string()).collect());
    let token = confirm_plan(&auth, &plan, Some(&enumerated), THRESHOLDS, true).unwrap();

    // THE DRIFT: an ignore file appears in the target AFTER the plan was
    // built. It must not spare the doomed file by being consulted by the
    // executor; it does keep the file OUT OF THE RESCUE, and a file the
    // rescue does not hold is not deleted.
    std::fs::write(
        t.0.join(".ckptignore"),
        b"extra.txt
",
    )
    .unwrap();

    let refused = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue),
        None,
        Some(&enumerated),
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(refused.code, "restore/changed-after-rescue");
    #[cfg(target_os = "macos")]
    assert!(
        refused
            .message
            .contains("the rescue did not capture \"extra.txt\""),
        "{}",
        refused.message
    );
    #[cfg(not(target_os = "macos"))]
    assert!(
        refused.message.contains("extra.txt") && refused.message.contains(".ckptignore"),
        "{}",
        refused.message
    );
    assert_eq!(
        std::fs::read(t.0.join("extra.txt")).unwrap(),
        b"doomed-by-the-manifest",
        "a file the rescue does not hold is left alone"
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
        Some(".ckptignore".to_string()),
        vec!["node_modules".to_string(), "*.pem".to_string()],
    );
    // Type-checks ONLY because StoreRescue.ignore is
    // checkpoint_capture::ignore::IgnoreSet — the same authority capture
    // itself walks with.
    let rescue = checkpoint_verbs::StoreRescue {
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

/// (c) CAPTURE-TIME IGNORE SUITE (the half
/// that watches the CAPTURE side of the drift): the ignore set is read
/// LIVE at each capture — changing `.ckptignore` between captures
/// changes what the manifest holds — while RESTORE stays bound to the
/// ignore set captured WITH the checkpoint.
///
/// Rungs:
///   1. capture with `.ckptignore` naming secret.txt -> manifest LACKS it;
///   2. rewrite the ignore file EMPTY, capture again -> manifest now HAS it
///      (a live ignore change is honored at capture time, never frozen);
///   3. THE DRIFT LAW: restoring the FIRST
///      checkpoint over the tree that now contains secret.txt must NEVER
///      delete it — absence-because-ignored and absence-because-deleted
///      are different facts, and the ignore set captured WITH the manifest
///      is part of the checkpoint. The planner lists no delete row for it,
///      and the executor (through the public load verb) leaves it standing
///      byte-exact. (A looser live ignore set cannot turn "never had an
///      opinion" into "delete it".)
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
        &project.join(".ckptignore"),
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
    write_file(&project.join(".ckptignore"), b"");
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

/// (d) MISSING IGNORE METADATA REFUSES: a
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

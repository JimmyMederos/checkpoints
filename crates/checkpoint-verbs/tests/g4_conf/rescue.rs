use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use checkpoint_format::{ContentHash, JsonObject, JsonValue, RecordId};
use checkpoint_restore::announce::{CapturedPaths, ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_restore::rescue::{RescueRef, RescueSink};
use checkpoint_restore::LiveTreeAuthority;

use super::common::{
    capture_files, current_name, epoch_ms, head_checkpoint_id, name_head, open_store, read_head,
    rescue_heads, seed_tree, set_current, write_file, FileRow, StoreFixture, TempDir,
};
use super::support::{args, authority, files_payload, put_blob, sha, FakeRescue, THRESHOLDS};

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

    let rescue = checkpoint_verbs::StoreRescue {
        store_root: store.store_root.clone(),
        basis: "conf".to_string(),
        floor_paths: vec![],
        ignore: None,
    };
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.store_root));
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let outcome = execute_restore::<checkpoint_verbs::StoreRescue>(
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

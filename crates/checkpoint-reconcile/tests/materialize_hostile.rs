//! Hostile and boundary tests for the scratch materializer. Linux-only:
//! acquisition runs through `StdRootedDir` and the symlink cases need Unix.
//!
//! Every test here is an attack or a failure the JS executor meets in the
//! wild (corrupt store object, missing blob, hostile path, plant between
//! acquisition and use, concurrent mutation) answered by the typed contract.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{error, sha256_hex, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::StdRootedDir;
use checkpoint_reconcile::{
    scratch_materialize, scratch_materialize_with_options, BlobSource, Effect, EntryOutcome,
    MaterializeOptions, MaterializeReport, ObservedKind, PlanSummary, ReconcilePlan,
    ScratchMaterializeAuthority,
};

// --- test support ---------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> TempDir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "checkpoint-reconcile-test-{}-{}-{label}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// In-memory blob store; some entries deliberately lie (corrupt fixtures).
struct MapBlobs {
    blobs: HashMap<String, Vec<u8>>,
}

impl MapBlobs {
    fn new() -> MapBlobs {
        MapBlobs {
            blobs: HashMap::new(),
        }
    }

    /// Store honest bytes; returns their content address.
    fn put(&mut self, bytes: &[u8]) -> String {
        let hash = sha256_hex(bytes);
        self.blobs.insert(hash.clone(), bytes.to_vec());
        hash
    }

    /// Store bytes under an address they do not hash to (corrupt store).
    fn put_lying(&mut self, address: &str, bytes: &[u8]) {
        self.blobs.insert(address.to_string(), bytes.to_vec());
    }
}

impl BlobSource for &MapBlobs {
    fn read_blob(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        self.blobs.get(hash.as_str()).cloned().ok_or_else(|| {
            error::refusal(
                "cas/missing-object",
                "object not present in the store",
                JsonObject::from([("hash", JsonValue::Str(hash.as_str().to_string()))]),
            )
        })
    }
}

fn empty_plan(effects: Vec<Effect>) -> ReconcilePlan {
    ReconcilePlan {
        root_id: None,
        root_override: None,
        ignore_patterns: vec![],
        effects,
        conflicts: vec![],
        summary: PlanSummary::default(),
    }
}

fn create(path: &str, hash: &str, size: u64) -> Effect {
    Effect::CreateFile {
        path: path.to_string(),
        hash: Some(hash.to_string()),
        size: Some(size),
        mode: Some(0o644),
    }
}

fn authority(
    temp: &TempDir,
) -> ScratchMaterializeAuthority<checkpoint_fs::backend::std_impl::StdDir> {
    let root = StdRootedDir::open(&temp.0).unwrap();
    ScratchMaterializeAuthority::from_directory(root, "scratch").unwrap()
}

fn scratch_path(temp: &TempDir) -> PathBuf {
    temp.0.join("scratch")
}

// --- tests ----------------------------------------------------------------

#[test]
fn round_trip_writes_every_blob_and_readback_matches() {
    let temp = TempDir::new("round-trip");
    let mut blobs = MapBlobs::new();
    let h1 = blobs.put(b"hello world");
    let h2 = blobs.put(b"");
    let h3 = blobs.put(&vec![0xAB; 100_000]);
    let auth = authority(&temp);
    let plan = empty_plan(vec![
        create("a.txt", &h1, 11),
        create("empty.bin", &h2, 0),
        create("deep/nested/big.bin", &h3, 100_000),
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(report.completed);
    assert_eq!(report.outcomes.len(), 3);
    for outcome in &report.outcomes {
        match outcome {
            EntryOutcome::Written {
                bytes,
                sha256,
                expected_size,
                ..
            } => {
                assert_eq!(*bytes, expected_size.unwrap());
                assert_eq!(sha256.len(), 64);
            }
            other => panic!("expected Written, got {other:?}"),
        }
    }
    let scratch = scratch_path(&temp);
    assert_eq!(
        std::fs::read(scratch.join("a.txt")).unwrap(),
        b"hello world"
    );
    assert_eq!(std::fs::read(scratch.join("empty.bin")).unwrap(), b"");
    assert_eq!(
        std::fs::read(scratch.join("deep/nested/big.bin")).unwrap(),
        vec![0xAB; 100_000]
    );
}

#[test]
fn a_corrupt_blob_is_caught_before_a_byte_lands_and_stops_the_run() {
    let temp = TempDir::new("corrupt");
    let mut blobs = MapBlobs::new();
    let good = blobs.put(b"good");
    let lying_address = "cc".repeat(32);
    blobs.put_lying(&lying_address, b"these are not the addressed bytes");
    let after = blobs.put(b"never reached");
    let auth = authority(&temp);
    let plan = empty_plan(vec![
        create("1-good.txt", &good, 4),
        create("2-corrupt.bin", &lying_address, 33),
        create("3-after.txt", &after, 13),
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(!report.completed);
    assert!(matches!(report.outcomes[0], EntryOutcome::Written { .. }));
    match &report.outcomes[1] {
        EntryOutcome::Failed { path, error } => {
            assert_eq!(path, "2-corrupt.bin");
            assert_eq!(error.code, "cas/corrupt-object");
            assert_eq!(
                error.detail.get("quarantined"),
                Some(&JsonValue::Null),
                "the materializer never quarantines (read-only posture)"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(matches!(
        report.outcomes[2],
        EntryOutcome::NotAttempted { .. }
    ));
    let scratch = scratch_path(&temp);
    assert!(scratch.join("1-good.txt").exists());
    assert!(!scratch.join("2-corrupt.bin").exists());
    assert!(!scratch.join("3-after.txt").exists());
}

#[test]
fn a_missing_blob_is_a_typed_failure_not_a_partial_write() {
    let temp = TempDir::new("missing");
    let blobs = MapBlobs::new();
    let auth = authority(&temp);
    let absent = "dd".repeat(32);
    let plan = empty_plan(vec![create("gone.bin", &absent, 5)]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    match &report.outcomes[0] {
        EntryOutcome::Failed { error, .. } => assert_eq!(error.code, "cas/missing-object"),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(!scratch_path(&temp).join("gone.bin").exists());
}

#[test]
fn an_oversize_blob_is_refused_against_the_cap() {
    let temp = TempDir::new("oversize");
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(&vec![7u8; 4096]);
    let auth = authority(&temp);
    let plan = empty_plan(vec![create("big.bin", &hash, 4096)]);
    let report = scratch_materialize_with_options(
        &plan,
        &auth,
        &blobs,
        MaterializeOptions {
            max_blob_bytes: 1024,
        },
    )
    .unwrap();
    match &report.outcomes[0] {
        EntryOutcome::Failed { error, .. } => assert_eq!(error.code, "reconcile/blob-too-large"),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(!scratch_path(&temp).join("big.bin").exists());
}

#[test]
fn a_missing_or_malformed_hash_claim_fails_with_cas_bad_hash() {
    let temp = TempDir::new("bad-hash");
    let blobs = MapBlobs::new();
    let auth = authority(&temp);
    let plan = empty_plan(vec![
        Effect::CreateFile {
            path: "no-hash.txt".to_string(),
            hash: None,
            size: Some(1),
            mode: None,
        },
        Effect::CreateFile {
            path: "junk-hash.txt".to_string(),
            hash: Some("not-hex".to_string()),
            size: Some(1),
            mode: None,
        },
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    match &report.outcomes[0] {
        EntryOutcome::Failed { error, .. } => assert_eq!(error.code, "cas/bad-hash"),
        other => panic!("expected Failed, got {other:?}"),
    }
    // Stop-on-first-failure: the second effect is never attempted.
    assert!(matches!(
        report.outcomes[1],
        EntryOutcome::NotAttempted { .. }
    ));
}

#[test]
fn links_and_chmods_are_unsupported_but_do_not_stop_the_files() {
    let temp = TempDir::new("unsupported");
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"content");
    let auth = authority(&temp);
    let plan = empty_plan(vec![
        create("a-file.txt", &hash, 7),
        Effect::CreateLink {
            path: "b-link".to_string(),
            target: "a-file.txt".to_string(),
        },
        Effect::Chmod {
            path: "c-chmod.sh".to_string(),
            mode: 0o755,
        },
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    // Unsupported effects are reported, not attempted, and do not block
    // completion of the effects checkpoint-fs CAN honour.
    assert!(report.completed);
    assert!(matches!(report.outcomes[0], EntryOutcome::Written { .. }));
    match &report.outcomes[1] {
        EntryOutcome::Unsupported { effect, .. } => assert_eq!(*effect, "link"),
        other => panic!("expected Unsupported, got {other:?}"),
    }
    match &report.outcomes[2] {
        EntryOutcome::Unsupported { effect, .. } => assert_eq!(*effect, "chmod"),
        other => panic!("expected Unsupported, got {other:?}"),
    }
    assert!(scratch_path(&temp).join("a-file.txt").exists());
}

#[test]
fn a_delete_of_the_absent_is_already_absent_of_the_present_is_refused() {
    let temp = TempDir::new("delete");
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"x");
    let auth = authority(&temp);
    let plan = empty_plan(vec![
        Effect::Delete {
            path: "ghost.txt".to_string(),
            kind: ObservedKind::File,
        },
        // Same path twice: the create lands, then the delete finds a PRESENT
        // entry and must refuse — the materializer never deletes.
        create("planted.txt", &hash, 1),
        Effect::Delete {
            path: "planted.txt".to_string(),
            kind: ObservedKind::File,
        },
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(matches!(
        report.outcomes[0],
        EntryOutcome::AlreadyAbsent { .. }
    ));
    assert!(matches!(report.outcomes[1], EntryOutcome::Written { .. }));
    match &report.outcomes[2] {
        EntryOutcome::Failed { error, .. } => {
            assert_eq!(error.code, "reconcile/scratch-delete-unsupported")
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    // The written file survives the refused delete.
    assert_eq!(
        std::fs::read(scratch_path(&temp).join("planted.txt")).unwrap(),
        b"x"
    );
}

#[test]
fn acquisition_refuses_a_non_empty_scratch() {
    let temp = TempDir::new("not-empty");
    std::fs::create_dir_all(temp.0.join("scratch")).unwrap();
    std::fs::write(temp.0.join("scratch/planted.txt"), b"occupant").unwrap();
    let root = StdRootedDir::open(&temp.0).unwrap();
    let err = match ScratchMaterializeAuthority::from_directory(root, "scratch") {
        Ok(_) => panic!("a non-empty scratch must not yield an authority"),
        Err(err) => err,
    };
    assert_eq!(err.code, "reconcile/scratch-not-empty");
}

#[test]
fn a_plant_between_acquisition_and_use_is_caught_by_revalidation() {
    let temp = TempDir::new("plant");
    let auth = authority(&temp);
    // A hostile actor (outside the authority model) plants an entry.
    std::fs::write(scratch_path(&temp).join("planted.txt"), b"surprise").unwrap();
    let blobs = MapBlobs::new();
    let err = scratch_materialize(&empty_plan(vec![]), &auth, &blobs).unwrap_err();
    assert_eq!(err.code, "reconcile/scratch-no-longer-empty");
}

#[test]
fn a_planted_symlink_escape_is_refused_and_the_outside_sentinel_is_untouched() {
    let temp = TempDir::new("symlink-escape");
    let outside = TempDir::new("symlink-sentinel");
    std::fs::write(outside.0.join("sentinel.txt"), b"do not touch").unwrap();
    let auth = authority(&temp);
    // Plant a symlink inside the scratch pointing OUTSIDE the root.
    std::os::unix::fs::symlink(&outside.0, scratch_path(&temp).join("escape")).unwrap();
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"payload");
    let plan = empty_plan(vec![create("escape/sentinel.txt", &hash, 7)]);
    // The re-check sees the plant and refuses before any write is attempted.
    let err = scratch_materialize(&plan, &auth, &blobs).unwrap_err();
    assert_eq!(err.code, "reconcile/scratch-no-longer-empty");
    assert_eq!(
        std::fs::read(outside.0.join("sentinel.txt")).unwrap(),
        b"do not touch"
    );
}

#[test]
fn concurrent_mutation_during_materialize_stays_typed_and_contained() {
    let temp = TempDir::new("concurrent");
    let outside = TempDir::new("concurrent-sentinel");
    std::fs::write(outside.0.join("sentinel.txt"), b"do not touch").unwrap();

    let mut blobs = MapBlobs::new();
    let mut effects = Vec::new();
    for i in 0..2000u32 {
        let bytes = format!("payload-{i}").into_bytes();
        let hash = blobs.put(&bytes);
        effects.push(Effect::CreateFile {
            path: format!("shard-{:02}/file-{:04}", i % 16, i),
            hash: Some(hash),
            size: Some(bytes.len() as u64),
            mode: None,
        });
    }
    // Sort by path so the plan is a legal planner output shape.
    effects.sort_by(|a, b| a.path().cmp(b.path()));
    let plan = empty_plan(effects);

    let auth = authority(&temp);
    let scratch = scratch_path(&temp);

    // Hostile actor: hammer the scratch with creates/removes while the
    // materializer works. It never touches anything outside the scratch.
    let mutator_scratch = scratch.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let mutator = std::thread::spawn(move || {
        let mut i = 0u32;
        while !stop2.load(Ordering::Relaxed) {
            let p = mutator_scratch.join(format!("noise-{i}"));
            let _ = std::fs::write(&p, b"noise");
            let _ = std::fs::remove_file(&p);
            i = i.wrapping_add(1);
        }
    });

    // The re-check may see the noise and refuse; that is a correct answer.
    // Otherwise every effect gets a typed outcome and nothing panics.
    let result = scratch_materialize(&plan, &auth, &blobs);
    stop.store(true, Ordering::Relaxed);
    mutator.join().unwrap();

    match result {
        Err(err) => {
            assert_eq!(err.code, "reconcile/scratch-no-longer-empty");
        }
        Ok(MaterializeReport { outcomes, .. }) => {
            assert_eq!(outcomes.len(), plan.effects.len());
            for outcome in &outcomes {
                // Every variant is a typed answer; reaching here without a
                // panic is the property under test.
                let _ = outcome.path();
            }
        }
    }
    assert_eq!(
        std::fs::read(outside.0.join("sentinel.txt")).unwrap(),
        b"do not touch"
    );
    // Everything the run created lives inside the scratch: the parent holds
    // exactly the scratch directory.
    let names: Vec<_> = std::fs::read_dir(&temp.0)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("scratch")]);
}

#[test]
fn deep_nesting_writes_and_absurd_depth_is_refused_at_construction() {
    let temp = TempDir::new("deep");
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"deep");
    let auth = authority(&temp);
    let deep: String = (0..100).map(|_| "d").collect::<Vec<_>>().join("/") + "/leaf.txt";
    let plan = empty_plan(vec![create(&deep, &hash, 4)]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(report.completed);
    assert_eq!(
        std::fs::read(scratch_path(&temp).join(&deep)).unwrap(),
        b"deep"
    );

    // Beyond MAX_PATH_COMPONENTS (512) a path is refused by C5 validation,
    // long before any materialization.
    let absurd: String = (0..513).map(|_| "d").collect::<Vec<_>>().join("/");
    assert!(checkpoint_fs::validate_rel_path(&absurd).is_err());
}

#[test]
fn create_fresh_mints_unique_empty_scratches() {
    let temp = TempDir::new("fresh");
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"fresh");
    let root = StdRootedDir::open(&temp.0).unwrap();
    let (name1, auth1) = ScratchMaterializeAuthority::create_fresh(root, "proof").unwrap();
    assert!(name1.starts_with("proof-"));
    let root = StdRootedDir::open(&temp.0).unwrap();
    let (name2, _auth2) = ScratchMaterializeAuthority::create_fresh(root, "proof").unwrap();
    assert_ne!(name1, name2);
    let plan = empty_plan(vec![create("x.txt", &hash, 5)]);
    let report = scratch_materialize(&plan, &auth1, &blobs).unwrap();
    assert!(report.completed);
    assert_eq!(
        std::fs::read(temp.0.join(&name1).join("x.txt")).unwrap(),
        b"fresh"
    );
}

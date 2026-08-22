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
            ..MaterializeOptions::default()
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
fn links_and_chmods_execute_and_do_not_stop_the_files() {
    let temp = TempDir::new("executed");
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
            path: "a-file.txt".to_string(),
            mode: 0o755,
        },
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(report.completed);
    assert!(matches!(report.outcomes[0], EntryOutcome::Written { .. }));
    match &report.outcomes[1] {
        EntryOutcome::Linked {
            outcome, target, ..
        } => {
            assert_eq!(*outcome, checkpoint_reconcile::SymlinkOutcome::Created);
            assert_eq!(target, "a-file.txt");
        }
        other => panic!("expected Linked, got {other:?}"),
    }
    assert!(matches!(
        report.outcomes[2],
        EntryOutcome::Chmodded { mode: 0o755, .. }
    ));
    // The link lands verbatim and reads through to the file's bytes.
    let scratch = scratch_path(&temp);
    assert_eq!(
        std::fs::read_link(scratch.join("b-link")).unwrap(),
        PathBuf::from("a-file.txt")
    );
    assert_eq!(std::fs::read(scratch.join("b-link")).unwrap(), b"content");
    // The chmod landed observably.
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(scratch.join("a-file.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );
}

#[test]
fn link_rewrite_over_file_and_over_link_reports_replaced_kind() {
    let temp = TempDir::new("link-replace");
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"file-body");
    let auth = authority(&temp);
    let plan = empty_plan(vec![
        // A file lands first, then a link replaces it (JS rm force +
        // symlink, files-restore.mjs:1102-1104, unlink-as-the-thing-it-is
        // at :1041-1043).
        create("x", &hash, 9),
        Effect::RewriteLink {
            path: "x".to_string(),
            target: "/etc/hostname".to_string(),
            prior_target: String::new(),
        },
        // A link over a link: Created first, Replaced{Symlink} second.
        Effect::CreateLink {
            path: "y".to_string(),
            target: "first".to_string(),
        },
        Effect::RewriteLink {
            path: "y".to_string(),
            target: "second".to_string(),
            prior_target: "first".to_string(),
        },
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(report.completed);
    match &report.outcomes[1] {
        EntryOutcome::Linked { outcome, .. } => assert_eq!(
            *outcome,
            checkpoint_reconcile::SymlinkOutcome::Replaced {
                replaced: checkpoint_fs::EntryKind::File
            }
        ),
        other => panic!("expected Linked, got {other:?}"),
    }
    match &report.outcomes[2] {
        EntryOutcome::Linked { outcome, .. } => {
            assert_eq!(*outcome, checkpoint_reconcile::SymlinkOutcome::Created)
        }
        other => panic!("expected Linked, got {other:?}"),
    }
    match &report.outcomes[3] {
        EntryOutcome::Linked { outcome, .. } => assert_eq!(
            *outcome,
            checkpoint_reconcile::SymlinkOutcome::Replaced {
                replaced: checkpoint_fs::EntryKind::Symlink
            }
        ),
        other => panic!("expected Linked, got {other:?}"),
    }
    let scratch = scratch_path(&temp);
    // Targets stored verbatim, never resolved (A5) — including one pointing
    // outside the root.
    assert_eq!(
        std::fs::read_link(scratch.join("x")).unwrap(),
        PathBuf::from("/etc/hostname")
    );
    assert_eq!(
        std::fs::read_link(scratch.join("y")).unwrap(),
        PathBuf::from("second")
    );
}

#[test]
fn link_into_a_parent_no_effect_creates_is_a_typed_refusal() {
    let temp = TempDir::new("link-missing-parent");
    let blobs = MapBlobs::new();
    let auth = authority(&temp);
    let plan = empty_plan(vec![Effect::CreateLink {
        path: "no/such/parent/ln".to_string(),
        target: "x".to_string(),
    }]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    match &report.outcomes[0] {
        EntryOutcome::Failed { error, .. } => {
            // checkpoint-fs create_symlink does NOT auto-create parents; an
            // absent parent is the typed io NotFound (ENOENT spelling).
            assert_eq!(error.code, "ENOENT");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(!scratch_path(&temp).join("no").exists());
}

#[test]
fn link_through_a_symlinked_parent_is_contained_and_typed() {
    let temp = TempDir::new("link-through-link");
    let outside = TempDir::new("link-through-sentinel");
    std::fs::write(outside.0.join("sentinel.txt"), b"do not touch").unwrap();
    let blobs = MapBlobs::new();
    let auth = authority(&temp);
    // The PLAN ITSELF plants the symlinked parent (so the witnessed-empty
    // re-check passes), then asks for a link beneath it.
    let plan = empty_plan(vec![
        Effect::CreateLink {
            path: "hook".to_string(),
            target: outside.0.to_str().unwrap().to_string(),
        },
        Effect::CreateLink {
            path: "hook/sentinel.txt".to_string(),
            target: "payload".to_string(),
        },
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(!report.completed);
    assert!(matches!(report.outcomes[0], EntryOutcome::Linked { .. }));
    match &report.outcomes[1] {
        EntryOutcome::Failed { error, .. } => {
            // The parent walk is no-follow: a symlinked parent component is
            // a typed refusal, never a write THROUGH the link.
            assert_eq!(error.code, "fs/type-mismatch");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(
        std::fs::read(outside.0.join("sentinel.txt")).unwrap(),
        b"do not touch"
    );
}

#[test]
fn a_directory_at_the_link_path_is_a_typed_refusal_never_a_removal() {
    let temp = TempDir::new("link-over-dir");
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"resident");
    let auth = authority(&temp);
    let plan = empty_plan(vec![
        // Creates the directory "dir" as a side effect of the write.
        create("dir/resident.txt", &hash, 8),
        Effect::CreateLink {
            path: "dir".to_string(),
            target: "elsewhere".to_string(),
        },
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(!report.completed);
    assert!(matches!(report.outcomes[0], EntryOutcome::Written { .. }));
    match &report.outcomes[1] {
        EntryOutcome::Failed { error, .. } => assert_eq!(error.code, "fs/type-mismatch"),
        other => panic!("expected Failed, got {other:?}"),
    }
    // The directory and its contents survive untouched.
    assert_eq!(
        std::fs::read(scratch_path(&temp).join("dir/resident.txt")).unwrap(),
        b"resident"
    );
}

#[test]
fn chmod_on_a_written_file_applies_the_masked_mode_observably() {
    let temp = TempDir::new("chmod-file");
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"mode me");
    let auth = authority(&temp);
    let plan = empty_plan(vec![
        // Fresh write WITHOUT a mode claim: born with the umask's mode.
        Effect::CreateFile {
            path: "run.sh".to_string(),
            hash: Some(hash),
            size: Some(7),
            mode: None,
        },
        Effect::Chmod {
            path: "run.sh".to_string(),
            mode: 0o751,
        },
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(report.completed);
    match &report.outcomes[0] {
        EntryOutcome::Written { mode_applied, .. } => assert_eq!(*mode_applied, None),
        other => panic!("expected Written, got {other:?}"),
    }
    assert!(matches!(
        report.outcomes[1],
        EntryOutcome::Chmodded { mode: 0o751, .. }
    ));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(scratch_path(&temp).join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o751
    );
}

#[test]
fn a_fresh_write_with_a_mode_claim_is_chmodded_before_the_write_is_done() {
    // files-restore.mjs:1145-1146 — the write is not finished until the
    // file is the file that was captured.
    let temp = TempDir::new("write-mode");
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"executable");
    let auth = authority(&temp);
    let plan = empty_plan(vec![create("tool", &hash, 10)]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    match &report.outcomes[0] {
        EntryOutcome::Written { mode_applied, .. } => {
            assert_eq!(*mode_applied, Some(0o644));
        }
        other => panic!("expected Written, got {other:?}"),
    }
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(scratch_path(&temp).join("tool"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o644
    );
}

#[test]
fn chmod_of_an_absent_path_is_skipped_not_failed() {
    let temp = TempDir::new("chmod-absent");
    let blobs = MapBlobs::new();
    let auth = authority(&temp);
    let plan = empty_plan(vec![Effect::Chmod {
        path: "ghost.txt".to_string(),
        mode: 0o755,
    }]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    match &report.outcomes[0] {
        EntryOutcome::ChmodSkipped { reason, .. } => {
            assert_eq!(*reason, "absent at materialize time")
        }
        other => panic!("expected ChmodSkipped, got {other:?}"),
    }
    // The requested mode did not land, so the plan did not complete.
    assert!(!report.completed);
}

#[test]
fn chmod_of_a_symlink_is_a_typed_no_follow_refusal() {
    let temp = TempDir::new("chmod-link");
    let blobs = MapBlobs::new();
    let auth = authority(&temp);
    let plan = empty_plan(vec![
        Effect::CreateLink {
            path: "ln".to_string(),
            target: "/etc/hostname".to_string(),
        },
        Effect::Chmod {
            path: "ln".to_string(),
            mode: 0o777,
        },
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(matches!(report.outcomes[0], EntryOutcome::Linked { .. }));
    match &report.outcomes[1] {
        EntryOutcome::Failed { error, .. } => {
            // No-follow end to end: never chmod THROUGH the link.
            assert_eq!(error.code, "fs/type-mismatch");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    // The link itself is untouched.
    assert_eq!(
        std::fs::read_link(scratch_path(&temp).join("ln")).unwrap(),
        PathBuf::from("/etc/hostname")
    );
}

#[test]
fn parent_creating_effects_run_before_link_effects_regardless_of_plan_order() {
    // The planner sorts by path, which can place a link before the file
    // write that creates its parent directory ("a/ln" < "a/z.txt"). The
    // materializer's pass order (module docs) is what makes the plan land
    // anyway: writes first, links second — mirroring the JS executor's
    // resolveForWrite recursive mkdir (files-restore.mjs:229).
    let temp = TempDir::new("ordering");
    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"zzz");
    let auth = authority(&temp);
    let plan = empty_plan(vec![
        Effect::CreateLink {
            path: "a/ln".to_string(),
            target: "z.txt".to_string(),
        },
        create("a/z.txt", &hash, 3),
    ]);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(report.completed);
    // Outcomes stay in PLAN order even though execution ran the write first.
    assert!(matches!(report.outcomes[0], EntryOutcome::Linked { .. }));
    assert!(matches!(report.outcomes[1], EntryOutcome::Written { .. }));
    assert_eq!(
        std::fs::read(scratch_path(&temp).join("a/ln")).unwrap(),
        b"zzz"
    );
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

// ---------------------------------------------------------------------------
// Gate 1 seventh-audit seam 1: a fresh file's mode is fchmod'd onto the
// STAGING inode before the publish rename (`durable_write_with_mode`), so
// the write→chmod window — in which a hardlink swap onto the published name
// lands the chmod on a STORE BLOB's inode — does not exist. Ported from the
// recover drill (`hardlink_swap_onto_published_names_never_rechmods_a_store_blob`,
// crates/checkpoint-recover/tests/hostile.rs, fix at d27867e6): a 0o444
// sentinel (stand-in for a store object) is hardlinked and swept onto every
// mode-carrying publish name across many windows; its mode AND bytes must
// never change, and a quiesced final run publishes correct bytes+modes.
//
// The audit asked for the regression through prove; prove's wiring lives in
// checkpoint-integrity (a follow-up lane), so the drill runs at the exact
// seam the defect lived in — the scratch materializer prove calls.
// ---------------------------------------------------------------------------

#[test]
fn hardlink_swap_onto_published_names_never_rechmods_a_store_blob() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    const ENTRY_COUNT: u64 = 2000;
    const PUBLISHED_MODE: u32 = 0o640;

    let temp = TempDir::new("seam1-hardlink-swap");
    let sentinel_bytes = b"store object bytes the store owns\n".to_vec();
    let sentinel = temp.0.join("sentinel-blob");
    std::fs::write(&sentinel, &sentinel_bytes).unwrap();
    // Read-only store object: any chmod landing on its INODE is visible
    // from the store side, whichever name the mode arrived through.
    std::fs::set_permissions(&sentinel, std::fs::Permissions::from_mode(0o444)).unwrap();

    let mut blobs = MapBlobs::new();
    let hash = blobs.put(b"published payload\n");
    let effects: Vec<Effect> = (0..ENTRY_COUNT)
        .map(|index| Effect::CreateFile {
            path: format!("sweep/f{index:04}.txt"),
            hash: Some(hash.clone()),
            size: Some(18),
            mode: Some(PUBLISHED_MODE),
        })
        .collect();
    let plan = empty_plan(effects);

    // The attacker: continuously swap each publish name onto a HARDLINK of
    // the sentinel (link a staging alias, rename over the name — atomic).
    // Any post-rename chmod of the name then fchmod's the sentinel's inode;
    // a pre-publish fchmod cannot be reached because the staging name is
    // random and O_EXCL. The attacker never creates directories, so it can
    // only act once the materializer's first write has made `sweep` — and
    // can never trip the witnessed-empty re-check.
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let sentinel_c = sentinel.clone();
    let sweep_c = scratch_path(&temp).join("sweep");
    let attacker = std::thread::spawn(move || {
        let alias = sweep_c.join(".swap-alias");
        let mut index = 0u64;
        while !flag.load(Ordering::Relaxed) {
            std::fs::remove_file(&alias).ok();
            if std::fs::hard_link(&sentinel_c, &alias).is_ok() {
                let target = index % ENTRY_COUNT;
                std::fs::rename(&alias, sweep_c.join(format!("f{target:04}.txt"))).ok();
            }
            index += 1;
            std::thread::yield_now();
        }
    });

    // ONE raced run over many publish windows (re-acquiring the
    // witnessed-empty scratch per round would race the attacker's strays —
    // the flake discipline recover's race tests follow).
    let auth = authority(&temp);
    let raced = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(
        raced.completed,
        "a swap must never break a publish: {raced:?}"
    );
    stop.store(true, Ordering::Relaxed);
    attacker.join().expect("attacker thread");

    // Joined: the tree is quiescent for these assertions. The sentinel's
    // inode kept its 0o444 mode and its bytes across all swap windows.
    assert_eq!(
        std::fs::metadata(&sentinel).unwrap().permissions().mode() & 0o7777,
        0o444,
        "a chmod landed on the sentinel's inode — the write→chmod window is back"
    );
    assert_eq!(std::fs::read(&sentinel).unwrap(), sentinel_bytes);

    // The honest outcome is intact too: one quiesced run (no live attacker)
    // publishes every entry with its manifest bytes and mode.
    std::fs::remove_dir_all(scratch_path(&temp)).ok();
    let auth = authority(&temp);
    let report = scratch_materialize(&plan, &auth, &blobs).unwrap();
    assert!(report.completed);
    for index in 0..ENTRY_COUNT {
        let published = scratch_path(&temp).join(format!("sweep/f{index:04}.txt"));
        assert_eq!(std::fs::read(&published).unwrap(), b"published payload\n");
        assert_eq!(
            std::fs::metadata(&published).unwrap().permissions().mode() & 0o7777,
            PUBLISHED_MODE,
            "{published:?}"
        );
    }
}

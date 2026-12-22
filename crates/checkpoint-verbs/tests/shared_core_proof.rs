//! SHARED-CORE PROOF: mechanical + equivalence evidence
//! that `prove`'s rehearsal and the live destructive restore enter the SAME
//! effect-application engine — not a shared helper name, the same compiled
//! symbol.
//!
//! - MECHANICAL: a process-global counter inside
//!   `checkpoint_reconcile::engine` advances when either consumer applies an
//!   effect. One test proves BOTH the full `prove_checkpoint` verb and a
//!   real `execute_restore` destructive run advance it; negative controls
//!   prove planning / dry-run / consent measurement never touch it.
//! - EQUIVALENCE: equivalent constructive plans produce equivalent bytes,
//!   links, and modes through both paths; corrupt objects surface the same
//!   typed `cas/corrupt-object` failure from both.
#![forbid(unsafe_code)]
//!
//! DETERMINISM NOTE: every test shares the ONE
//! process-global engine counter, so the whole suite runs under a single
//! static mutex — a slow sibling can never advance the counter inside a
//! sibling's read window and turn the negative control into a flake.

mod common;

use std::path::Path;
use std::sync::Mutex;

static EVIDENCE_LOCK: Mutex<()> = Mutex::new(());
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::payload::{root_identity, CaptureRequest};
use checkpoint_format::{CheckpointError, JsonValue};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_history::store::StoreReader;
use checkpoint_reconcile::announce::{CapturedPaths, DeleteThresholds, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_reconcile::engine::engine_effect_applications;
use checkpoint_reconcile::execute::{confirm_plan, execute_restore, RestorePlan};
use checkpoint_reconcile::LiveTreeAuthority;
use checkpoint_reconcile::RescueSink;
#[cfg(unix)]
use checkpoint_reconcile::MODE_OBSERVABLE;
use checkpoint_reconcile::{
    plan_reconcile, scratch_materialize, ManifestEntry as PlanEntry, ReconcilePolicy,
    ScratchMaterializeAuthority, TreeManifest, TreeObservation,
};
#[cfg(unix)]
use checkpoint_reconcile::{scratch_materialize_parallel, MaterializeOptions};
use checkpoint_store::init_store_legacy_loose;
use checkpoint_store::publish::Publisher;
use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney};
use common::FixtureControl;

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

fn unique_temp(tag: &str) -> TempDir {
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-shared-core-{tag}-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    TempDir::adopt(path)
}

use checkpoint_testdir::TestDir as TempDir;

fn clock() -> String {
    "2026-08-26T00:00:00.000Z".to_string()
}

const NESTED_BYTES: &[u8] = b"the nested file's payload\n";
const PLAIN_BYTES: &[u8] = b"plain\n";
#[cfg(unix)]
const LINK_TARGET: &str = "nested/inner.txt";

/// Seed a captured tree: plain file with a mode claim, nested file, and (on
/// unix) one symlink — the constructive vocabulary both paths must agree on.
fn seed(base: &Path) {
    std::fs::write(base.join("plain.txt"), PLAIN_BYTES).unwrap();
    std::fs::create_dir_all(base.join("nested")).unwrap();
    std::fs::write(base.join("nested/inner.txt"), NESTED_BYTES).unwrap();
    #[cfg(unix)]
    if MODE_OBSERVABLE {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            base.join("plain.txt"),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        std::os::unix::fs::symlink(LINK_TARGET, base.join("nested/alias")).unwrap();
    }
}

struct Fixture {
    _store: TempDir,
    _captured_root: TempDir,
    /// The control directories handed out, removed with the fixture.
    _controls: std::cell::RefCell<Vec<TempDir>>,
    pub_record_id: String,
    /// Read model over the fixture store.
    reader: StoreReader,
    /// The files-lane payload of the saved record.
    payload: JsonValue,
}

impl Fixture {
    fn control(&self, name: &str) -> FixtureControl {
        #[cfg(target_os = "macos")]
        let path = self._store.join(name);
        #[cfg(not(target_os = "macos"))]
        let path = {
            let dir = unique_temp(name);
            let path = dir.to_path_buf();
            self._controls.borrow_mut().push(dir);
            path
        };
        FixtureControl::new(path)
    }
}

fn fixture() -> Fixture {
    fixture_seeded(seed)
}

/// A fixture over a tree laid down by `seed_tree` (the captured project).
fn fixture_seeded(seed_tree: impl FnOnce(&Path)) -> Fixture {
    let project = unique_temp("proj");
    let store = unique_temp("store");
    seed_tree(&project);
    init_store_legacy_loose(&store, "shared-core-project", "shared-core-root", || 0).unwrap();
    let publisher = Publisher::open(&store).unwrap();
    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: "shared-core-project",
        root_id: "shared-core-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: project.to_path_buf(),
            request: CaptureRequest {
                store_root: Some(store.to_path_buf()),
                ..CaptureRequest::default()
            },
        }),
        env: None,
        state: None,
        parent: None,
    };
    let receipt = save_journey(&mut journey).unwrap();
    let record_id = receipt.save.record.id().as_str().to_string();
    let reader = StoreReader::new(&store);
    let from = reader.resolve(Some(record_id.as_str())).unwrap();
    let rid = checkpoint_format::RecordId::new(from.id).unwrap();
    let record = RecordStoreReader::new(&reader.paths.records_dir)
        .read(&rid)
        .unwrap();
    let payload = read_manifest(&reader.blobs, &reader.registry, &record, FILES_LANE).unwrap();
    // The whole workspace reads the payload out of THIS record id.
    let _ = from;
    Fixture {
        _store: store,
        _captured_root: project,
        _controls: Default::default(),
        pub_record_id: record_id,
        reader,
        payload,
    }
}

fn empty_observation(root: &Path) -> TreeObservation {
    TreeObservation {
        root_id: Some(root_identity(root)),
        entries: Vec::new(),
        specials: Vec::new(),
        ignored: vec![],
        nested_worktrees: vec![],
    }
}

/// Run prove's actual scratch materialization for the payload onto `into`.
// Used by the unix-only equivalence leg; compiled-but-unused elsewhere.
#[cfg_attr(not(unix), allow(dead_code))]
fn scratch_leg(fx: &Fixture, into: &Path) -> checkpoint_reconcile::MaterializeReport {
    let manifest = TreeManifest::from_payload(&fx.payload).unwrap();
    let policy = ReconcilePolicy {
        accept_different_root: true,
        ..ReconcilePolicy::default()
    };
    let plan = plan_reconcile(&manifest, &empty_observation(into), &policy).unwrap();
    let parent = PlatformRootedDir::open(into.parent().unwrap()).unwrap();
    let name = into.file_name().unwrap().to_str().unwrap();
    let authority = ScratchMaterializeAuthority::from_directory(parent, name).unwrap();
    scratch_materialize(&plan, &authority, &fx.reader.blobs).unwrap()
}

struct NamedRescue;
impl RescueSink for NamedRescue {
    fn capture(&self, root: &Path) -> Result<checkpoint_reconcile::RescueRef, CheckpointError> {
        Ok(checkpoint_reconcile::RescueRef {
            ref_: "shared-core-rescue@deadbeef".to_string(),
            head: Some("shared-core-rescue".to_string()),
            id: None,
            digests: Some(checkpoint_reconcile::RescueDigests::scan(root)?),
        })
    }
}

/// Destructive live restore of the payload's entries onto the EMPTY dir
/// `into` through the real executor (fresh admission, no deletes).
fn live_leg(fx: &Fixture, into: &Path) {
    let rooted = PlatformRootedDir::open(into).unwrap();
    let authority = LiveTreeAuthority::from_rooted(rooted, into).unwrap();

    let mut entries = Vec::new();
    for row in fx
        .payload
        .as_object()
        .unwrap()
        .get("entries")
        .and_then(JsonValue::as_array)
        .unwrap()
    {
        entries.push(checkpoint_reconcile::announce::ManifestEntry::parse(row).unwrap());
    }
    let plan = RestorePlan {
        source_tip: None,
        delete_paths: vec![],
        entries,
        store_root_real: Some(fx._store.to_path_buf()),
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        root_override: None,
        current_ignore: Default::default(),
    };
    let token = confirm_plan(
        &authority,
        &plan,
        Option::<&CapturedPaths>::None,
        DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let outcome = execute_restore(
        &authority,
        &plan,
        &fx.control("control").args(false),
        Some(&token),
        Some(&NamedRescue),
        Some(&fx.reader.blobs),
        Option::<&CapturedPaths>::None,
        DeleteThresholds {
            max_deletes: 100,
            max_bytes: 50 * 1024 * 1024,
        },
    );
    assert!(outcome.is_ok(), "live leg failed: {:?}", outcome.err());
}

/// Byte-level tree inventory: (relative posix path, kind, size, mode-or-link)
fn inventory(root: &Path) -> Vec<(String, u8, u64, Option<u32>)> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, u8, u64, Option<u32>)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = format!("{prefix}{name}");
            let meta = std::fs::symlink_metadata(entry.path()).unwrap();
            #[cfg(unix)]
            let kind_file = meta.is_file();
            #[cfg(not(unix))]
            let kind_file = meta.is_file();
            if meta.file_type().is_symlink() {
                out.push((rel, b'L', meta.len(), None));
            } else if kind_file {
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    Some(meta.permissions().mode() & 0o7777)
                };
                #[cfg(not(unix))]
                let mode = None;
                out.push((rel, b'F', meta.len(), mode));
            } else if meta.is_dir() {
                out.push((format!("{rel}/"), b'D', 0, None));
                walk(&entry.path(), &format!("{rel}/"), out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", &mut out);
    out
}

/// byte-truth hash per file, off the disk
#[cfg_attr(not(unix), allow(dead_code))]
fn hashes(root: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (rel, kind, _, _) in inventory(root) {
        if kind == b'F' {
            let bytes = std::fs::read(root.join(&rel)).unwrap();
            out.push((rel, checkpoint_format::sha256_hex(&bytes)));
        }
    }
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// 1. MECHANICAL: same compiled engine entered by BOTH verbs
// ---------------------------------------------------------------------------

#[test]
fn prove_and_live_restore_enter_the_same_effect_engine() {
    let _serial = EVIDENCE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fx = fixture();
    let before_prove = engine_effect_applications();

    // PROVE, THE REAL VERB: its rehearsal publishes every entry through the
    // shared core.
    let prove_into = unique_temp("prove-into");
    let result = checkpoint_integrity::prove::prove_checkpoint_for_testing(
        &fx.reader,
        Some(fx.pub_record_id.as_str()),
        Some(&prove_into),
        false,
        None,
        || 0.0,
        None,
    )
    .expect("prove must succeed on a healthy fixture");
    assert_eq!(
        result
            .as_object()
            .and_then(|o| o.get("state"))
            .and_then(JsonValue::as_str),
        Some("proved")
    );
    let after_prove = engine_effect_applications();
    assert!(
        after_prove > before_prove,
        "prove ran but did not apply a single effect through the shared core \
         ({before_prove} → {after_prove})"
    );

    // LIVE, THE DESTRUCTIVE EXECUTOR: same counter advances again.
    let before_live = after_prove;
    let live_target = unique_temp("live-into");
    live_leg(&fx, &live_target);
    let after_live = engine_effect_applications();
    assert!(
        after_live > before_live,
        "destructive restore ran but did not apply an effect through the \
         shared core ({before_live} → {after_live})"
    );

    // NEGATIVE CONTROL: consent measurement and intent minting do not touch
    // the engine. A second live run WITHOUT executing (dry_run) must leave
    // the counter exactly where it was.
    let before_dry = after_live;
    let dry_target = unique_temp("dry-into");
    let rooted = PlatformRootedDir::open(&dry_target).unwrap();
    let authority = LiveTreeAuthority::from_rooted(rooted, &dry_target).unwrap();
    let mut entries = Vec::new();
    for row in fx
        .payload
        .as_object()
        .unwrap()
        .get("entries")
        .and_then(JsonValue::as_array)
        .unwrap()
    {
        entries.push(checkpoint_reconcile::announce::ManifestEntry::parse(row).unwrap());
    }
    let plan = RestorePlan {
        source_tip: None,
        delete_paths: vec![],
        entries,
        store_root_real: Some(fx._store.to_path_buf()),
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        root_override: None,
        current_ignore: Default::default(),
    };
    execute_restore(
        &authority,
        &plan,
        &fx.control("dry-control").args(true),
        None,
        Option::<&NamedRescue>::None,
        None,
        Option::<&CapturedPaths>::None,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    assert_eq!(
        engine_effect_applications(),
        before_dry,
        "a dry run applied effects — it must observe only"
    );
}

// ---------------------------------------------------------------------------
// 2. EQUIVALENCE: bytes, links, modes agree across the two consumers
// ---------------------------------------------------------------------------

#[test]
#[cfg(unix)]
fn equivalent_constructive_plans_publish_equivalent_trees() {
    let _serial = EVIDENCE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fx = fixture();
    let a = unique_temp("equiv-scratch");
    let report = scratch_leg(&fx, &a);
    assert!(
        report.completed,
        "scratch leg incomplete: {:?}",
        report.outcomes
    );

    let b = unique_temp("equiv-live");
    live_leg(&fx, &b);

    let inv_a = inventory(&a);
    let inv_b = inventory(&b);
    assert_eq!(
        inv_a, inv_b,
        "tree inventories diverge (kind/size/mode/path)"
    );
    assert!(!inv_a.is_empty());
    assert_eq!(hashes(&a), hashes(&b), "published bytes diverge");

    // Link targets verbatim.
    for (rel, kind, _, _) in inv_a.iter() {
        if *kind == b'L' {
            let la = std::fs::read_link(a.join(rel)).unwrap();
            let lb = std::fs::read_link(b.join(rel)).unwrap();
            assert_eq!(la, lb, "link target diverges at {rel}");
        }
    }

    // Mode claims actually landed where claimed (both paths).
    let manifest = TreeManifest::from_payload(&fx.payload).unwrap();
    for entry in manifest.entries() {
        let PlanEntry::File {
            path, mode, size, ..
        } = entry
        else {
            continue;
        };
        match (mode, MODE_OBSERVABLE, *size) {
            (Some(_), true, _) => {
                use std::os::unix::fs::PermissionsExt;
                for base in [&a, &b] {
                    let m = std::fs::symlink_metadata(base.join(path))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o7777;
                    let claim = mode.unwrap() & 0o7777;
                    assert_eq!(m, claim, "mode mismatch under {base:?}/{path}");
                }
            }
            (None, _, Some(bytes)) => {
                assert_eq!(
                    std::fs::metadata(a.join(path)).unwrap().len(),
                    bytes,
                    "size drift at {path}"
                );
            }
            _ => {}
        }
    }

    // Per-effect classification stays each consumer's own shape while the
    // EFFECTS agree: the scratch report counts every file+link published.
    let published_scratch = report
        .outcomes
        .iter()
        .filter(|o| {
            matches!(
                o,
                checkpoint_reconcile::EntryOutcome::Written { .. }
                    | checkpoint_reconcile::EntryOutcome::Linked { .. }
            )
        })
        .count();
    assert_eq!(
        published_scratch,
        inv_a
            .iter()
            .filter(|(_, k, _, _)| *k == b'F' || *k == b'L')
            .count()
    );
}

// ---------------------------------------------------------------------------
// 3. TYPED FAILURES AGREE: a corrupt object refuses identically everywhere
// ---------------------------------------------------------------------------

#[test]
fn corrupt_object_refuses_with_the_same_typed_code_from_both_paths() {
    let _serial = EVIDENCE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fx = fixture();

    // Corrupt ONE object in the store: flip a byte inside the file backing
    // the first manifest digest.
    let digest = fx
        .payload
        .as_object()
        .unwrap()
        .get("entries")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .find_map(|row| {
            row.as_object()
                .and_then(|o| o.get("hash"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .expect("fixture has hashed entries");
    let shard = &digest[0..2];
    let object = fx._store.join(format!("objects/{shard}/{digest}"));
    assert!(object.exists(), "object missing at {}", object.display());
    let mut bytes = std::fs::read(&object).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    std::fs::write(&object, &bytes).unwrap();

    // SCRATCH LEG: the first Failed outcome carries cas/corrupt-object and
    // the report honestly says it did not complete.
    let scratch_target = unique_temp("corrupt-scratch");
    let manifest = TreeManifest::from_payload(&fx.payload).unwrap();
    let policy = ReconcilePolicy {
        accept_different_root: true,
        ..ReconcilePolicy::default()
    };
    let plan = plan_reconcile(&manifest, &empty_observation(&scratch_target), &policy).unwrap();
    let parent = PlatformRootedDir::open(scratch_target.parent().unwrap()).unwrap();
    let authority = ScratchMaterializeAuthority::from_directory(
        parent,
        scratch_target.file_name().unwrap().to_str().unwrap(),
    )
    .unwrap();
    let report = scratch_materialize(&plan, &authority, &fx.reader.blobs).unwrap();
    let failed = report
        .outcomes
        .iter()
        .find_map(|o| match o {
            checkpoint_reconcile::EntryOutcome::Failed { error, .. } => {
                Some(error.code.to_string())
            }
            _ => None,
        })
        .expect("scratch leg must fail on a corrupt object");
    assert_eq!(failed, "cas/corrupt-object");
    assert!(!report.completed);

    // LIVE LEG: the write pass propagates the SAME cas/* code verbatim.
    let live_target = unique_temp("corrupt-live");
    let rooted = PlatformRootedDir::open(&live_target).unwrap();
    let live_authority = LiveTreeAuthority::from_rooted(rooted, &live_target).unwrap();
    let mut entries = Vec::new();
    for row in fx
        .payload
        .as_object()
        .unwrap()
        .get("entries")
        .and_then(JsonValue::as_array)
        .unwrap()
    {
        entries.push(checkpoint_reconcile::announce::ManifestEntry::parse(row).unwrap());
    }
    let live_plan = RestorePlan {
        source_tip: None,
        delete_paths: vec![],
        entries,
        store_root_real: Some(fx._store.to_path_buf()),
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        root_override: None,
        current_ignore: Default::default(),
    };
    let token = confirm_plan(
        &live_authority,
        &live_plan,
        Option::<&CapturedPaths>::None,
        DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let err = execute_restore(
        &live_authority,
        &live_plan,
        &fx.control("corrupt-control").args(false),
        Some(&token),
        Some(&NamedRescue),
        Some(&fx.reader.blobs),
        Option::<&CapturedPaths>::None,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .expect_err("live leg must refuse on a corrupt object");
    assert_eq!(err.code, "cas/corrupt-object", "live refusal code drifted");

    // NO PARTIAL TRUTH (behavior-preservation law): whatever landed before
    // the refusing entry is a COMPLETE publication — every surviving file
    // re-hashes exactly to its manifest address, and no staging litter
    // survived the refusal.
    let ref_manifest = TreeManifest::from_payload(&fx.payload).unwrap();
    let mut landed_any_file = false;
    for entry in ref_manifest.entries() {
        let PlanEntry::File { path, hash, .. } = entry else {
            continue;
        };
        let Some(hash) = hash.as_deref() else {
            continue;
        };
        let at = live_target.join(path);
        if !at.exists() {
            continue;
        }
        landed_any_file = true;
        let actual = checkpoint_format::sha256_hex(&std::fs::read(&at).unwrap());
        assert_eq!(actual, hash, "partial publication at {path}");
    }
    for (rel, _, _, _) in inventory(&live_target) {
        assert!(
            !(rel.starts_with("write-") && rel.ends_with(".tmp")),
            "staged litter survived the refusal: {rel}"
        );
    }
    let _ = landed_any_file;
}

// ---------------------------------------------------------------------------
// 4. PARALLEL WRITE PASSES: identical trees from every path
// ---------------------------------------------------------------------------

/// A tree big enough that the write passes fan out across threads: 160 files
/// in 16 directories, mixed modes, some empty, plus links.
#[cfg(unix)]
fn seed_large(base: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for i in 0..160usize {
        let dir = base.join(format!("d{}/sub{}", i % 16, i % 3));
        std::fs::create_dir_all(&dir).unwrap();
        let body: Vec<u8> = (0..(i * 53) % 3000)
            .map(|b| ((b * 7 + i) % 253) as u8)
            .collect();
        let file = dir.join(format!("file{i}.dat"));
        std::fs::write(&file, &body).unwrap();
        let mode = if i % 4 == 0 { 0o750 } else { 0o640 };
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        if i % 25 == 0 {
            std::os::unix::fs::symlink(format!("file{i}.dat"), dir.join(format!("alias{i}")))
                .unwrap();
        }
    }
}

/// Sequential scratch, PARALLEL scratch and the live restore (whose write
/// pass runs the file entries on a bounded thread pool) all publish the same
/// bytes, modes and links, and the scratch receipts agree exactly.
#[test]
#[cfg(unix)]
fn large_tree_is_identical_across_sequential_parallel_and_live_write_passes() {
    let _serial = EVIDENCE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fx = fixture_seeded(seed_large);

    let sequential = unique_temp("large-seq");
    let seq_report = scratch_leg(&fx, &sequential);
    assert!(seq_report.completed, "{:?}", seq_report.outcomes);

    let parallel = unique_temp("large-par");
    let manifest = TreeManifest::from_payload(&fx.payload).unwrap();
    let policy = ReconcilePolicy {
        accept_different_root: true,
        ..ReconcilePolicy::default()
    };
    let plan = plan_reconcile(&manifest, &empty_observation(&parallel), &policy).unwrap();
    let parent = PlatformRootedDir::open(parallel.parent().unwrap()).unwrap();
    let name = parallel.file_name().unwrap().to_str().unwrap();
    let authority = ScratchMaterializeAuthority::from_directory(parent, name).unwrap();
    let par_report = scratch_materialize_parallel(
        &plan,
        &authority,
        &fx.reader.blobs,
        MaterializeOptions::default(),
        8,
    )
    .unwrap();
    assert_eq!(
        format!("{:?}", seq_report.outcomes),
        format!("{:?}", par_report.outcomes),
        "scratch receipts differ between sequential and parallel"
    );

    let live = unique_temp("large-live");
    live_leg(&fx, &live);

    let inv = inventory(&sequential);
    assert!(inv.len() > 160, "fixture too small to exercise the pool");
    assert_eq!(inv, inventory(&parallel), "parallel scratch tree differs");
    assert_eq!(inv, inventory(&live), "live restore tree differs");
    assert_eq!(hashes(&sequential), hashes(&parallel));
    assert_eq!(hashes(&sequential), hashes(&live));
    for (rel, kind, _, _) in &inv {
        if *kind == b'L' {
            let target = std::fs::read_link(sequential.join(rel)).unwrap();
            assert_eq!(target, std::fs::read_link(parallel.join(rel)).unwrap());
            assert_eq!(target, std::fs::read_link(live.join(rel)).unwrap());
        }
    }
}

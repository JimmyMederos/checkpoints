//! Native directory barriers on each staged APFS volume.
#![cfg(target_os = "macos")]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use checkpoint_cas::BlobReader;
use checkpoint_format::{layout, sha256_hex, CheckpointError, ContentHash, JsonValue};
use checkpoint_fs::directory_sync_test::{observe, SyncHook};
use checkpoint_fs::{HandleIdentity, StdRootedDir};
use checkpoint_reconcile::announce::{ManifestEntry as Write, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_reconcile::describe::{
    inspect_intent, record_intent, RestoreInspection, RestoreIntent, RestorePhase, RestoreTarget,
    VERB_RESTORE_FILES,
};
use checkpoint_reconcile::engine::BlobSource;
use checkpoint_reconcile::execute::{
    confirm_plan, execute_restore_with, ExecuteArgs, ExecuteOutcome, RestoreContext, RestorePlan,
};
use checkpoint_reconcile::fresh::{stage_new_tree, FreshOptions, Rehashing};
use checkpoint_reconcile::{
    LiveTreeAuthority, ManifestEntry, RescueDigests, RescueRef, RescueSink, TreeManifest,
};

const BYTES: &[u8] = b"from the checkpoint\n";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-apfs-durability-{}-{}-{}",
            std::process::id(),
            now.as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        assert!(
            StdRootedDir::open(&path)
                .unwrap()
                .apfs_name_policy()
                .is_some(),
            "the durability tests require APFS"
        );
        if let Ok(case) = std::env::var("CKPT_TEST_APFS_CASE") {
            assert!(["sensitive", "insensitive"].contains(&case.as_str()));
            fs::write(path.join("Probe"), []).unwrap();
            assert_eq!(path.join("probe").is_file(), case == "insensitive");
            fs::remove_file(path.join("Probe")).unwrap();
        }
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn directory(path: &Path) -> HandleIdentity {
    StdRootedDir::open(path).unwrap().identity()
}

type Syncs = Arc<Mutex<Vec<HandleIdentity>>>;

fn observe_syncs(fail: Option<HandleIdentity>) -> (SyncHook, Syncs) {
    let syncs = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&syncs);
    let hook = observe(move |dir| {
        seen.lock().unwrap().push(dir);
        if Some(dir) == fail {
            return Err(io::Error::from_raw_os_error(5)); // EIO
        }
        Ok(())
    });
    (hook, syncs)
}

fn selected_syncs(syncs: &Syncs, dirs: &[HandleIdentity]) -> Vec<HandleIdentity> {
    syncs
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|id| dirs.contains(id))
        .collect()
}

struct ScanRescue;

impl RescueSink for ScanRescue {
    fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
        Ok(RescueRef {
            ref_: "pre-restore@1".into(),
            head: Some("pre-restore".into()),
            id: None,
            digests: Some(RescueDigests::scan(root)?),
        })
    }
}

struct Restore {
    tree: PathBuf,
    control: PathBuf,
    blobs: BlobReader,
    _scratch: Scratch,
}

impl Restore {
    fn new() -> Self {
        let scratch = Scratch::new();
        let tree = scratch.0.join("tree");
        let store = scratch.0.join("store");
        let control = store.join("restore");
        fs::create_dir(&tree).unwrap();
        let blobs = BlobReader::new(&layout(&store));
        let blob = blobs.path_for(&ContentHash::new(sha256_hex(BYTES)).unwrap());
        fs::create_dir_all(blob.parent().unwrap()).unwrap();
        fs::write(blob, BYTES).unwrap();
        Self {
            tree,
            control,
            blobs,
            _scratch: scratch,
        }
    }

    fn run(
        &self,
        plan: &RestorePlan,
        prior: Option<RestoreIntent>,
    ) -> Result<ExecuteOutcome, CheckpointError> {
        let rooted = StdRootedDir::open(&self.tree).unwrap();
        let authority = LiveTreeAuthority::from_rooted(rooted, &self.tree).unwrap();
        let token = confirm_plan(&authority, plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
        execute_restore_with(
            &authority,
            plan,
            &ExecuteArgs {
                control_dir: self.control.clone(),
                control: None,
                dry_run: false,
            },
            Some(&token),
            Some(&ScanRescue),
            Some(&self.blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
            &RestoreContext {
                target: Some(RestoreTarget {
                    verb: VERB_RESTORE_FILES.into(),
                    target_id: "1".repeat(64),
                    target_head: None,
                    target_ref: "main".into(),
                    scope: None,
                }),
                supersede: prior,
            },
        )
    }

    fn interrupted(&self) -> RestoreIntent {
        let RestoreInspection::Incomplete(intent) = inspect_intent(&self.control).unwrap() else {
            panic!("the restore must still be interrupted");
        };
        assert_eq!(intent.phase, RestorePhase::Writing);
        assert!(intent.lineage.as_ref().unwrap().durability_unconfirmed);
        *intent
    }

    fn assert_complete(&self) {
        let RestoreInspection::Complete(intent) = inspect_intent(&self.control).unwrap() else {
            panic!("the restore must be complete after the barrier");
        };
        let lineage = intent.lineage.unwrap();
        assert!(!lineage.durability_unconfirmed);
        assert!(lineage.durability_dirs.is_empty());
    }
}

fn plan(deletes: &[&str], entries: Vec<Write>) -> RestorePlan {
    RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: deletes.iter().map(|path| (*path).into()).collect(),
        entries,
        store_root_real: None,
        floor_paths: Vec::new(),
        protected_by_boundary: Vec::new(),
        inert_by_boundary: Vec::new(),
    }
}

fn assert_eio(result: Result<ExecuteOutcome, CheckpointError>) {
    let err = result.unwrap_err();
    assert_eq!(err.code, "restore/not-durable", "{err}");
    assert_eq!(err.detail.get("cause"), Some(&JsonValue::from("EIO")));
}

#[test]
fn delete_only_syncs_the_surviving_parent() {
    let restore = Restore::new();
    let parent = restore.tree.join("survives");
    fs::create_dir(&parent).unwrap();
    fs::write(parent.join("delete"), b"remove").unwrap();
    fs::write(parent.join("keep"), b"keep").unwrap();
    let (_hook, syncs) = observe_syncs(None);
    let outcome = restore
        .run(&plan(&["survives/delete"], vec![]), None)
        .unwrap();
    assert_eq!(outcome.deleted, ["survives/delete"]);
    assert!(outcome.removed_dirs.is_empty());
    assert!(!parent.join("delete").exists());
    assert_eq!(fs::read(parent.join("keep")).unwrap(), b"keep");
    let dirs = [directory(&parent), directory(&restore.tree)];
    assert_eq!(selected_syncs(&syncs, &dirs), dirs);
    restore.assert_complete();
}

#[test]
fn husk_only_syncs_the_parent_and_its_resume() {
    let restore = Restore::new();
    let parent = restore.tree.join("survives");
    let husk = parent.join("husk/inner");
    fs::create_dir_all(&husk).unwrap();
    fs::write(parent.join("keep"), b"keep").unwrap();
    let parent_id = directory(&parent);
    let removed = [directory(&husk), directory(&parent.join("husk"))];

    let (hook, syncs) = observe_syncs(Some(parent_id));
    // The file was already gone when the first pass began. Only rmdir runs.
    assert_eio(restore.run(&plan(&["survives/husk/inner/gone"], vec![]), None));
    assert!(!parent.join("husk").exists());
    assert_eq!(selected_syncs(&syncs, &[parent_id]), [parent_id]);
    assert!(selected_syncs(&syncs, &removed).is_empty());

    let empty = plan(&[], vec![]);
    // A record written before directory tracking still has its plan paths.
    let mut legacy = restore.interrupted();
    legacy.lineage.as_mut().unwrap().durability_dirs.clear();
    record_intent(&restore.control, &legacy).unwrap();
    assert_eio(restore.run(&empty, Some(legacy)));
    let prior = restore.interrupted();
    assert!(prior.planned_deletes.is_empty());
    drop(hook);

    // A different entry at the old directory's name is a lookup error,
    // so the ancestor fallback cannot silently certify this attempt.
    let replaced = parent.join("husk");
    std::os::unix::fs::symlink("keep", &replaced).unwrap();
    let error = restore.run(&empty, Some(prior)).unwrap_err();
    assert_eq!(error.code, "restore/not-durable", "{error}");
    assert_eq!(
        error.detail.get("cause"),
        Some(&JsonValue::from("fs/type-mismatch"))
    );
    fs::remove_file(replaced).unwrap();
    let prior = restore.interrupted();

    let (_hook, syncs) = observe_syncs(None);
    let outcome = restore.run(&empty, Some(prior)).unwrap();
    assert!(outcome.deleted.is_empty());
    assert!(outcome.removed_dirs.is_empty());
    assert_eq!(selected_syncs(&syncs, &[parent_id]), [parent_id]);
    restore.assert_complete();
}

#[test]
fn failed_directory_sync_leaves_the_restore_incomplete() {
    let restore = Restore::new();
    let rel = "new/nested/file";
    let plan = plan(
        &[],
        vec![Write::File {
            path: rel.into(),
            digest: sha256_hex(BYTES),
            size: BYTES.len() as u64,
            mode: None,
        }],
    );
    let root_id = directory(&restore.tree);
    let control = restore.control.clone();
    let (hook, syncs) = observe_syncs(None);
    let fault = observe(move |dir| {
        if dir == root_id {
            let RestoreInspection::Incomplete(intent) = inspect_intent(&control).unwrap() else {
                panic!("the barrier must run before Complete is recorded");
            };
            assert!(intent.lineage.unwrap().durability_unconfirmed);
            return Err(io::Error::from_raw_os_error(5)); // EIO
        }
        Ok(())
    });
    assert_eio(restore.run(&plan, None));
    assert_eq!(fs::read(restore.tree.join(rel)).unwrap(), BYTES);
    let intermediate = directory(&restore.tree.join("new"));
    let immediate = directory(&restore.tree.join("new/nested"));
    assert_eq!(selected_syncs(&syncs, &[intermediate]), [intermediate]);
    assert_eq!(selected_syncs(&syncs, &[immediate]), [immediate, immediate]);
    let prior = restore.interrupted();
    drop(fault);
    drop(hook);

    // H132: a successful read of those bytes cannot discharge the barrier.
    let outcome = restore.run(&plan, Some(prior)).unwrap();
    assert_eq!(outcome.written, [rel]);
    assert!(outcome.verified.is_empty());
    restore.assert_complete();
}

struct Blob;

impl BlobSource for Blob {
    fn read_blob(&self, _hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        Ok(BYTES.to_vec())
    }
}

#[test]
fn both_publication_parents_are_synced_before_success() {
    let manifest = TreeManifest::new(
        None,
        vec![],
        None,
        vec![ManifestEntry::File {
            path: "sub/file".into(),
            hash: Some(sha256_hex(BYTES)),
            size: Some(BYTES.len() as u64),
            mode: None,
        }],
    )
    .unwrap();
    for fail in [None, Some("source"), Some("destination")] {
        let scratch = Scratch::new();
        let parent = StdRootedDir::open(&scratch.0).unwrap();
        let staged = stage_new_tree(
            &parent,
            "out",
            &manifest,
            &Rehashing(Blob),
            &FreshOptions::default(),
        )
        .unwrap();
        let container = scratch.0.join(staged.staging_name());
        let source = directory(&container);
        let dest = parent.identity();
        assert_eq!(source.device, dest.device);
        assert_ne!(source, dest);
        let failed_dir = fail.map(|leg| if leg == "source" { source } else { dest });
        let (_hook, syncs) = observe_syncs(failed_dir);
        let result = staged.place();
        assert_eq!(fs::read(scratch.0.join("out/sub/file")).unwrap(), BYTES);
        assert!(!container.exists());
        let synced = selected_syncs(&syncs, &[source, dest]);
        if let Some(failed_dir) = failed_dir {
            let err = result.unwrap_err();
            assert_eq!(err.code, "materialize/placed-not-durable", "{err}");
            assert_eq!(err.detail.get("placed"), Some(&JsonValue::Bool(true)));
            assert_eq!(err.detail.get("code"), Some(&JsonValue::from("EIO")));
            assert_eq!(synced.last(), Some(&failed_dir));
        } else {
            assert!(result.unwrap().synced);
            assert_eq!(synced, [source, dest]);
        }
    }
}

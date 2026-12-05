//! Native directory barriers on each staged APFS volume.
#![cfg(target_os = "macos")]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use checkpoint_cas::BlobReader;
use checkpoint_format::{layout, sha256_hex, CheckpointError, ContentHash, JsonValue};
use checkpoint_fs::directory_sync_test::{observe, observe_open, SyncHook};
use checkpoint_fs::{ByteBudget, HandleIdentity, StdRootedDir};
use checkpoint_reconcile::announce::{ManifestEntry as Write, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_reconcile::describe::{
    inspect_intent, record_intent, RestoreInspection, RestoreIntent, RestorePhase, RestoreTarget,
    RESTORE_INTENT_FILE, VERB_RESTORE_FILES,
};
use checkpoint_reconcile::engine::BlobSource;
use checkpoint_reconcile::execute::{
    confirm_plan, execute_restore_abort, execute_restore_with, ExecuteArgs, ExecuteOutcome,
    RestoreContext, RestorePlan,
};
use checkpoint_reconcile::fresh::{stage_new_tree, FreshOptions, Rehashing};
use checkpoint_reconcile::{
    LiveTreeAuthority, ManifestEntry, RescueDigests, RescueIdentityBudget, RescueRef, RescueSink,
    TreeManifest,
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

    fn intent_identity_budget(&self) -> RescueIdentityBudget {
        RescueIdentityBudget {
            reference: "pre-restore@1".len() + 2,
            head: "pre-restore".len() + 2,
            id: 4,
        }
    }
}

struct Restore {
    tree: PathBuf,
    control: PathBuf,
    blobs: BlobReader,
    scratch: Scratch,
}

impl Restore {
    fn new() -> Self {
        let restore = Self::at(Scratch::new());
        fs::create_dir(&restore.tree).unwrap();
        let blob = restore
            .blobs
            .path_for(&ContentHash::new(sha256_hex(BYTES)).unwrap());
        fs::create_dir_all(blob.parent().unwrap()).unwrap();
        fs::write(blob, BYTES).unwrap();
        restore
    }

    fn at(scratch: Scratch) -> Self {
        let tree = scratch.0.join("tree");
        let store = scratch.0.join("store");
        let control = store.join("restore");
        let blobs = BlobReader::new(&layout(&store));
        Self {
            tree,
            control,
            blobs,
            scratch,
        }
    }

    fn run(
        &self,
        plan: &RestorePlan,
        prior: Option<RestoreIntent>,
    ) -> Result<ExecuteOutcome, CheckpointError> {
        self.run_as(
            plan,
            &RestoreContext {
                target: Some(target("main".into())),
                supersede: prior,
            },
            &ScanRescue,
            false,
        )
    }

    fn run_as(
        &self,
        plan: &RestorePlan,
        context: &RestoreContext,
        rescue: &impl RescueSink,
        aborting: bool,
    ) -> Result<ExecuteOutcome, CheckpointError> {
        let rooted = StdRootedDir::open(&self.tree).unwrap();
        let authority = LiveTreeAuthority::from_rooted(rooted, &self.tree).unwrap();
        let token = confirm_plan(&authority, plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
        let execute = if aborting {
            execute_restore_abort
        } else {
            execute_restore_with
        };
        execute(
            &authority,
            plan,
            &ExecuteArgs {
                control_dir: self.control.clone(),
                control: None,
                dry_run: false,
            },
            Some(&token),
            Some(rescue),
            Some(&self.blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
            context,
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
        assert!(lineage.durability_dirs.is_none());
    }
}

fn target(target_ref: String) -> RestoreTarget {
    RestoreTarget {
        verb: VERB_RESTORE_FILES.into(),
        target_id: "1".repeat(64),
        target_head: None,
        target_ref,
        scope: None,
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

fn at_pending_barrier(
    restore: &Restore,
    action: impl Fn() + Send + Sync + 'static,
) -> (SyncHook, Arc<AtomicBool>) {
    let control = restore.control.clone();
    fs::create_dir_all(&control).unwrap();
    let control_id = directory(&control);
    let fired = Arc::new(AtomicBool::new(false));
    let ran = Arc::clone(&fired);
    let hook = observe(move |dir| {
        if dir == control_id && !ran.load(Ordering::Relaxed) {
            if let RestoreInspection::Incomplete(intent) = inspect_intent(&control).unwrap() {
                if intent
                    .lineage
                    .is_some_and(|lineage| lineage.durability_unconfirmed)
                {
                    action();
                    ran.store(true, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    });
    (hook, fired)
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
    let lineage = legacy.lineage.as_mut().unwrap();
    assert_eq!(
        lineage.durability_dirs.as_deref(),
        Some(&["survives/husk/inner".into()][..])
    );
    lineage.durability_dirs = None;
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

#[test]
fn resume_does_not_queue_protected_or_skipped_writes() {
    for legacy in [false, true] {
        let restore = Restore::new();
        fs::write(restore.tree.join(".git"), b"gitdir: somewhere\n").unwrap();
        let skipped = |path: &str| Write::File {
            path: path.into(),
            digest: sha256_hex(BYTES),
            size: BYTES.len() as u64,
            mode: None,
        };
        let mut first = plan(&[], vec![skipped(".git/config")]);
        first
            .protected_by_boundary
            .push((".git/config".into(), "git".into()));
        if !legacy {
            // This plan-only exclusion is absent from the new plan and
            // can't be inferred from any built-in metadata boundary.
            fs::write(restore.tree.join("inert"), b"keep").unwrap();
            first.entries.push(skipped("inert/config"));
            first
                .inert_by_boundary
                .push(("inert/config".into(), "prior floor".into()));
        }
        let moved = restore.tree.with_file_name("moved");
        let (hook, fired) = at_pending_barrier(&restore, {
            let tree = restore.tree.clone();
            let moved = moved.clone();
            move || fs::rename(&tree, &moved).unwrap()
        });
        let err = restore.run(&first, None).unwrap_err();
        assert!(fired.load(Ordering::Relaxed));
        assert_eq!(err.code, "restore/not-durable", "{err}");
        drop(hook);
        fs::rename(&moved, &restore.tree).unwrap();

        let mut prior = restore.interrupted();
        assert_eq!(
            prior.lineage.as_ref().unwrap().durability_dirs,
            Some(Vec::new())
        );
        if legacy {
            prior.lineage.as_mut().unwrap().durability_dirs = None;
            record_intent(&restore.control, &prior).unwrap();
        }
        let outcome = restore.run(&plan(&[], vec![]), Some(prior)).unwrap();
        assert!(outcome.written.is_empty());
        assert_eq!(
            fs::read(restore.tree.join(".git")).unwrap(),
            b"gitdir: somewhere\n"
        );
        restore.assert_complete();
    }
}

#[test]
fn a_near_limit_intent_remains_readable_when_its_resume_is_too_large() {
    let restore = Restore::new();
    fs::write(
        restore.tree.join("live"),
        b"keep before the intent is recorded",
    )
    .unwrap();
    let (hook, _) = observe_syncs(Some(directory(&restore.tree)));
    assert_eio(restore.run(&plan(&["already-absent"], vec![]), None));
    drop(hook);
    let mut prior = restore.interrupted();
    let limit = ByteBudget::RESTORE_INTENT.bytes;
    let path = restore.control.join(RESTORE_INTENT_FILE);
    let old_len = fs::metadata(&path).unwrap().len();
    let target_ref = &mut prior.lineage.as_mut().unwrap().target.target_ref;
    target_ref.push_str(&"x".repeat((limit - old_len - 1) as usize));
    record_intent(&restore.control, &prior).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), limit - 1);
    assert_eq!(restore.interrupted().lineage.unwrap().attempt, 1);

    let err = restore
        .run(&plan(&["live"], vec![]), Some(prior))
        .unwrap_err();
    assert_eq!(err.code, "restore/intent-too-large", "{err}");
    assert_eq!(err.detail.get("limit"), Some(&JsonValue::Int(limit as i64)));
    assert_eq!(
        fs::read(restore.tree.join("live")).unwrap(),
        b"keep before the intent is recorded"
    );
    assert_eq!(fs::metadata(&path).unwrap().len(), limit - 1);
    assert_eq!(restore.interrupted().lineage.unwrap().attempt, 1);
}

#[test]
fn abort_syncs_the_parent_of_a_verified_original_file() {
    const CHILD: &str = "CKPT_TEST_ABORT_RESCUED_CHILD";
    let file = |path: &str| Write::File {
        path: path.into(),
        digest: sha256_hex(BYTES),
        size: BYTES.len() as u64,
        mode: None,
    };
    if let Some(path) = std::env::var_os(CHILD) {
        let restore = Restore::at(Scratch(path.into()));
        checkpoint_format::seam::set_crash_death(|| std::process::exit(37));
        let result = restore.run(&plan(&["a"], vec![file("a/b")]), None);
        panic!("initial restore failed to reach the crash seam: {result:?}");
    }

    let restore = Restore::new();
    fs::write(restore.tree.join("a"), BYTES).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "abort_syncs_the_parent_of_a_verified_original_file",
            "--nocapture",
        ])
        .env(CHILD, &restore.scratch.0)
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "restore:rescued-nothing-deleted")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(37),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("CRASH-POINT restore:rescued-nothing-deleted"),
        "{stdout}"
    );
    let RestoreInspection::Incomplete(prior) = inspect_intent(&restore.control).unwrap() else {
        panic!("expected an interrupted restore");
    };
    assert_eq!(prior.phase, RestorePhase::Rescued);
    assert_eq!(
        prior
            .lineage
            .as_ref()
            .unwrap()
            .durability_dirs
            .as_ref()
            .unwrap(),
        &["a"]
    );
    assert_eq!(fs::read(restore.tree.join("a")).unwrap(), BYTES);

    let (_hook, syncs) = observe_syncs(None);
    let outcome = restore
        .run_as(
            &plan(&[], vec![file("a")]),
            &RestoreContext {
                supersede: Some(*prior),
                ..RestoreContext::default()
            },
            &ScanRescue,
            true,
        )
        .unwrap();
    assert_eq!(outcome.verified, ["a"]);
    let root = directory(&restore.tree);
    assert_eq!(selected_syncs(&syncs, &[root]), [root]);
    restore.assert_complete();
}

fn snapshot_store(root: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(
        root: &Path,
        path: &Path,
        entries: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) {
        for child in fs::read_dir(path).unwrap() {
            let child = child.unwrap();
            let path = child.path();
            let rel = path.strip_prefix(root).unwrap().to_owned();
            let kind = child.file_type().unwrap();
            if kind.is_dir() {
                entries.insert(rel, None);
                walk(root, &path, entries);
            } else {
                assert!(kind.is_file(), "unexpected store entry {path:?}");
                entries.insert(rel, Some(fs::read(&path).unwrap()));
            }
        }
    }
    let mut entries = std::collections::BTreeMap::new();
    walk(root, root, &mut entries);
    entries
}

struct PublishingRescue<'a>(&'a Path);

impl RescueSink for PublishingRescue<'_> {
    fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
        for rel in [
            "heads/pre-restore.json",
            "records/ab/rescue.json",
            "objects/ab/rescue",
        ] {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"rescue publication").unwrap();
        }
        ScanRescue.capture(root)
    }

    fn intent_identity_budget(&self) -> RescueIdentityBudget {
        ScanRescue.intent_identity_budget()
    }
}

#[test]
fn an_oversize_pending_phase_refuses_before_rescue_publication() {
    let restore = Restore::new();
    let parent = "directory".repeat(12);
    let doomed = format!("{parent}/delete");
    fs::create_dir(restore.tree.join(&parent)).unwrap();
    fs::write(restore.tree.join(&doomed), b"live").unwrap();
    fs::write(restore.tree.join(&parent).join("keep"), b"keep").unwrap();
    fs::create_dir_all(&restore.control).unwrap();
    let plan = plan(&[&doomed], vec![]);

    // Measure every phase's real representation on the same plan, using a
    // sink that only reads and a fault that stops before the delete pass.
    let (hook, _) = observe_syncs(Some(directory(&restore.control)));
    let error = restore.run(&plan, None).unwrap_err();
    assert_eq!(error.code, "restore/intent-record-failed", "{error}");
    drop(hook);
    let path = restore.control.join(RESTORE_INTENT_FILE);
    let rescued_bytes = fs::metadata(&path).unwrap().len();
    let RestoreInspection::Incomplete(mut sample) = inspect_intent(&restore.control).unwrap()
    else {
        panic!("expected the pre-delete intent");
    };
    assert_eq!(sample.phase, RestorePhase::Rescued);
    sample.phase = RestorePhase::Writing;
    sample.lineage.as_mut().unwrap().durability_unconfirmed = true;
    record_intent(&restore.control, &sample).unwrap();
    let pending_bytes = fs::metadata(&path).unwrap().len();
    sample.phase = RestorePhase::Complete;
    sample.finished_at = Some(sample.started_at.clone());
    sample.lineage.as_mut().unwrap().durability_unconfirmed = false;
    sample.lineage.as_mut().unwrap().durability_dirs = None;
    record_intent(&restore.control, &sample).unwrap();
    let complete_bytes = fs::metadata(&path).unwrap().len();
    fs::remove_file(&path).unwrap();
    fs::remove_dir(&restore.control).unwrap();

    let limit = ByteBudget::RESTORE_INTENT.bytes;
    let padding = limit - rescued_bytes - 1;
    assert_eq!(rescued_bytes + padding, limit - 1);
    assert!(complete_bytes + padding <= limit);
    assert!(pending_bytes + padding > limit);
    let store = restore.control.parent().unwrap();
    let before = snapshot_store(store);
    let error = restore
        .run_as(
            &plan,
            &RestoreContext {
                target: Some(target(format!("main{}", "x".repeat(padding as usize)))),
                ..RestoreContext::default()
            },
            &PublishingRescue(store),
            false,
        )
        .unwrap_err();
    assert_eq!(error.code, "restore/intent-too-large", "{error}");
    assert_eq!(
        error.detail.get("bytes"),
        Some(&JsonValue::Int((pending_bytes + padding) as i64))
    );
    assert_eq!(snapshot_store(store), before);
    assert_eq!(fs::read(restore.tree.join(doomed)).unwrap(), b"live");
}

fn hdiutil(args: &[&str]) {
    for attempt in 1..=5 {
        let output = Command::new("hdiutil").args(args).output().unwrap();
        if output.status.success() {
            return;
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            attempt < 5 && stderr.contains("Resource busy"),
            "hdiutil {args:?} ({})\n{stderr}",
            output.status
        );
        if args.first() == Some(&"create") {
            let _ = fs::remove_file(format!("{}.sparseimage", args.last().unwrap()));
        }
        std::thread::sleep(std::time::Duration::from_secs(2 * attempt));
    }
}

struct Attached(PathBuf);

impl Drop for Attached {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(&self.0)
            .output();
    }
}

#[test]
fn a_mount_that_appears_before_the_barrier_refuses_completion() {
    let restore = Restore::new();
    let mount = restore.tree.join("under");
    fs::create_dir(&mount).unwrap();
    fs::write(mount.join("delete"), b"from the restore root").unwrap();
    fs::write(mount.join("keep"), b"keep the parent from being removed").unwrap();
    let original = directory(&mount);
    let image = restore.scratch.0.join("late");
    hdiutil(&[
        "create",
        "-type",
        "SPARSE",
        "-size",
        "32m",
        "-fs",
        "APFS",
        "-volname",
        "ckptlatebarrier",
        image.to_str().unwrap(),
    ]);
    let sparse = image.with_extension("sparseimage");
    let attached = Arc::new(Mutex::new(None));
    let (hook, fired) = at_pending_barrier(&restore, {
        let mount = mount.clone();
        let attached = Arc::clone(&attached);
        move || {
            hdiutil(&[
                "attach",
                "-nobrowse",
                "-mountpoint",
                mount.to_str().unwrap(),
                sparse.to_str().unwrap(),
            ]);
            *attached.lock().unwrap() = Some(Attached(mount.clone()));
        }
    });
    let root_id = directory(&restore.tree);
    let opens = Arc::new(Mutex::new(Vec::new()));
    let _open_hook = observe_open({
        let opens = Arc::clone(&opens);
        let mounted = Arc::clone(&fired);
        move |parent, name| {
            if parent == root_id && name == "under" {
                opens.lock().unwrap().push(mounted.load(Ordering::Relaxed));
            }
        }
    });
    let (_sync_hook, syncs) = observe_syncs(None);
    let err = restore
        .run(&plan(&["under/delete"], vec![]), None)
        .unwrap_err();
    assert!(fired.load(Ordering::Relaxed));
    assert_eq!(err.code, "restore/not-durable", "{err}");
    assert_eq!(
        err.detail.get("cause"),
        Some(&JsonValue::from("fs/mount-boundary"))
    );
    let mounted = directory(&mount);
    assert_ne!(original.device, mounted.device);
    let opens = opens.lock().unwrap();
    assert!(
        opens.contains(&false),
        "the probe must see opens before the mount"
    );
    assert!(
        !opens.contains(&true),
        "the barrier tried to open the mounted directory"
    );
    assert!(selected_syncs(&syncs, &[mounted]).is_empty());
    assert_eq!(restore.interrupted().phase, RestorePhase::Writing);
    drop(hook);
    drop(attached.lock().unwrap().take());
    assert_eq!(directory(&mount), original);
    assert!(!mount.join("delete").exists());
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
    let expected = [(true, true), (false, true), (false, false)];
    for fail in [None, Some(0), Some(1), Some(2)] {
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
        let syncs = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&syncs);
        let staging = container.clone();
        let _hook = observe(move |id| {
            if [source, dest].contains(&id) {
                let mut seen = seen.lock().unwrap();
                let index = seen.len();
                seen.push((id == source, staging.is_dir()));
                if Some(index) == fail {
                    return Err(io::Error::from_raw_os_error(5)); // EIO
                }
            }
            Ok(())
        });
        let result = staged.place();
        assert_eq!(fs::read(scratch.0.join("out/sub/file")).unwrap(), BYTES);
        assert!(!container.exists());
        let synced = syncs.lock().unwrap();
        if let Some(failed_sync) = fail {
            let err = result.unwrap_err();
            assert_eq!(err.code, "materialize/placed-not-durable", "{err}");
            assert_eq!(err.detail.get("placed"), Some(&JsonValue::Bool(true)));
            assert_eq!(err.detail.get("code"), Some(&JsonValue::from("EIO")));
            assert_eq!(&*synced, &expected[..=failed_sync]);
        } else {
            assert!(result.unwrap().synced);
            assert_eq!(&*synced, &expected);
        }
    }
}

#[test]
fn a_new_control_path_syncs_each_parent_before_writing_the_intent() {
    check_control_path_syncs(false);
}

#[test]
fn retry_syncs_the_store_after_an_earlier_nested_control_path_failure() {
    check_control_path_syncs(true);
}

fn check_control_path_syncs(retry: bool) {
    use std::os::unix::fs::MetadataExt;

    let mut restore = Restore::new();
    let store = restore.control.parent().unwrap().to_path_buf();
    let parents = [
        store.clone(),
        store.join("outer"),
        store.join("outer/inner"),
    ];
    restore.control = store.join("outer/inner/restore");
    assert!(!parents[1].exists());
    let selected = restore.tree.join("file");
    let mut wanted = plan(
        &[],
        vec![Write::File {
            path: "file".into(),
            digest: sha256_hex(BYTES),
            size: BYTES.len() as u64,
            mode: None,
        }],
    );
    if retry {
        // Exercise the store root supplied by the blob reader, with no plan hint.
        let store_id = directory(&store);
        let (_hook, syncs) = observe_syncs(Some(store_id));
        let error = restore.run(&wanted, None).unwrap_err();
        assert_eq!(error.code, "restore/intent-record-failed");
        assert!(error.message.contains("EIO"), "{error}");
        assert_eq!(selected_syncs(&syncs, &[store_id]), [store_id]);
        assert!(parents[1].is_dir());
        assert!(!parents[2].exists());
        assert!(!selected.exists());
        assert!(matches!(
            inspect_intent(&restore.control).unwrap(),
            RestoreInspection::None
        ));
    } else {
        wanted.store_root_real = Some(store);
    }
    let observations = Arc::new(Mutex::new(Vec::new()));
    let _hook = observe({
        let observations = Arc::clone(&observations);
        let intent_path = restore.control.join(RESTORE_INTENT_FILE);
        let selected = selected.clone();
        move |id| {
            for (index, path) in parents.iter().enumerate() {
                if fs::metadata(path)
                    .is_ok_and(|meta| id.device == meta.dev() && id.inode == meta.ino())
                {
                    observations.lock().unwrap().push((
                        index,
                        intent_path.exists(),
                        selected.exists(),
                    ));
                }
            }
            Ok(())
        }
    });

    restore.run(&wanted, None).unwrap();
    assert_eq!(
        *observations.lock().unwrap(),
        [(0, false, false), (1, false, false), (2, false, false)]
    );
    assert_eq!(fs::read(selected).unwrap(), BYTES);
    restore.assert_complete();
}

#[test]
fn failed_complete_sync_returns_success_with_one_typed_warning() {
    use checkpoint_format::late_warnings::{take_late_warnings, LateWarning};

    let restore = Restore::new();
    fs::create_dir(&restore.control).unwrap();
    let control_id = directory(&restore.control);
    let tree_id = directory(&restore.tree);
    let control = restore.control.clone();
    let barrier_seen = AtomicBool::new(false);
    let _hook = observe(move |dir| {
        if dir == tree_id || dir == control_id {
            let intent = inspect_intent(&control).unwrap();
            if dir == tree_id
                && matches!(intent, RestoreInspection::Incomplete(ref intent)
                if intent.lineage.as_ref().is_some_and(|lineage| lineage.durability_unconfirmed))
            {
                barrier_seen.store(true, Ordering::Relaxed);
            }
            if dir == control_id && matches!(intent, RestoreInspection::Complete(_)) {
                assert!(barrier_seen.load(Ordering::Relaxed));
                return Err(io::Error::from_raw_os_error(5)); // EIO
            }
        }
        Ok(())
    });
    let wanted = plan(
        &[],
        vec![Write::File {
            path: "file".into(),
            digest: sha256_hex(BYTES),
            size: BYTES.len() as u64,
            mode: None,
        }],
    );

    assert!(take_late_warnings().is_empty());
    let outcome = restore.run(&wanted, None).unwrap();
    assert_eq!(outcome.written, ["file"]);
    restore.assert_complete();
    assert_eq!(fs::read(restore.tree.join("file")).unwrap(), BYTES);
    let warnings = take_late_warnings();
    let [LateWarning::Typed(warning)] = warnings.as_slice() else {
        panic!("expected one typed warning, got {warnings:?}");
    };
    assert_eq!(warning.code, "restore/intent-not-durable");
    assert_eq!(warning.detail.get("cause"), Some(&JsonValue::from("EIO")));
    assert!(warning.message.contains("may not survive a crash"));
    assert!(warning.message.contains("--continue"));
}

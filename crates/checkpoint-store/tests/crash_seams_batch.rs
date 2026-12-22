//! Batched-durability crash proofs (harness = false: this binary is also the
//! crash child). A FILES save publishes its blobs through
//! `Publisher::with_batch` (stage without fsync -> fsync all -> rename all ->
//! fsync each touched shard once) and only THEN publishes the manifest and
//! the record. Each case spawns this executable as a real save, kills it at
//! one batch boundary (SIGKILL, no destructors), and asserts from the
//! wreckage, through read-side checks only:
//!
//! - the crash-safety law: NO record (and no manifest) exists at any batch
//!   boundary, because the commit point is published only after every blob is
//!   durable at its address;
//! - NO torn object: every file under `objects/` hashes to its own name;
//! - per boundary: before the rename barrier the blobs are only staged files
//!   in `tmp/` and `objects/` is empty; after it the blobs are whole at their
//!   addresses and `tmp/` holds nothing;
//! - RECOVERY: a plain unarmed save of the same tree on the wreckage
//!   completes, mints exactly one record, every object verifies, and GC
//!   planning accepts the store;
//! - the record boundary itself (`save:record-written-head-unmoved` through
//!   the same journey): a complete record AND every blob durable beside it.
//!
//! The four batch seam names are `checkpoint_store::seam::BATCH_CRASH_POINTS`;
//! the executed proofs here must equal that slice exactly.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_format::{sha256_hex, JsonValue};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney};
use checkpoint_store::{init_store_legacy_loose, Publisher};

const FIXED_MS: u64 = 1_787_000_000_000;

/// The project tree: three distinct files (three blobs).
const TREE: &[(&str, &str)] = &[
    ("a.txt", "alpha batch payload\n"),
    ("b.txt", "bravo batch payload\n"),
    ("sub/c.txt", "charlie batch payload\n"),
];

fn clock() -> String {
    "2026-08-17T20:53:20.000Z".to_string()
}

fn seed_project(project: &Path) {
    for (rel, body) in TREE {
        let path = project.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

/// The crash child: init (idempotent) and run one FILES save journey.
fn journey_probe(store: &Path, project: &Path) {
    if let Err(err) = init_store_legacy_loose(store, "proj", "root", || FIXED_MS) {
        eprintln!("probe init failed: {err}");
        std::process::exit(2);
    }
    let publisher = match Publisher::open(store) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("probe open failed: {err}");
            std::process::exit(2);
        }
    };
    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: "proj",
        root_id: "root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: project.to_path_buf(),
            request: CaptureRequest {
                store_root: Some(store.to_path_buf()),
                ..Default::default()
            },
        }),
        env: None,
        state: None,
        parent: None,
    };
    if let Err(err) = save_journey(&mut journey) {
        eprintln!("probe save failed: {err}");
        std::process::exit(3);
    }
}

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-batch-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        seed_project(&path.join("proj"));
        TempRoot(path)
    }
    fn store(&self) -> PathBuf {
        self.0.join("store")
    }
    fn project(&self) -> PathBuf {
        self.0.join("proj")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn run_probe(root: &TempRoot, envs: &[(&str, &str)]) -> (std::process::ExitStatus, String) {
    let exe = std::env::current_exe().expect("current test executable");
    let output = Command::new(exe)
        .arg("--journey-probe")
        .arg(root.store())
        .arg(root.project())
        .envs(envs.to_vec())
        .output()
        .expect("spawn probe");
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

fn armed(seam: &str) -> [(&str, &str); 2] {
    [
        ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
        ("CHECKPOINT_CRASH_AT", seam),
    ]
}

static PROVEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn assert_killed_at(seam: &str, status: std::process::ExitStatus, stdout: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(9),
            "probe must die by SIGKILL at {seam}, got {status}"
        );
    }
    #[cfg(not(unix))]
    let _ = status;
    assert_eq!(
        stdout.trim(),
        format!("CRASH-POINT {seam}"),
        "the synchronous announce marker must be the last stdout"
    );
    PROVEN.lock().unwrap().push(seam.to_string());
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out
}

/// Every object file hashes to its own name: no torn object, ever.
fn assert_no_torn_objects(store: &Path) {
    for object in files_under(&store.join("objects")) {
        let name = object.file_name().unwrap().to_string_lossy().into_owned();
        let bytes = std::fs::read(&object).unwrap();
        assert_eq!(sha256_hex(&bytes), name, "torn object {object:?}");
    }
}

fn object_count(store: &Path) -> usize {
    files_under(&store.join("objects")).len()
}

fn tmp_count(store: &Path) -> usize {
    std::fs::read_dir(store.join("tmp")).map_or(0, |d| d.count())
}

fn record_count(store: &Path) -> usize {
    RecordStoreReader::new(store.join("records"))
        .list_ids()
        .expect("records dir readable")
        .len()
}

/// The blobs' own addresses, recomputed from the tree.
fn blob_addresses(store: &Path) -> Vec<PathBuf> {
    TREE.iter()
        .map(|(_, body)| {
            let h = sha256_hex(body.as_bytes());
            store.join(format!("objects/{}/{h}", &h[..2]))
        })
        .collect()
}

/// Recovery: an unarmed save of the same tree on the wreckage completes,
/// mints exactly one record, leaves 3 blobs + 1 manifest all verifying, and
/// the store still plans a GC.
fn recover_and_verify(root: &TempRoot, seam: &str) {
    let (status, stdout) = run_probe(root, &[]);
    assert!(status.success(), "{seam}: recovery save failed: {status}");
    assert!(
        !stdout.contains("CRASH-POINT"),
        "{seam}: unarmed fires nothing"
    );
    let store = root.store();
    assert_eq!(record_count(&store), 1, "{seam}: exactly one record");
    assert_eq!(object_count(&store), 4, "{seam}: 3 blobs + manifest");
    assert_no_torn_objects(&store);
    for address in blob_addresses(&store) {
        assert!(address.is_file(), "{seam}: blob {address:?} missing");
    }
    let plan = checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
        root: store,
        consented: false,
        project_id: None,
    });
    assert!(plan.is_ok(), "{seam}: GC planning refused: {plan:?}");
}

/// Death BEFORE any blob is renamed into place (staged-unsynced,
/// synced-unrenamed): objects/ empty, every blob only staged in tmp/.
fn death_before_rename(seam: &'static str) -> Result<(), String> {
    let root = TempRoot::new("pre-rename");
    let (status, stdout) = run_probe(&root, &armed(seam));
    assert_killed_at(seam, status, &stdout);
    let store = root.store();
    assert_eq!(object_count(&store), 0, "{seam}: no object at any address");
    assert_eq!(
        tmp_count(&store),
        TREE.len(),
        "{seam}: blobs only staged in tmp/"
    );
    assert_eq!(record_count(&store), 0, "{seam}: no record");
    recover_and_verify(&root, seam);
    Ok(())
}

/// Death AFTER the renames (renamed-dirs-unsynced, dirs-synced): the blobs
/// are whole at their addresses, tmp/ holds nothing, and STILL no manifest and
/// no record - the commit point waits for the directory barrier.
fn death_after_rename(seam: &'static str) -> Result<(), String> {
    let root = TempRoot::new("post-rename");
    let (status, stdout) = run_probe(&root, &armed(seam));
    assert_killed_at(seam, status, &stdout);
    let store = root.store();
    assert_eq!(
        object_count(&store),
        TREE.len(),
        "{seam}: exactly the blobs"
    );
    assert_no_torn_objects(&store);
    for address in blob_addresses(&store) {
        assert!(address.is_file(), "{seam}: blob {address:?} missing");
    }
    assert_eq!(tmp_count(&store), 0, "{seam}: staging names consumed");
    assert_eq!(
        record_count(&store),
        0,
        "{seam}: no record before the blobs are durable"
    );
    // The orphan blobs are inert to a GC plan.
    let plan = checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
        root: store.clone(),
        consented: false,
        project_id: None,
    });
    assert!(plan.is_ok(), "{seam}: GC planning refused: {plan:?}");
    recover_and_verify(&root, seam);
    Ok(())
}

/// The record boundary of the SAME journey: a complete record, and every blob
/// plus the manifest durable beside it (the law's other side).
fn death_after_record() -> Result<(), String> {
    let seam = "save:record-written-head-unmoved";
    let root = TempRoot::new("record");
    let (status, stdout) = run_probe(&root, &armed(seam));
    // Registered in crash_seams.rs's slice, not this suite's.
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(9));
    }
    #[cfg(not(unix))]
    let _ = status;
    assert_eq!(stdout.trim(), format!("CRASH-POINT {seam}"));
    let store = root.store();
    assert_eq!(record_count(&store), 1);
    assert_eq!(object_count(&store), 4, "3 blobs + manifest");
    assert_no_torn_objects(&store);
    for address in blob_addresses(&store) {
        assert!(
            address.is_file(),
            "blob {address:?} missing under a visible record"
        );
    }
    assert_eq!(tmp_count(&store), 0);
    Ok(())
}

/// A save whose tree has nothing new WRITES no object: the three write
/// barriers (stage, sync, rename) never fire even when armed, and the second
/// save is a pure dedup. The fourth, `dirs-synced`, is the directory barrier
/// and does fire: see [`dedup_only_save_syncs_the_directories_it_relies_on`].
fn dedup_save_fires_no_batch_seam() -> Result<(), String> {
    let root = TempRoot::new("dedup");
    let (status, _) = run_probe(&root, &[]);
    assert!(status.success());
    for seam in checkpoint_store::seam::BATCH_CRASH_POINTS {
        if *seam == "save:batch-dirs-synced-record-unwritten" {
            continue;
        }
        let (status, stdout) = run_probe(&root, &armed(seam));
        assert!(
            status.success(),
            "{seam}: nothing new, nothing to batch: {status}"
        );
        assert!(!stdout.contains("CRASH-POINT"), "{seam}: must not fire");
    }
    Ok(())
}

/// A save that only DEDUPS still relies on objects some earlier process
/// wrote, and that process may have died between renaming them and syncing
/// their directory. The save must therefore reach the directory barrier
/// (every shard directory it relied on fsynced) before it publishes a record.
/// The seam fires AT that barrier, so an armed second save must die there,
/// with the first save's single record untouched and no second one written.
fn dedup_only_save_syncs_the_directories_it_relies_on() -> Result<(), String> {
    let seam = "save:batch-dirs-synced-record-unwritten";
    let root = TempRoot::new("dedup-dirs");
    let (status, _) = run_probe(&root, &[]);
    assert!(status.success());
    assert_eq!(record_count(&root.store()), 1);
    let (status, stdout) = run_probe(&root, &armed(seam));
    // Not registered in PROVEN: the seam is already proven by the
    // death-after-rename case; this is a second window onto the same name.
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(9),
            "a dedup-only save must reach the directory barrier, got {status}"
        );
    }
    #[cfg(not(unix))]
    let _ = status;
    assert_eq!(stdout.trim(), format!("CRASH-POINT {seam}"));
    assert_eq!(
        record_count(&root.store()),
        1,
        "no record before the barrier"
    );
    Ok(())
}

/// Unarmed production fires no batch seam and completes.
fn unarmed_fires_nothing() -> Result<(), String> {
    for seam in checkpoint_store::seam::BATCH_CRASH_POINTS {
        let root = TempRoot::new("unarmed");
        let (status, stdout) = run_probe(&root, &[("CHECKPOINT_CRASH_AT", seam)]);
        assert!(
            status.success(),
            "{seam}: unarmed run must complete: {status}"
        );
        assert!(!stdout.contains("CRASH-POINT"));
        assert_eq!(record_count(&root.store()), 1);
    }
    Ok(())
}

fn executed_equals_declared() -> Result<(), String> {
    let mut executed = PROVEN.lock().unwrap().clone();
    executed.sort();
    let mut declared: Vec<String> = checkpoint_store::seam::BATCH_CRASH_POINTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    declared.sort();
    assert_eq!(
        executed, declared,
        "executed kill proofs == BATCH_CRASH_POINTS"
    );
    // Every batch name is a registered crash point.
    for name in checkpoint_store::seam::BATCH_CRASH_POINTS {
        assert!(checkpoint_store::seam::CRASH_POINTS.contains(name));
    }
    let _ = JsonValue::Null;
    Ok(())
}

fn main() {
    // SIGKILL, not abort(): no crash reporter that a holder scan running
    // beside this suite could not inspect.
    checkpoint_format::seam::set_crash_death(checkpoint_fs::process::die_without_core);
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 && args[1] == "--journey-probe" {
        journey_probe(Path::new(&args[2]), Path::new(&args[3]));
        return;
    }

    type Case = (&'static str, fn() -> Result<(), String>);
    let cases: Vec<Case> = vec![
        (
            "batch staged-unsynced (death before any fsync/rename)",
            || death_before_rename("save:batch-staged-unsynced"),
        ),
        (
            "batch synced-unrenamed (files durable, none visible)",
            || death_before_rename("save:batch-synced-unrenamed"),
        ),
        (
            "batch renamed-dirs-unsynced (blobs whole, no record)",
            || death_after_rename("save:batch-renamed-dirs-unsynced"),
        ),
        (
            "batch dirs-synced-record-unwritten (all durable, no record)",
            || death_after_rename("save:batch-dirs-synced-record-unwritten"),
        ),
        (
            "record published (blobs durable beside a visible record)",
            death_after_record,
        ),
        (
            "dedup-only save fires no batch seam",
            dedup_save_fires_no_batch_seam,
        ),
        (
            "dedup-only save syncs the directories it relies on",
            dedup_only_save_syncs_the_directories_it_relies_on,
        ),
        (
            "unarmed production fires no batch seam",
            unarmed_fires_nothing,
        ),
        (
            "executed proofs equal the declared batch slice",
            executed_equals_declared,
        ),
    ];

    let mut failures = 0;
    for (name, case) in cases {
        print!("{name}: ");
        match std::panic::catch_unwind(case) {
            Ok(Ok(())) => println!("ok"),
            Ok(Err(reason)) => {
                println!("FAILED\n  {reason}");
                failures += 1;
            }
            Err(_) => {
                println!("FAILED (assertion)");
                failures += 1;
            }
        }
    }
    if failures > 0 {
        eprintln!("{failures} batch crash-seam case(s) failed");
        std::process::exit(1);
    }
}

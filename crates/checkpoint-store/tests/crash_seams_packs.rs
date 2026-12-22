//! Pack crash proofs (harness = false: this binary is also the crash child).
//!
//! A FILES save in a 2.x store streams its small blobs into ONE pack under
//! `tmp/`, then fsyncs it, renames it no-replace into `objects/pack/`, and
//! fsyncs the directory, all before the manifest or record is published.
//! Each case spawns this executable as a real save, kills it at one pack
//! boundary (SIGKILL, no destructors), and asserts from the wreckage:
//!
//! - the crash-safety law: NO record exists at any pack boundary;
//! - before the rename the pack is only a staged file in `tmp/` and
//!   `objects/pack/` holds nothing; after it, one whole pack that loads
//!   strictly and whose every entry rehashes, `tmp/` empty;
//! - RECOVERY: a plain unarmed save of the same tree completes, mints
//!   exactly one record, every blob reads back, GC planning accepts the
//!   store;
//! - the merge windows: with the trigger crossed, a death after the merged
//!   pack is durable leaves duplicates (inputs still present, every object
//!   readable); a death after the inputs are unlinked leaves only the merged
//!   pack; the next merge cleans up either way.
//!
//! The pack seam names are `checkpoint_store::seam::PACK_CRASH_POINTS`; the
//! executed proofs here must equal that slice exactly.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_cas::pack::PACK_MERGE_TRIGGER;
use checkpoint_cas::BlobReader;
use checkpoint_format::{layout, sha256_hex, ContentHash};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney};
use checkpoint_store::{init_store, Publisher};

const FIXED_MS: u64 = 1_787_000_000_000;

const TREE: &[(&str, &str)] = &[
    ("a.txt", "alpha pack payload\n"),
    ("b.txt", "bravo pack payload\n"),
    ("sub/c.txt", "charlie pack payload\n"),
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

/// The save crash child.
fn journey_probe(store: &Path, project: &Path) {
    if let Err(err) = init_store(store, "proj", "root", || FIXED_MS) {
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

fn merge_payload(i: usize) -> Vec<u8> {
    format!("merge-probe object {i}\n").into_bytes()
}

/// The merge crash child: `batches` batches of three objects each. The
/// trigger is crossed by the batch numbered PACK_MERGE_TRIGGER.
fn merge_probe(store: &Path, from: usize, to: usize) {
    if let Err(err) = init_store(store, "proj", "root", || FIXED_MS) {
        eprintln!("probe init failed: {err}");
        std::process::exit(2);
    }
    let publisher = Publisher::open(store).expect("open");
    for b in from..to {
        let result = publisher.with_batch(|batch| {
            for i in 0..3 {
                batch.publish_bytes("files", &merge_payload(b * 3 + i))?;
            }
            Ok(())
        });
        if let Err(err) = result {
            eprintln!("probe batch failed: {err}");
            std::process::exit(3);
        }
        // A batch never merges (it holds no lock); the save that publishes
        // the record does, under its lock. Stand in for that save.
        let merged =
            checkpoint_store::with_lock(store, "save", |lock| publisher.consolidate_packs(lock));
        if let Err(err) = merged {
            eprintln!("probe merge failed: {err}");
            std::process::exit(3);
        }
    }
}

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-packs-{tag}-{}-{}",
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

fn run(args: &[String], envs: &[(&str, &str)]) -> (std::process::ExitStatus, String) {
    let exe = std::env::current_exe().expect("current test executable");
    let output = Command::new(exe)
        .args(args)
        .envs(envs.to_vec())
        .output()
        .expect("spawn probe");
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

fn run_journey(root: &TempRoot, envs: &[(&str, &str)]) -> (std::process::ExitStatus, String) {
    run(
        &[
            "--journey-probe".into(),
            root.store().display().to_string(),
            root.project().display().to_string(),
        ],
        envs,
    )
}

fn run_merge(
    root: &TempRoot,
    from: usize,
    to: usize,
    envs: &[(&str, &str)],
) -> (std::process::ExitStatus, String) {
    run(
        &[
            "--merge-probe".into(),
            root.store().display().to_string(),
            from.to_string(),
            to.to_string(),
        ],
        envs,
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

fn pack_files(store: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = match std::fs::read_dir(store.join("objects/pack")) {
        Ok(dir) => dir.flatten().map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    };
    out.sort();
    out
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

fn reader(store: &Path) -> BlobReader {
    BlobReader::new(&layout(store))
}

fn hash(bytes: &[u8]) -> ContentHash {
    ContentHash::new(sha256_hex(bytes)).unwrap()
}

/// Every pack loads strictly (a torn or checksum-failing pack would be
/// reported unreadable) and every entry rehashes to its address.
fn assert_packs_whole(store: &Path) {
    let reader = reader(store);
    let set = reader.pack_set().expect("pack dir lists");
    assert!(
        set.unreadable.is_empty(),
        "unreadable packs: {:?}",
        set.unreadable
    );
    assert_eq!(set.packs().len(), pack_files(store).len());
    for pack in set.packs() {
        for entry in &pack.index.entries {
            let bytes = pack.read_entry(entry).unwrap();
            assert_eq!(
                sha256_hex(&bytes),
                checkpoint_cas::pack::hex_from_raw(&entry.hash),
                "torn pack entry"
            );
        }
    }
}

fn assert_blobs_readable(store: &Path, seam: &str) {
    let reader = reader(store);
    for (_, body) in TREE {
        assert_eq!(
            reader.read_bytes(&hash(body.as_bytes())).unwrap(),
            body.as_bytes(),
            "{seam}: blob unreadable"
        );
    }
}

fn recover_and_verify(root: &TempRoot, seam: &str) {
    let (status, stdout) = run_journey(root, &[]);
    assert!(status.success(), "{seam}: recovery save failed: {status}");
    assert!(
        !stdout.contains("CRASH-POINT"),
        "{seam}: unarmed fires nothing"
    );
    let store = root.store();
    assert_eq!(record_count(&store), 1, "{seam}: exactly one record");
    assert_packs_whole(&store);
    assert_blobs_readable(&store, seam);
    let plan = checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
        root: store,
        consented: false,
        project_id: None,
    });
    assert!(plan.is_ok(), "{seam}: GC planning refused: {plan:?}");
}

/// Death BEFORE the pack is renamed into place: `objects/pack/` empty, the
/// pack only staged in `tmp/`, no record.
fn death_before_rename(seam: &'static str) -> Result<(), String> {
    let root = TempRoot::new("pre-rename");
    let (status, stdout) = run_journey(&root, &armed(seam));
    assert_killed_at(seam, status, &stdout);
    let store = root.store();
    assert!(pack_files(&store).is_empty(), "{seam}: no pack visible");
    assert_eq!(tmp_count(&store), 1, "{seam}: the pack is only staged");
    assert_eq!(record_count(&store), 0, "{seam}: no record");
    recover_and_verify(&root, seam);
    Ok(())
}

/// Death AFTER the rename, before the directory fsync: one whole pack, no
/// staging, no record.
fn death_after_rename(seam: &'static str) -> Result<(), String> {
    let root = TempRoot::new("post-rename");
    let (status, stdout) = run_journey(&root, &armed(seam));
    assert_killed_at(seam, status, &stdout);
    let store = root.store();
    assert_eq!(pack_files(&store).len(), 1, "{seam}: exactly one pack");
    assert_packs_whole(&store);
    assert_blobs_readable(&store, seam);
    assert_eq!(tmp_count(&store), 0, "{seam}: staging consumed");
    assert_eq!(
        record_count(&store),
        0,
        "{seam}: no record before the pack is durable"
    );
    recover_and_verify(&root, seam);
    Ok(())
}

fn assert_merge_objects_readable(store: &Path, count: usize, seam: &str) {
    let reader = reader(store);
    for i in 0..count * 3 {
        let bytes = merge_payload(i);
        assert_eq!(
            reader.read_bytes(&hash(&bytes)).unwrap(),
            bytes,
            "{seam}: object {i}"
        );
    }
}

/// The merge windows. 16 batches make 16 packs (no merge); the 17th batch
/// crosses the trigger and the merge dies at `seam`.
fn death_in_merge(seam: &'static str, inputs_remain: bool) -> Result<(), String> {
    let root = TempRoot::new("merge");
    let crossing = PACK_MERGE_TRIGGER + 1;
    let (status, stdout) = run_merge(&root, 0, crossing, &armed(seam));
    assert_killed_at(seam, status, &stdout);
    let store = root.store();
    let packs = pack_files(&store);
    if inputs_remain {
        assert_eq!(
            packs.len(),
            crossing + 1,
            "{seam}: every input plus the merged pack"
        );
    } else {
        assert_eq!(packs.len(), 1, "{seam}: only the merged pack remains");
    }
    assert_packs_whole(&store);
    assert_merge_objects_readable(&store, crossing, seam);
    assert_eq!(tmp_count(&store), 0, "{seam}: no staging left behind");
    // Recovery: one more batch; merging cleans any duplicates up.
    let (status, _) = run_merge(&root, crossing, crossing + 1, &[]);
    assert!(status.success(), "{seam}: recovery batch failed: {status}");
    assert!(pack_files(&store).len() <= PACK_MERGE_TRIGGER);
    assert_packs_whole(&store);
    assert_merge_objects_readable(&store, crossing + 1, seam);
    Ok(())
}

/// A save with nothing new fires no pack seam even when armed.
fn dedup_save_fires_no_pack_seam() -> Result<(), String> {
    let root = TempRoot::new("dedup");
    let (status, _) = run_journey(&root, &[]);
    assert!(status.success());
    let packs = pack_files(&root.store());
    assert_eq!(packs.len(), 1);
    for seam in checkpoint_store::seam::PACK_CRASH_POINTS {
        let (status, stdout) = run_journey(&root, &armed(seam));
        assert!(
            status.success(),
            "{seam}: nothing new, nothing to pack: {status}"
        );
        assert!(!stdout.contains("CRASH-POINT"), "{seam}: must not fire");
    }
    assert_eq!(
        pack_files(&root.store()),
        packs,
        "the second save wrote no pack"
    );
    Ok(())
}

/// A save that only dedups against a pack an earlier process renamed must
/// still fsync `objects/pack/` before it publishes a record: that process may
/// have died before its own directory sync. The batch's directory barrier
/// seam fires there, so an armed second save dies at it.
fn dedup_only_save_syncs_the_pack_directory() -> Result<(), String> {
    let seam = "save:batch-dirs-synced-record-unwritten";
    let root = TempRoot::new("dedup-pack-dir");
    let (status, _) = run_journey(&root, &[]);
    assert!(status.success());
    assert_eq!(pack_files(&root.store()).len(), 1);
    let (status, stdout) = run_journey(&root, &armed(seam));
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
    assert_eq!(record_count(&root.store()), 1, "no second record");
    assert_eq!(pack_files(&root.store()).len(), 1, "no second pack");
    Ok(())
}

fn unarmed_fires_nothing() -> Result<(), String> {
    for seam in checkpoint_store::seam::PACK_CRASH_POINTS {
        let root = TempRoot::new("unarmed");
        let (status, stdout) = run_journey(&root, &[("CHECKPOINT_CRASH_AT", seam)]);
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
    let mut declared: Vec<String> = checkpoint_store::seam::PACK_CRASH_POINTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    declared.sort();
    assert_eq!(
        executed, declared,
        "executed kill proofs == PACK_CRASH_POINTS"
    );
    for name in checkpoint_store::seam::PACK_CRASH_POINTS {
        assert!(checkpoint_store::seam::CRASH_POINTS.contains(name));
    }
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
    if args.len() >= 5 && args[1] == "--merge-probe" {
        merge_probe(
            Path::new(&args[2]),
            args[3].parse().unwrap(),
            args[4].parse().unwrap(),
        );
        return;
    }

    type Case = (&'static str, fn() -> Result<(), String>);
    let cases: Vec<Case> = vec![
        ("pack written-unsynced (death before fsync)", || {
            death_before_rename("save:pack-written-unsynced")
        }),
        ("pack synced-unrenamed (durable but invisible)", || {
            death_before_rename("save:pack-synced-unrenamed")
        }),
        ("pack renamed-dir-unsynced (whole pack, no record)", || {
            death_after_rename("save:pack-renamed-dir-unsynced")
        }),
        ("merge: new pack durable, inputs still present", || {
            death_in_merge("pack:merged-inputs-present", true)
        }),
        ("merge: inputs unlinked, directory unsynced", || {
            death_in_merge("pack:merged-inputs-removed-dir-unsynced", false)
        }),
        (
            "dedup-only save fires no pack seam",
            dedup_save_fires_no_pack_seam,
        ),
        (
            "dedup-only save syncs the pack directory",
            dedup_only_save_syncs_the_pack_directory,
        ),
        (
            "unarmed production fires no pack seam",
            unarmed_fires_nothing,
        ),
        (
            "executed proofs equal the declared pack slice",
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
        eprintln!("{failures} pack crash-seam case(s) failed");
        std::process::exit(1);
    }
}

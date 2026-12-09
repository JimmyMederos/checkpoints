//! Real-process proofs for every irreversible GC boundary. Each child is
//! killed by the production crash protocol; the parent inspects the durable
//! prefix through a cold reopen and then proves a fresh re-mark can resume.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use checkpoint_store::{garbage_collect, GcRequest, GC_CRASH_POINTS};

const CLOCK: &str = "4102444800000";

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn fixture(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "checkpoint-gc-crash-{label}-{}-{}-{}",
        std::process::id(),
        {
            // The clock alone is not unique (a coarse Windows timer gives two
            // parallel tests the same reading); this counter is.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        },
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../checkpoint-conformance/fixtures/full-lanes"),
        &root,
    );
    root
}

fn add_garbage(root: &Path, records: usize, blobs: usize) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut record_paths = Vec::new();
    let mut blob_paths = Vec::new();
    for index in 0..records {
        let source = std::fs::read_dir(root.join("records"))
            .unwrap()
            .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
            .next()
            .unwrap()
            .unwrap()
            .path();
        let checkpoint_format::JsonValue::Object(mut record) =
            checkpoint_format::parse_json(&std::fs::read_to_string(source).unwrap()).unwrap()
        else {
            unreachable!()
        };
        record.remove("id");
        record.remove("integrity");
        record.set("parents", checkpoint_format::JsonValue::Array(Vec::new()));
        record.set(
            "short_serial",
            checkpoint_format::JsonValue::from(format!("gc-orphan-{index}")),
        );
        record.set(
            "gc_orphan_nonce",
            checkpoint_format::JsonValue::Int(index as i64 + 1),
        );
        let id = checkpoint_format::records::compute_id(&record).unwrap();
        record.set("id", checkpoint_format::JsonValue::from(id.clone()));
        let integrity = checkpoint_format::records::compute_integrity(&record).unwrap();
        record.set("integrity", checkpoint_format::JsonValue::from(integrity));
        let path = root
            .join("records")
            .join(id.shard())
            .join(format!("{id}.json"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(record)).unwrap(),
        )
        .unwrap();
        record_paths.push(path);
    }
    for index in 0..blobs {
        let bytes = format!("orphan blob {index}\n");
        let id = checkpoint_format::sha256_hex(bytes.as_bytes());
        let path = root.join("objects").join(&id[..2]).join(id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        blob_paths.push(path);
    }
    (record_paths, blob_paths)
}

fn run_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root.join("gc")) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect()
}

fn probe(root: &Path) {
    if std::env::var_os("CHECKPOINT_RS_NOW_MS").is_none() {
        std::env::set_var("CHECKPOINT_RS_NOW_MS", CLOCK);
    }
    let _ = garbage_collect(GcRequest {
        root: root.to_path_buf(),
        consented: true,
        project_id: None,
    });
    panic!("armed GC probe returned instead of aborting");
}

fn resume(root: &Path, old_run: &Path) {
    std::env::remove_var("CHECKPOINT_ALLOW_CRASH_POINTS");
    std::env::remove_var("CHECKPOINT_CRASH_AT");
    std::env::set_var("CHECKPOINT_RS_NOW_MS", CLOCK);
    garbage_collect(GcRequest {
        root: root.to_path_buf(),
        consented: true,
        project_id: None,
    })
    .unwrap();
    assert!(old_run.join("done.json").is_file());
}

fn one_case(seam: &str, scale: usize) {
    let root = fixture(&format!("{}-{scale}", seam.replace(':', "-")));
    let (record_count, blob_count) = match seam {
        "gc:blob-deleted-index-unwritten" => (0, scale),
        _ => (scale, scale),
    };
    let (records, blobs) = add_garbage(&root, record_count, blob_count);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", seam)
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .output()
        .unwrap();
    assert!(!output.status.success(), "{seam} must kill the child");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("CRASH-POINT {seam}")),
        "{seam}: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let runs = run_dirs(&root);
    assert_eq!(runs.len(), 1, "{seam}");
    let run = &runs[0];
    assert!(run.join("decisions.jsonl").is_file(), "{seam}");
    assert!(!run.join("done.json").exists(), "{seam}");
    match seam {
        "gc:receipts-written-nothing-swept" => {
            assert!(records.iter().chain(&blobs).all(|path| path.exists()));
            assert!(!run.join("swept.jsonl").exists());
        }
        "gc:records-deleted-blobs-pending" => {
            assert!(records.iter().all(|path| !path.exists()));
            assert!(blobs.iter().all(|path| path.exists()));
        }
        "gc:blob-deleted-index-unwritten" => {
            assert_eq!(blobs.iter().filter(|path| !path.exists()).count(), 1);
            assert!(!run.join("swept.jsonl").exists());
        }
        "gc:sweep-done-run-unclosed" => {
            assert!(records.iter().chain(&blobs).all(|path| !path.exists()));
            assert_eq!(
                std::fs::read_to_string(run.join("swept.jsonl"))
                    .unwrap()
                    .lines()
                    .count(),
                records.len() + blobs.len()
            );
        }
        other => panic!("unreviewed seam {other}"),
    }
    resume(&root, run);
    assert!(
        records.iter().chain(&blobs).all(|path| !path.exists()),
        "{seam}: survivors after resume: {:?}",
        records
            .iter()
            .chain(&blobs)
            .filter(|path| path.exists())
            .collect::<Vec<_>>()
    );
    std::fs::remove_dir_all(root).unwrap();
}

fn transition_kill_case(scale: usize) {
    let root = fixture(&format!("transition-{scale}"));
    let (records, blobs) = add_garbage(&root, scale, scale);
    let signal = root.with_extension("transition-signal");
    let release = root.with_extension("transition-release");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", "gc:transition-staged-before-unlink")
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "transition pause did not engage");
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    let runs = run_dirs(&root);
    assert_eq!(runs.len(), 1);
    let old_run = &runs[0];
    let staged: Vec<PathBuf> = std::fs::read_dir(old_run.join("removals"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        records
            .iter()
            .chain(&blobs)
            .filter(|path| !path.exists())
            .count(),
        1
    );
    resume(&root, old_run);
    assert!(records.iter().chain(&blobs).all(|path| !path.exists()));
    assert!(std::fs::read_dir(old_run.join("removals"))
        .unwrap()
        .next()
        .is_some());
    let _ = std::fs::remove_file(signal);
    std::fs::remove_dir_all(root).unwrap();
}

fn recovery_publication_kill_case(scale: usize) {
    let root = fixture(&format!("recovery-publication-{scale}"));
    let run = "interrupted-recovery";
    let run_dir = root.join("gc").join(run);
    std::fs::create_dir_all(run_dir.join("removals")).unwrap();
    let canonical: Vec<PathBuf> = std::fs::read_dir(root.join("objects"))
        .unwrap()
        .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
        .take(scale)
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(canonical.len(), scale);
    let mut decisions = String::new();
    let mut expected = Vec::new();
    for path in &canonical {
        let id = path.file_name().unwrap().to_str().unwrap();
        expected.push((path.clone(), std::fs::read(path).unwrap()));
        let row = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
            ("verdict", checkpoint_format::JsonValue::from("collectable")),
            ("kind", checkpoint_format::JsonValue::from("blob")),
            ("id", checkpoint_format::JsonValue::from(id)),
        ]));
        decisions.push_str(&checkpoint_format::stringify_plain_json(&row).unwrap());
        decisions.push('\n');
        std::fs::rename(path, run_dir.join("removals").join(format!("blob-{id}"))).unwrap();
    }
    std::fs::write(run_dir.join("decisions.jsonl"), decisions).unwrap();
    let signal = root.with_extension("recovery-signal");
    let release = root.with_extension("recovery-release");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", "gc:recovery-target-published")
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !signal.exists() {
        assert!(
            Instant::now() < deadline,
            "recovery publication pause did not engage"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    assert_eq!(canonical.iter().filter(|path| path.exists()).count(), 1);
    resume(&root, &run_dir);
    for (path, bytes) in expected {
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    let _ = std::fs::remove_file(signal);
    std::fs::remove_dir_all(root).unwrap();
}

const TIP: &str = "98415d06c14e0ee2492f8dfb17c09761fbac2a82542db4609cabba0c30b84d5d";

fn write_rescue_heads(root: &Path, count: usize) {
    for index in 0..count {
        let name = format!("pre-main-{index:02}");
        std::fs::write(
            root.join(format!("heads/{name}.json")),
            format!(
                "{{\"checkpoint_id\":\"{TIP}\",\"created_at\":\"2026-02-01T00:00:{index:02}.000Z\",\"forked_from\":\"main\",\"name\":\"{name}\",\"promoted\":false,\"rescue\":true,\"updated_at\":\"2026-02-01T00:00:{index:02}.000Z\"}}"
            ),
        )
        .unwrap();
    }
}

fn rescue_head_files(root: &Path) -> usize {
    std::fs::read_dir(root.join("heads"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("pre-main-")
        })
        .count()
}

fn rows_of(path: &Path) -> Vec<checkpoint_format::JsonObject> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            checkpoint_format::parse_json(line)
                .unwrap()
                .into_object()
                .unwrap()
        })
        .collect()
}

fn killed_probe(root: &Path, seam: &str) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", seam)
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .output()
        .unwrap();
    assert!(!output.status.success(), "{seam} must kill the child");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("CRASH-POINT {seam}")),
        "{seam}: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn plain_resume(root: &Path) {
    std::env::remove_var("CHECKPOINT_ALLOW_CRASH_POINTS");
    std::env::remove_var("CHECKPOINT_CRASH_AT");
    std::env::set_var("CHECKPOINT_RS_NOW_MS", CLOCK);
    garbage_collect(GcRequest {
        root: root.to_path_buf(),
        consented: true,
        project_id: None,
    })
    .unwrap();
}

/// Rescue-head closing killed at each of its two windows; a cold rerun
/// settles the interrupted run's receipts truthfully and finishes the bound.
fn head_close_case(seam: &str, scale: usize) {
    let root = fixture(&format!("{}-{scale}", seam.replace(':', "-")));
    write_rescue_heads(&root, 8 + scale);
    killed_probe(&root, seam);
    let runs = run_dirs(&root);
    assert_eq!(runs.len(), 1, "{seam}");
    let run = &runs[0];
    assert!(!run.join("done.json").exists(), "{seam}");
    let before = rows_of(&run.join("heads.jsonl"));
    let (decisions, progress): (Vec<_>, Vec<_>) = before.iter().partition(|row| {
        row.get("record_type")
            == Some(&checkpoint_format::JsonValue::from(
                "checkpoint-gc-head-decision",
            ))
    });
    // The decisions are durable BEFORE any head is touched, all of them.
    assert_eq!(decisions.len(), scale, "{seam}");
    assert!(progress.is_empty(), "{seam}: no progress row yet");
    let removed_by_crash = match seam {
        "gc:head-decisions-written-none-closed" => 0,
        "gc:head-removed-progress-unwritten" => 1,
        other => panic!("unreviewed seam {other}"),
    };
    assert_eq!(
        rescue_head_files(&root),
        8 + scale - removed_by_crash,
        "{seam}"
    );

    plain_resume(&root);

    // The interrupted run is closed and every decision of it is settled:
    // the removed head as closed, the never-reached ones left in place.
    assert!(run.join("done.json").is_file(), "{seam}");
    let after = rows_of(&run.join("heads.jsonl"));
    let settled: Vec<_> = after
        .iter()
        .filter(|row| {
            row.get("record_type")
                == Some(&checkpoint_format::JsonValue::from(
                    "checkpoint-gc-head-closed",
                ))
        })
        .collect();
    assert_eq!(settled.len(), scale, "{seam}");
    let closed = settled
        .iter()
        .filter(|row| row.get("outcome") == Some(&checkpoint_format::JsonValue::from("closed")))
        .count();
    assert_eq!(closed, removed_by_crash, "{seam}");
    // And the bound holds after the resume: exactly 8 rescue heads remain.
    assert_eq!(rescue_head_files(&root), 8, "{seam}");
    std::fs::remove_dir_all(root).unwrap();
}

/// A finished run directory fabricated the way a real run leaves it.
fn hand_run(root: &Path, index: usize) -> String {
    let run = format!("hand-{index:02}");
    let dir = root.join("gc").join(&run);
    std::fs::create_dir_all(dir.join("removals")).unwrap();
    let blob = format!("hand blob {index}\n");
    let id = checkpoint_format::sha256_hex(blob.as_bytes());
    let row = |record_type: &str, extra: &str| {
        format!(
            "{{\"record_type\":\"{record_type}\",\"run\":\"{run}\",\"kind\":\"blob\",\"id\":\"{id}\",\"bytes\":{}{extra}}}\n",
            blob.len()
        )
    };
    std::fs::write(
        dir.join("decisions.jsonl"),
        row("checkpoint-gc-decision", ",\"verdict\":\"collectable\""),
    )
    .unwrap();
    std::fs::write(
        dir.join("swept.jsonl"),
        row("checkpoint-gc-swept", ",\"present\":true"),
    )
    .unwrap();
    std::fs::write(dir.join("removals").join(format!("blob-{id}")), b"").unwrap();
    std::fs::write(
        dir.join("done.json"),
        format!(
            "{{\"record_type\":\"checkpoint-gc-run\",\"run\":\"{run}\",\"finished_at\":\"2026-03-{:02}T00:00:00.000Z\"}}\n",
            index + 1
        ),
    )
    .unwrap();
    run
}

/// Receipt pruning killed after the ledger row is durable and before the
/// run directory is removed: the rerun neither duplicates the row nor
/// leaves the run behind.
fn overflow_case(scale: usize) {
    let root = fixture(&format!("overflow-{scale}"));
    // 8 + scale - 1 finished runs; the killed run makes 8 + scale, so
    // `scale` overflow runs, the first of which is ledgered then killed.
    let hand: Vec<String> = (0..8 + scale - 1).map(|i| hand_run(&root, i)).collect();
    killed_probe(&root, "gc:overflow-row-written-run-unremoved");
    let ledger = root.join("gc/receipt-overflow.jsonl");
    let rows = rows_of(&ledger);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].get("run"),
        Some(&checkpoint_format::JsonValue::from(hand[0].as_str()))
    );
    assert!(root.join("gc").join(&hand[0]).is_dir(), "not yet removed");
    let first_row = std::fs::read_to_string(&ledger).unwrap();

    plain_resume(&root);

    let after = rows_of(&ledger);
    // Overflow after the resume: (8 + scale - 1) hand + killed + resumed - 8.
    assert_eq!(after.len(), scale + 1);
    assert!(std::fs::read_to_string(&ledger)
        .unwrap()
        .starts_with(&first_row));
    let mut ledgered: Vec<String> = after
        .iter()
        .map(|row| {
            row.get("run")
                .and_then(checkpoint_format::JsonValue::as_str)
                .unwrap()
                .to_string()
        })
        .collect();
    let mut expected: Vec<String> = hand[..scale + 1].to_vec();
    ledgered.sort();
    expected.sort();
    assert_eq!(
        ledgered, expected,
        "each overflow run ledgered exactly once"
    );
    for run in &expected {
        assert!(!root.join("gc").join(run).exists(), "{run} removed");
    }
    assert_eq!(run_dirs(&root).len(), 8);
    std::fs::remove_dir_all(root).unwrap();
}

/// A pack of `scale` old orphan blobs plus one object that is reachable
/// (a copy of a loose blob the fixture's records reference), written into
/// `objects/pack/`. Returns (pack path, orphan ids, survivor id).
fn add_packed_garbage(root: &Path, scale: usize) -> (PathBuf, Vec<String>, String) {
    let survivor_path = std::fs::read_dir(root.join("objects"))
        .unwrap()
        .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
        .next()
        .unwrap()
        .unwrap()
        .path();
    let survivor_bytes = std::fs::read(&survivor_path).unwrap();
    let survivor = checkpoint_format::sha256_hex(&survivor_bytes);
    let orphans: Vec<Vec<u8>> = (0..scale)
        .map(|i| format!("packed orphan {i}\n").into_bytes())
        .collect();
    let mut objects: Vec<(&[u8], u64)> = orphans.iter().map(|o| (o.as_slice(), 1_000)).collect();
    objects.push((survivor_bytes.as_slice(), 1_000));
    let (bytes, name) = checkpoint_cas::pack::encode_pack(&objects);
    std::fs::create_dir_all(root.join("objects/pack")).unwrap();
    let path = root.join(format!("objects/pack/{name}.pack"));
    std::fs::write(&path, bytes).unwrap();
    let ids = orphans
        .iter()
        .map(|o| checkpoint_format::sha256_hex(o))
        .collect();
    (path, ids, survivor)
}

fn pack_files(root: &Path) -> Vec<PathBuf> {
    match std::fs::read_dir(root.join("objects/pack")) {
        Ok(dir) => dir.flatten().map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    }
}

fn readable(root: &Path, id: &str) -> bool {
    let reader = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(root));
    reader
        .read_bytes(&checkpoint_format::ContentHash::new(id).unwrap())
        .is_ok()
}

/// The pack rewrite windows of GC: kill at each, inspect the durable
/// prefix, resume cold, and prove the orphans are gone and the survivor is
/// still served.
fn pack_case(seam: &str, scale: usize) {
    let root = fixture(&format!("{}-{scale}", seam.replace(':', "-")));
    let (old_pack, orphans, survivor) = add_packed_garbage(&root, scale);
    killed_probe(&root, seam);
    let runs = run_dirs(&root);
    assert_eq!(runs.len(), 1, "{seam}");
    let run = &runs[0];
    assert!(run.join("decisions.jsonl").is_file(), "{seam}");
    assert!(
        run.join("packs.jsonl").is_file(),
        "{seam}: packs named first"
    );
    assert!(!run.join("done.json").exists(), "{seam}");
    let old_name = old_pack.file_name().unwrap().to_string_lossy().into_owned();
    let stranded = run
        .join("removals")
        .join(format!("pack-{}", old_name.trim_end_matches(".pack")));
    match seam {
        "gc:pack-replacements-durable-old-present" => {
            assert!(old_pack.exists(), "{seam}: old pack untouched");
            assert_eq!(pack_files(&root).len(), 2, "{seam}: replacement durable");
            assert!(!stranded.exists());
            assert!(orphans.iter().all(|id| readable(&root, id)));
        }
        "gc:pack-old-staged-unfinished" => {
            assert!(!old_pack.exists(), "{seam}: old pack moved out");
            assert_eq!(pack_files(&root).len(), 1, "{seam}: only the replacement");
            assert!(std::fs::metadata(&stranded).unwrap().len() > 0, "{seam}");
        }
        "gc:pack-old-removed-rows-unwritten" => {
            assert!(!old_pack.exists());
            assert_eq!(pack_files(&root).len(), 1);
            assert_eq!(std::fs::metadata(&stranded).unwrap().len(), 0, "{seam}");
            assert!(!run.join("swept.jsonl").exists());
        }
        other => panic!("unreviewed seam {other}"),
    }
    // The survivor is served at every prefix.
    assert!(readable(&root, &survivor), "{seam}: survivor unreadable");
    resume(&root, run);
    assert!(
        orphans.iter().all(|id| !readable(&root, id)),
        "{seam}: orphans survived the resume"
    );
    assert!(readable(&root, &survivor), "{seam}: survivor lost");
    // Exactly one pack remains and it holds only what survived.
    let packs = pack_files(&root);
    assert_eq!(packs.len(), 1, "{seam}: {packs:?}");
    let reader = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&root));
    let set = reader.pack_set().unwrap();
    assert_eq!(set.object_count(), 1, "{seam}");
    std::fs::remove_dir_all(root).unwrap();
}

/// A child GC paused at `gc:transition-staged-before-unlink` and killed
/// there: the one object it moved out is stranded in its run's `removals/`.
fn kill_at_transition(root: &Path, tag: &str) {
    let signal = root.with_extension(format!("{tag}-signal"));
    let release = root.with_extension(format!("{tag}-release"));
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", "gc:transition-staged-before-unlink")
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "transition pause did not engage");
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    let _ = std::fs::remove_file(signal);
}

/// H130: two runs killed one after the other. The second recovers the
/// first, re-marks, decides to collect the SAME unreachable objects and is
/// killed before it closes the first, so two pending runs claim one
/// canonical target (and, at the transition window, both hold a stranded
/// copy of it). A cold third run must recover both, close both and finish
/// the collection — never refuse `gc/cannot-assess` forever.
fn double_crash_case(seam: &str, scale: usize) {
    let root = fixture(&format!("double-{}-{scale}", seam.replace(':', "-")));
    let packed = seam.starts_with("gc:pack-");
    let (loose, orphans, survivor) = if packed {
        let (_pack, orphans, survivor) = add_packed_garbage(&root, scale);
        (Vec::new(), orphans, Some(survivor))
    } else {
        let (record_count, blob_count) = match seam {
            "gc:blob-deleted-index-unwritten" => (0, scale + 1),
            _ => (scale, scale),
        };
        let (records, blobs) = add_garbage(&root, record_count, blob_count);
        (records.into_iter().chain(blobs).collect(), Vec::new(), None)
    };
    if seam == "transition" {
        kill_at_transition(&root, "first");
        kill_at_transition(&root, "second");
    } else {
        killed_probe(&root, seam);
        killed_probe(&root, seam);
    }
    let runs = run_dirs(&root);
    assert_eq!(runs.len(), 2, "{seam}: two interrupted runs");
    assert!(
        runs.iter().all(|run| !run.join("done.json").exists()),
        "{seam}: neither run closed"
    );

    plain_resume(&root);

    for run in &runs {
        assert!(run.join("done.json").is_file(), "{seam}: {run:?} closed");
    }
    assert!(
        loose.iter().all(|path| !path.exists()),
        "{seam}: survivors after resume: {:?}",
        loose
            .iter()
            .filter(|path| path.exists())
            .collect::<Vec<_>>()
    );
    assert!(
        orphans.iter().all(|id| !readable(&root, id)),
        "{seam}: orphans survived the resume"
    );
    if let Some(survivor) = survivor {
        assert!(readable(&root, &survivor), "{seam}: survivor lost");
    }
    // And GC is not wedged: a further run succeeds too.
    plain_resume(&root);
    std::fs::remove_dir_all(root).unwrap();
}

/// Issue #66: a crash at `gc:pack-old-removed-rows-unwritten` truncates the old
/// pack before any `swept.jsonl` rows are written. After cold recovery closes
/// the interrupted run, a withheld record naming one of the dropped packed
/// blobs must verify as `retired` (store `intact`), never `damaged` — both
/// while the run directory stays and after receipt retention prunes it into
/// `gc/receipt-overflow.jsonl`.
fn pack_provenance_case() {
    let root = fixture("pack-provenance");
    let (_old_pack, orphans, survivor) = add_packed_garbage(&root, 2);
    let dropped_id = &orphans[0];
    let dropped_len = "packed orphan 0\n".len() as i64;

    // A young unreferenced manifest + record naming `dropped_id`: withheld
    // inside the 1-hour grace window while the old packed blob is collectable.
    let manifest_bytes = format!(
        "{{\"codec_version\":1,\"lane\":\"files\",\"payload\":{{\"captured_at\":\"2026-01-05T00:00:00.000Z\",\"entries\":[{{\"hash\":\"{dropped_id}\",\"kind\":\"file\",\"mode\":420,\"path\":\"orphan.txt\",\"size\":{dropped_len}}}],\"ignore\":{{\"patterns\":[],\"source\":null}},\"root_id\":\"conformance-files-root/full-lanes\",\"skipped\":[]}}}}"
    );
    let manifest_hash = checkpoint_format::sha256_hex(manifest_bytes.as_bytes());
    let manifest_path = root
        .join("objects")
        .join(&manifest_hash[..2])
        .join(&manifest_hash);
    std::fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
    std::fs::write(&manifest_path, manifest_bytes).unwrap();

    let source_record = std::fs::read_dir(root.join("records"))
        .unwrap()
        .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
        .next()
        .unwrap()
        .unwrap()
        .path();
    let checkpoint_format::JsonValue::Object(mut withheld) =
        checkpoint_format::parse_json(&std::fs::read_to_string(source_record).unwrap()).unwrap()
    else {
        unreachable!()
    };
    withheld.remove("id");
    withheld.remove("integrity");
    withheld.set("parents", checkpoint_format::JsonValue::Array(Vec::new()));
    withheld.set(
        "short_serial",
        checkpoint_format::JsonValue::from("withheld-ref"),
    );
    withheld.set(
        "lanes",
        checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([(
            "files",
            checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
                ("codec_version", checkpoint_format::JsonValue::Int(1)),
                (
                    "manifest_hash",
                    checkpoint_format::JsonValue::from(manifest_hash.as_str()),
                ),
            ])),
        )])),
    );
    let withheld_id = checkpoint_format::records::compute_id(&withheld).unwrap();
    withheld.set(
        "id",
        checkpoint_format::JsonValue::from(withheld_id.clone()),
    );
    let integrity = checkpoint_format::records::compute_integrity(&withheld).unwrap();
    withheld.set("integrity", checkpoint_format::JsonValue::from(integrity));
    let withheld_path = root
        .join("records")
        .join(withheld_id.shard())
        .join(format!("{withheld_id}.json"));
    std::fs::create_dir_all(withheld_path.parent().unwrap()).unwrap();
    std::fs::write(
        &withheld_path,
        checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(withheld)).unwrap(),
    )
    .unwrap();

    // Clock = current wall time (so the freshly written record/manifest are
    // inside the 1-hour grace window, while packed orphans at 1_000 ms are old).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let now_str = now_ms.to_string();

    let key = checkpoint_integrity::envelope::StaticKeyProvider::new().insert(
        "conformance-key",
        "1",
        &[0x03; 32],
    );
    let before = checkpoint_integrity::verify_store(
        &checkpoint_history::StoreReader::new(&root),
        Some(&key),
        true,
        || now_ms as f64,
    )
    .unwrap();
    assert_eq!(
        before
            .as_object()
            .unwrap()
            .get("state")
            .and_then(checkpoint_format::JsonValue::as_str),
        Some("intact"),
        "store starts intact: {before:?}"
    );

    // Crash after truncating the old pack and before writing swept.jsonl rows.
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "gc:pack-old-removed-rows-unwritten")
        .env("CHECKPOINT_RS_NOW_MS", &now_str)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("CRASH-POINT gc:pack-old-removed-rows-unwritten"));
    let runs = run_dirs(&root);
    assert_eq!(runs.len(), 1);
    let crashed_run = &runs[0];
    assert!(!crashed_run.join("swept.jsonl").exists());

    // Cold recovery closes the interrupted run.
    std::env::remove_var("CHECKPOINT_ALLOW_CRASH_POINTS");
    std::env::remove_var("CHECKPOINT_CRASH_AT");
    std::env::set_var("CHECKPOINT_RS_NOW_MS", &now_str);
    garbage_collect(GcRequest {
        root: root.clone(),
        consented: true,
        project_id: None,
    })
    .unwrap();
    assert!(crashed_run.join("done.json").is_file());
    assert!(withheld_path.is_file(), "withheld record stayed on disk");
    assert!(readable(&root, &survivor), "survivor stayed readable");
    assert!(!readable(&root, dropped_id), "dropped orphan is gone");

    // Verify must explain the missing blob referenced by the withheld record
    // as retired (overall store INTACT), never DAMAGED.
    let after = checkpoint_integrity::verify_store(
        &checkpoint_history::StoreReader::new(&root),
        Some(&key),
        true,
        || now_ms as f64,
    )
    .unwrap();
    assert_eq!(
        after
            .as_object()
            .unwrap()
            .get("state")
            .and_then(checkpoint_format::JsonValue::as_str),
        Some("intact"),
        "withheld record's dropped packed blob must be retired, not damaged: {after:?}"
    );
    let findings = after
        .as_object()
        .unwrap()
        .get("findings")
        .and_then(checkpoint_format::JsonValue::as_array)
        .unwrap();
    assert!(
        findings.iter().any(|row| {
            let obj = row.as_object().unwrap();
            obj.get("id").and_then(checkpoint_format::JsonValue::as_str)
                == Some(dropped_id.as_str())
                && obj
                    .get("state")
                    .and_then(checkpoint_format::JsonValue::as_str)
                    == Some("retired")
                && obj
                    .get("gone")
                    .and_then(checkpoint_format::JsonValue::as_str)
                    == Some("retired")
        }),
        "expected retired finding for {dropped_id}: {findings:?}"
    );

    // Run 8 more collections so receipt retention prunes `crashed_run` into
    // `gc/receipt-overflow.jsonl`; provenance must survive pruning too.
    for step in 1..=8u64 {
        let step_ms = now_ms + step * 1_000;
        std::env::set_var("CHECKPOINT_RS_NOW_MS", step_ms.to_string());
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap();
    }
    assert!(
        !crashed_run.exists(),
        "crashed run should be pruned after 8 newer runs"
    );
    let after_prune = checkpoint_integrity::verify_store(
        &checkpoint_history::StoreReader::new(&root),
        Some(&key),
        true,
        || (now_ms + 9_000) as f64,
    )
    .unwrap();
    assert_eq!(
        after_prune
            .as_object()
            .unwrap()
            .get("state")
            .and_then(checkpoint_format::JsonValue::as_str),
        Some("intact"),
        "provenance must survive receipt pruning: {after_prune:?}"
    );
    let findings = after_prune
        .as_object()
        .unwrap()
        .get("findings")
        .and_then(checkpoint_format::JsonValue::as_array)
        .unwrap();
    assert!(
        findings.iter().any(|row| {
            let obj = row.as_object().unwrap();
            obj.get("id").and_then(checkpoint_format::JsonValue::as_str)
                == Some(dropped_id.as_str())
                && obj
                    .get("state")
                    .and_then(checkpoint_format::JsonValue::as_str)
                    == Some("retired")
                && obj
                    .get("gone")
                    .and_then(checkpoint_format::JsonValue::as_str)
                    == Some("receipts-overflowed")
        }),
        "expected receipts-overflowed retired finding for {dropped_id}: {findings:?}"
    );

    std::fs::remove_dir_all(root).unwrap();
}

/// Hard-linked files (such as `cp -al` / `rsync --link-dest` backups) must keep
/// their bytes AND still preserve crash-recovery receipt provenance when GC
/// crashes between finishing a removal transition and writing `swept.jsonl`.
fn hard_linked_crash_provenance_case() {
    use checkpoint_integrity::receipts::{explain_missing_object, StoreFs, GONE_RETIRED};

    // 1. Hard-linked loose blob crashing at `gc:blob-deleted-index-unwritten`.
    let root = fixture("hardlink-loose-crash");
    let (_, blobs) = add_garbage(&root, 0, 1);
    let blob_path = &blobs[0];
    let blob_id = blob_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let blob_bytes = std::fs::read(blob_path).unwrap();
    let backup_dir = root.with_extension("hardlink-backup");
    std::fs::create_dir_all(&backup_dir).unwrap();
    let backup_blob = backup_dir.join("loose-blob");
    std::fs::hard_link(blob_path, &backup_blob).unwrap();

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "gc:blob-deleted-index-unwritten")
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("CRASH-POINT gc:blob-deleted-index-unwritten"));
    assert_eq!(
        std::fs::read(&backup_blob).unwrap(),
        blob_bytes,
        "backup copy must remain intact immediately after crashed GC"
    );

    std::env::remove_var("CHECKPOINT_ALLOW_CRASH_POINTS");
    std::env::remove_var("CHECKPOINT_CRASH_AT");
    std::env::set_var("CHECKPOINT_RS_NOW_MS", CLOCK);
    garbage_collect(GcRequest {
        root: root.clone(),
        consented: true,
        project_id: None,
    })
    .unwrap();
    assert!(!blob_path.exists());
    assert_eq!(
        std::fs::read(&backup_blob).unwrap(),
        blob_bytes,
        "backup copy must remain intact after cold recovery"
    );
    let fs = StoreFs::open(&root);
    assert_eq!(
        explain_missing_object(&fs, &root, "blob", &blob_id).state,
        GONE_RETIRED,
        "hard-linked loose blob swept before crash must reconcile to retired"
    );
    std::fs::remove_dir_all(&backup_dir).unwrap();
    std::fs::remove_dir_all(&root).unwrap();

    // 2. Hard-linked old pack crashing at `gc:pack-old-removed-rows-unwritten`.
    let root = fixture("hardlink-pack-crash");
    let (pack_path, orphans, survivor) = add_packed_garbage(&root, 1);
    let pack_bytes = std::fs::read(&pack_path).unwrap();
    let backup_dir = root.with_extension("hardlink-pack-backup");
    std::fs::create_dir_all(&backup_dir).unwrap();
    let backup_pack = backup_dir.join("old.pack");
    std::fs::hard_link(&pack_path, &backup_pack).unwrap();

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "gc:pack-old-removed-rows-unwritten")
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("CRASH-POINT gc:pack-old-removed-rows-unwritten"));
    assert_eq!(
        std::fs::read(&backup_pack).unwrap(),
        pack_bytes,
        "backup pack copy must remain intact immediately after crashed GC"
    );

    std::env::remove_var("CHECKPOINT_ALLOW_CRASH_POINTS");
    std::env::remove_var("CHECKPOINT_CRASH_AT");
    std::env::set_var("CHECKPOINT_RS_NOW_MS", CLOCK);
    garbage_collect(GcRequest {
        root: root.clone(),
        consented: true,
        project_id: None,
    })
    .unwrap();
    assert!(!pack_path.exists());
    assert!(readable(&root, &survivor));
    assert!(!readable(&root, &orphans[0]));
    assert_eq!(
        std::fs::read(&backup_pack).unwrap(),
        pack_bytes,
        "backup pack copy must remain intact after cold recovery"
    );
    let fs = StoreFs::open(&root);
    assert_eq!(
        explain_missing_object(&fs, &root, "blob", &orphans[0]).state,
        GONE_RETIRED,
        "hard-linked old pack's dropped blob must reconcile to retired"
    );
    std::fs::remove_dir_all(&backup_dir).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--probe") {
        probe(Path::new(args.get(2).expect("probe root")));
        return;
    }
    for seam in GC_CRASH_POINTS {
        for scale in [1, 3] {
            match *seam {
                "gc:head-decisions-written-none-closed" | "gc:head-removed-progress-unwritten" => {
                    head_close_case(seam, scale)
                }
                "gc:overflow-row-written-run-unremoved" => overflow_case(scale),
                "gc:pack-replacements-durable-old-present"
                | "gc:pack-old-staged-unfinished"
                | "gc:pack-old-removed-rows-unwritten" => pack_case(seam, scale),
                _ => one_case(seam, scale),
            }
        }
    }
    for scale in [1, 3] {
        transition_kill_case(scale);
    }
    for scale in [2, 3] {
        recovery_publication_kill_case(scale);
    }
    for seam in [
        "gc:receipts-written-nothing-swept",
        "gc:blob-deleted-index-unwritten",
        "gc:pack-replacements-durable-old-present",
        "gc:pack-old-staged-unfinished",
        "transition",
    ] {
        for scale in [1, 3] {
            double_crash_case(seam, scale);
        }
    }
    pack_provenance_case();
    hard_linked_crash_provenance_case();
    println!("ok - all GC crash prefixes and cold resumes are truthful");
}

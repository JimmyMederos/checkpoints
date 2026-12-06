use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::recover;
use checkpoint_recover::store::{RecordRow, StoreRoot};

#[path = "record_swap.rs"]
mod record_swap;
use record_swap::{Phase, RecordSwap};

use super::common::{self, build_valid_record, files_lanes, put_manifest, put_record, TempDir};
use super::support::{build_store, sentinel_valid_record, SENTINEL};

// ---------------------------------------------------------------------------
// Replacement races: a store component swapped for a symlink between
// discovery and read is contained by no-follow, whichever way the
// interleaving lands.
// ---------------------------------------------------------------------------

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// Atomically place a symlink to `target` at `path` (temp name + rename).
fn place_symlink(target: &Path, path: &Path, tmp: &Path) {
    std::fs::remove_file(tmp).ok();
    if symlink(target, tmp).is_ok() {
        std::fs::rename(tmp, path).ok();
    }
}

/// The attacker: continuously move the real store component aside, plant a
/// symlink to the outside sentinel at its name, pull the real one back.
/// Every step is an atomic rename/unlink, so every intermediate state is one
/// a hostile writer could actually hold the name in.
pub(super) struct Attacker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

pub(super) fn spawn_swap_attacker(real: PathBuf, parked: PathBuf, sentinel: PathBuf) -> Attacker {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let tmp = real.with_file_name("swap-link");
        while !flag.load(Ordering::Relaxed) {
            std::fs::rename(&real, &parked).ok();
            place_symlink(&sentinel, &real, &tmp);
            remove_file_or_link(&real);
            std::fs::rename(&parked, &real).ok();
            // Leave the honest state in place long enough that readers
            // regularly see it — the race must prove BOTH outcomes honest,
            // not starve the read side.
            std::thread::sleep(std::time::Duration::from_millis(1));
            std::thread::yield_now();
        }
        remove_file_or_link(&tmp);
    });
    Attacker {
        stop,
        handle: Some(handle),
    }
}

fn remove_file_or_link(path: &Path) {
    if is_symlink(path) || path.is_file() {
        std::fs::remove_file(path).ok();
    }
}

impl Drop for Attacker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle.join().expect("attacker thread");
        }
    }
}

#[test]
fn record_file_symlink_swap_race_never_serves_the_sentinel() {
    let dir = TempDir::new("race-record");
    let store = dir.path().join(".checkpoints");
    let manifest = put_manifest(&store, "[]");
    let (honest_id, honest) = build_valid_record(
        "2026-08-21T02:00:01.000Z",
        files_lanes(&manifest),
        Some("0042"),
        &[],
    );
    put_record(&store, &honest_id, &honest);
    let record_path = store
        .join("records")
        .join(&honest_id[..2])
        .join(format!("{honest_id}.json"));
    // The swapped-in record's bytes live ONLY outside the store.
    let outside = TempDir::new("race-record-sentinel");
    let sentinel = outside.path().join("record.json");
    let (sentinel_id, sentinel_json) = sentinel_valid_record();
    std::fs::write(&sentinel, sentinel_json).unwrap();
    let sentinel_tree = common::tree_snapshot(outside.path());

    let root = StoreRoot::open(&store).expect("open store");
    let policy = BudgetPolicy::new();
    assert_honest_record(
        &root.list_records(&policy).expect("honest preflight"),
        &honest_id,
        &honest,
    );
    let attacker = RecordSwap::spawn(record_path.clone(), sentinel.clone());
    attacker.wait(Phase::Parked);
    assert!(root
        .list_records(&policy)
        .expect("parked listing")
        .is_empty());
    attacker.advance();
    attacker.wait(Phase::Symlink);
    assert_eq!(std::fs::read_link(&record_path).unwrap(), sentinel);
    let planted = root.list_records(&policy);
    if let Ok(rows) = &planted {
        assert_no_sentinel(rows);
    }
    let planted_err = planted.expect_err("a held outside-record symlink must be refused");
    assert!(
        planted_err.message.contains("fs/type-mismatch"),
        "must refuse by no-follow before reading bytes: {planted_err}"
    );
    assert!(
        !planted_err.message.contains("record/misfiled")
            && !planted_err.message.contains(&sentinel_id)
            && !planted_err.message.contains(SENTINEL),
        "must not have read the outside sentinel bytes: {planted_err}"
    );
    attacker.advance();
    attacker.wait(Phase::Honest);
    assert_honest_record(
        &root.list_records(&policy).expect("held honest read"),
        &honest_id,
        &honest,
    );
    attacker.advance();
    attacker.wait(Phase::Racing);
    for _ in 0..200 {
        // Active mutation promises no successful read. Empty listings and
        // typed refusals are legitimate; any record returned must be ours,
        // and any error must come from containment/absence rather than having
        // followed the symlink and rejected the sentinel as `record/misfiled`.
        match root.list_records(&policy) {
            Ok(rows) => {
                assert_no_sentinel(&rows);
                if !rows.is_empty() {
                    assert_honest_record(&rows, &honest_id, &honest);
                }
            }
            Err(err) => {
                assert!(
                    !err.message.contains("record/misfiled")
                        && !err.message.contains(&sentinel_id)
                        && !err.message.contains(SENTINEL),
                    "followed symlink reached record verification: {err}"
                );
            }
        }
    }
    assert!(attacker.finish() > 0, "no free-running swap completed");
    assert_honest_record(
        &root.list_records(&policy).expect("honest final read"),
        &honest_id,
        &honest,
    );
    assert!(
        std::fs::symlink_metadata(&record_path).unwrap().is_file(),
        "the real record must be back in place"
    );
    assert_eq!(std::fs::read(&record_path).unwrap(), honest.as_bytes());
    assert!(!record_path.with_file_name("parked-record").exists());
    assert_eq!(common::tree_snapshot(outside.path()), sentinel_tree);
}

fn assert_no_sentinel(rows: &[RecordRow]) {
    for row in rows {
        let ts = checkpoint_recover::store::js_display(row.ts.as_ref());
        assert_ne!(ts, SENTINEL, "the race served the sentinel record");
    }
}

fn assert_honest_record(rows: &[RecordRow], honest_id: &str, honest: &str) {
    assert_no_sentinel(rows);
    assert_eq!(rows.len(), 1, "the honest record must actually be listed");
    assert_eq!(rows[0].id, honest_id);
    let expected = checkpoint_format::parse::parse_json_bytes(honest.as_bytes()).unwrap();
    assert_eq!(
        checkpoint_format::JsonValue::Object(rows[0].record.clone()),
        expected
    );
    assert_eq!(rows[0].ts.as_ref(), expected.as_object().unwrap().get("ts"));
    assert_eq!(rows[0].lanes, ["files"]);
}

#[test]
fn record_swap_restores_and_joins_when_the_reader_panics_in_any_phase() {
    for phase in [Phase::Parked, Phase::Symlink, Phase::Honest, Phase::Racing] {
        let dir = TempDir::new("record-swap-unwind");
        let real = dir.path().join("record.json");
        let sentinel = dir.path().join("outside.json");
        std::fs::write(&real, b"honest").unwrap();
        std::fs::write(&sentinel, SENTINEL).unwrap();
        let reached_target = AtomicBool::new(false);
        let result = std::panic::catch_unwind(|| {
            let attacker = RecordSwap::spawn(real.clone(), sentinel.clone());
            for current in [Phase::Parked, Phase::Symlink, Phase::Honest, Phase::Racing] {
                attacker.wait(current);
                if current == phase {
                    reached_target.store(true, Ordering::Relaxed);
                    panic!("reader panic at {phase:?}");
                }
                attacker.advance();
            }
        });
        assert!(
            reached_target.load(Ordering::Relaxed),
            "reader never reached the intended panic phase {phase:?}"
        );
        assert!(result.is_err());
        assert!(std::fs::symlink_metadata(&real).unwrap().is_file());
        assert_eq!(std::fs::read(&real).unwrap(), b"honest");
        assert_eq!(std::fs::read(&sentinel).unwrap(), SENTINEL.as_bytes());
        assert!(!real.with_file_name("parked-record").exists());
    }
}

#[test]
fn content_blob_symlink_swap_race_never_writes_the_sentinel() {
    let (dir, id, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    let readme_hash = checkpoint_format::sha256_hex(b"top level\n");
    let blob = store
        .join("objects")
        .join(&readme_hash[..2])
        .join(&readme_hash);
    let parked = store.join("objects").join(&readme_hash[..2]).join("parked");
    // The swapped-in blob's bytes live ONLY outside the store.
    let outside = TempDir::new("race-blob-sentinel");
    let sentinel = outside.path().join("blob");
    std::fs::write(&sentinel, SENTINEL).unwrap();
    let sentinel_tree = common::tree_snapshot(outside.path());

    let policy = BudgetPolicy::new();
    let attacker = spawn_swap_attacker(blob.clone(), parked, sentinel);
    let mut ok_runs = 0;
    for iteration in 0..100 {
        let out = dir.path().join(format!("rebuilt-{iteration}"));
        if let Ok(outcome) = recover(&store, &id, Some(&out), false, &policy, false) {
            ok_runs += 1;
            // Exit 0 (real blob read) or 1 (swap contained and counted)
            // are both honest; what must NEVER happen is sentinel bytes
            // on disk.
            let _ = outcome;
        }
        if let Ok(bytes) = std::fs::read(out.join("readme.md")) {
            assert_eq!(
                bytes, b"top level\n",
                "readme.md must only ever hold the real content"
            );
        }
        // Zero bytes written outside the output authority.
        assert_eq!(
            common::tree_snapshot(outside.path()),
            sentinel_tree,
            "the sentinel tree was mutated"
        );
    }
    drop(attacker);
    assert!(ok_runs > 0, "the race never let an honest read through");
    assert!(!is_symlink(&blob), "the real blob must be back in place");
    let out = dir.path().join("quiescent");
    let outcome = recover(&store, &id, Some(&out), false, &policy, false).unwrap();
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        std::fs::read(out.join("readme.md")).unwrap(),
        b"top level\n"
    );
}

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::recover;
use checkpoint_recover::store::StoreRoot;

use super::common::{self, put_manifest, put_record, record_json, TempDir};
use super::support::{
    build_store, sentinel_record_json,
    ID, SENTINEL,
};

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
    put_record(&store, ID, &record_json(&manifest));
    let record_path = store.join("records").join("aa").join(format!("{ID}.json"));
    let parked = store.join("records").join("aa").join("parked.json");
    // The swapped-in record's bytes live ONLY outside the store.
    let outside = TempDir::new("race-record-sentinel");
    let sentinel = outside.path().join("record.json");
    std::fs::write(&sentinel, sentinel_record_json()).unwrap();

    let root = StoreRoot::open(&store).expect("open store");
    let policy = BudgetPolicy::new();
    let attacker = spawn_swap_attacker(record_path.clone(), parked, sentinel);
    let mut ok_runs = 0;
    for _ in 0..200 {
        // Typed refusals and vanished-member ENOENTs are both honest
        // answers to a mid-swap tree.
        if let Ok(rows) = root.list_records(&policy) {
            ok_runs += 1;
            for row in &rows {
                let ts = checkpoint_recover::store::js_display(row.ts.as_ref());
                assert_ne!(ts, SENTINEL, "the race served the sentinel record");
            }
        }
    }
    drop(attacker);
    assert!(ok_runs > 0, "the race never let an honest read through");
    // The attacker is joined: the tree is quiescent for this check.
    assert!(
        !is_symlink(&record_path),
        "the real record must be back in place"
    );
}

#[test]
fn content_blob_symlink_swap_race_never_writes_the_sentinel() {
    let (dir, _manifest) = build_store();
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

    let out = dir.path().join("rebuilt");
    let policy = BudgetPolicy::new();
    let attacker = spawn_swap_attacker(blob.clone(), parked, sentinel);
    let mut ok_runs = 0;
    for _ in 0..100 {
        if let Ok(outcome) = recover(&store, ID, Some(&out), false, &policy, false) {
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
    assert_eq!(
        std::fs::read(out.join("readme.md")).unwrap(),
        b"top level\n"
    );
}

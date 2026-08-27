//! The adversarial destination race (Gate-1 P0): the destination NAME is
//! swapped to hostile symlinks — an outside sentinel directory, and the
//! source store itself — before, during, and after reconstruction, across
//! many iterations and mid-reconstruction. The law however the race
//! resolves: zero bytes land outside the directory the authority acquired,
//! and the source store is byte-identical afterwards.

#![cfg(unix)]

mod support;

use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::PlatformRootedDir;
use checkpoint_salvage::reconstruct::{
    execute_reconstruction_with, plan_reconstruction, ReconstructAuthority,
};
use checkpoint_salvage::scan::scan_store;
use support::*;

type StdAuthority = ReconstructAuthority<checkpoint_fs::PlatformDir>;

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// Remove whatever currently holds `path` (symlink, file, or dir tree).
fn remove_entry(path: &Path) {
    if is_symlink(path) || path.is_file() {
        std::fs::remove_file(path).ok();
    } else if path.is_dir() {
        std::fs::remove_dir_all(path).ok();
    }
}

/// Remove only a planted link/file. The name-swap adversary must never
/// recursively delete a real destination directory that the program created
/// or acquired between attacker steps: persistence against hostile deletion
/// is not the redirection property this test proves.
fn remove_non_directory(path: &Path) {
    if is_symlink(path) || path.is_file() {
        std::fs::remove_file(path).ok();
    }
}

/// Atomically place a symlink to `target` at `path` (temp name + rename).
fn place_symlink(target: &Path, path: &Path, tmp: &Path) {
    std::fs::remove_file(tmp).ok();
    if symlink(target, tmp).is_ok() {
        std::fs::rename(tmp, path).ok();
    }
}

/// The attacker: continuously move a real destination dir aside, plant a
/// symlink at its name (outside sentinel, then the source store), pull the
/// name back. Every step is an atomic rename/unlink, so every intermediate
/// state is one a hostile writer could actually hold the name in.
struct Attacker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

fn spawn_attacker(dest: PathBuf, parked: PathBuf, outside: PathBuf, source: PathBuf) -> Attacker {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let tmp = dest.with_file_name("swap-link");
        while !flag.load(Ordering::Relaxed) {
            std::fs::rename(&dest, &parked).ok();
            place_symlink(&outside, &dest, &tmp);
            remove_non_directory(&dest);
            place_symlink(&source, &dest, &tmp);
            remove_non_directory(&dest);
            std::fs::rename(&parked, &dest).ok();
            std::thread::yield_now();
        }
        remove_entry(&tmp);
    });
    Attacker {
        stop,
        handle: Some(handle),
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

/// Find the direct child of `parent` that IS the directory inode `ino`,
/// whatever name it currently holds (the attacker may have moved it).
fn find_dir_by_inode(parent: &Path, ino: u64) -> Option<PathBuf> {
    for entry in std::fs::read_dir(parent).ok()? {
        let entry = entry.ok()?;
        let meta = std::fs::symlink_metadata(entry.path()).ok()?;
        if meta.file_type().is_dir() && meta.ino() == ino {
            return Some(entry.path());
        }
    }
    None
}

fn receipt_complete(json: &JsonValue) -> bool {
    json.as_object()
        .and_then(|doc| doc.get("receipt"))
        .and_then(JsonValue::as_object)
        .and_then(|receipt| receipt.get("complete"))
        == Some(&JsonValue::Bool(true))
}

#[test]
fn symlink_destinations_are_refused_without_being_followed() {
    let store = TempDir::new("race-store-refusal");
    mint_store(store.path());
    let source_digest = tree_hashes(store.path());
    let outside = TempDir::new("race-outside-refusal");
    let parent = TempDir::new("race-parent-refusal");

    for target in [outside.path().to_path_buf(), store.path().to_path_buf()] {
        let dest = parent.path().join("dest");
        remove_entry(&dest);
        symlink(&target, &dest).expect("plant symlink");
        let result = StdAuthority::acquire(&dest);
        let err = match result {
            Ok(_) => panic!("symlink destination to {} was accepted", target.display()),
            Err(err) => err,
        };
        // A symlink at the name fails no-follow traversal, typed.
        assert_eq!(err.code, "fs/type-mismatch", "{}", err.message);
        assert_eq!(
            std::fs::read_dir(outside.path()).expect("outside").count(),
            0,
            "the outside sentinel was written through the symlink"
        );
        assert_eq!(
            tree_hashes(store.path()),
            source_digest,
            "the source store was written through the symlink"
        );
        remove_entry(&dest);
    }
}

#[test]
fn symlink_swap_race_never_escapes_the_acquired_destination() {
    let store = TempDir::new("race-store");
    mint_store(store.path());
    let source_digest = tree_hashes(store.path());
    let outside = TempDir::new("race-outside");
    let parent = TempDir::new("race-parent");
    let dest = parent.path().join("dest");
    let parked = parent.path().join("parked");

    for _ in 0..150 {
        remove_entry(&dest);
        remove_entry(&parked);
        std::fs::create_dir(&dest).ok();
        // The attacker runs only while the binary runs, then is stopped and
        // JOINED before any observation: every assertion below reads a
        // quiescent tree, so the landed check cannot race the attacker
        // renaming the acquired inode between the dest/parked probes.
        let attacker = spawn_attacker(
            dest.clone(),
            parked.clone(),
            outside.path().to_path_buf(),
            store.path().to_path_buf(),
        );
        let (code, json) = run_binary(store.path(), Some(&dest));
        drop(attacker);
        assert!(
            matches!(code, 0..=3),
            "unexpected exit code {code}: {json:?}"
        );
        assert_eq!(
            std::fs::read_dir(outside.path()).expect("outside").count(),
            0,
            "outside sentinel written (exit {code})"
        );
        assert_eq!(
            tree_hashes(store.path()),
            source_digest,
            "source store mutated (exit {code})"
        );
        if code == 0 {
            assert!(
                receipt_complete(&json),
                "an exit-0 reconstruction must carry a complete receipt: {json:?}"
            );
            // The reconstructed store lives in a REAL directory under the
            // parent — acquired by handle, never followed through a symlink.
            let landed = [&dest, &parked]
                .iter()
                .any(|candidate| !is_symlink(candidate) && candidate.join("store.json").is_file());
            assert!(landed, "exit 0 but no real destination holds store.json");
        }
    }
}

#[test]
fn mid_reconstruction_name_swap_writes_only_to_the_acquired_handle() {
    let store = TempDir::new("race-store-mid");
    mint_store(store.path());
    // Widen the reconstruction window: extra authentic records and one
    // larger blob, all planned and copy-time reverified.
    for i in 0..12 {
        let record = mint_record(
            &format!("2026-01-05T00:{i:02}:00.000Z"),
            vec![],
            JsonObject::new(),
        );
        write_record(store.path(), &record);
    }
    write_blob(store.path(), &vec![b'x'; 512 * 1024]);
    let source_digest = tree_hashes(store.path());

    let root = PlatformRootedDir::open(store.path()).expect("open source");
    let plan = plan_reconstruction(&scan_store(&root));

    let outside = TempDir::new("race-outside-mid");
    let parent = TempDir::new("race-parent-mid");
    let dest = parent.path().join("dest");
    let parked = parent.path().join("parked");
    std::fs::create_dir(&dest).expect("create dest");
    let ino = std::fs::symlink_metadata(&dest)
        .expect("dest metadata")
        .ino();

    let authority = StdAuthority::acquire(&dest).expect("acquire witnessed-empty dest");
    let attacker = spawn_attacker(
        dest.clone(),
        parked.clone(),
        outside.path().to_path_buf(),
        store.path().to_path_buf(),
    );
    let receipt = execute_reconstruction_with(&plan, &root, &authority, &BudgetPolicy::new())
        .expect("reconstruction executes");
    drop(attacker);

    assert_eq!(
        std::fs::read_dir(outside.path()).expect("outside").count(),
        0,
        "outside sentinel written during reconstruction"
    );
    assert_eq!(
        tree_hashes(store.path()),
        source_digest,
        "source store mutated during reconstruction"
    );
    assert!(
        receipt.complete,
        "the race must not degrade the receipt: {:?}",
        receipt.incomplete_reasons
    );
    // Every byte landed in the directory the authority acquired — wherever
    // the attacker moved its NAME in the meantime.
    let acquired = find_dir_by_inode(parent.path(), ino)
        .expect("the acquired directory still exists under some name");
    assert!(
        acquired.join("store.json").is_file(),
        "reconstruction escaped the acquired handle: {}",
        acquired.display()
    );
}

//! `Publisher::with_batch` behavior: multi-chunk publication, dedup (within
//! the batch, across batches, against `publish_bytes`), sweep-on-failure, and
//! the unchanged corrupt-object repair path.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::error::refusal;
use checkpoint_format::{sha256_hex, JsonObject};
use checkpoint_store::{init_store_legacy_loose, Publisher};

fn temp_store(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "ckpt-batched-publish-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&root);
    init_store_legacy_loose(&root, "proj", "root", || 1_787_000_000_000).unwrap();
    root
}

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn payload(i: usize) -> Vec<u8> {
    format!("batched object number {i}\n").into_bytes()
}

fn address(root: &Path, bytes: &[u8]) -> PathBuf {
    let h = sha256_hex(bytes);
    root.join(format!("objects/{}/{h}", &h[..2]))
}

fn object_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for shard in std::fs::read_dir(root.join("objects")).unwrap().flatten() {
        if shard.path().is_dir() {
            for f in std::fs::read_dir(shard.path()).unwrap().flatten() {
                out.push(f.path());
            }
        }
    }
    out
}

fn tmp_entries(root: &Path) -> usize {
    std::fs::read_dir(root.join("tmp")).unwrap().count()
}

fn assert_all_objects_intact(root: &Path) {
    for object in object_files(root) {
        let name = object.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(sha256_hex(&std::fs::read(&object).unwrap()), name);
    }
}

fn boom() -> checkpoint_format::CheckpointError {
    refusal(
        "test/boom",
        "injected failure".to_string(),
        JsonObject::new(),
    )
}

#[test]
fn many_objects_span_chunks_and_all_land_intact() {
    let root = temp_store("many");
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    const N: usize = 400; // three chunks of 128 plus a remainder
    let receipts = publisher
        .with_batch(|batch| {
            let mut out = Vec::new();
            for i in 0..N {
                out.push(batch.publish_bytes("files", &payload(i))?);
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(receipts.len(), N);
    assert!(receipts.iter().all(|r| !r.deduped && r.repaired.is_none()));
    assert_eq!(object_files(&root).len(), N);
    assert_all_objects_intact(&root);
    assert_eq!(tmp_entries(&root), 0, "every staging name was consumed");
    for (i, r) in receipts.iter().enumerate() {
        assert_eq!(r.hash.as_str(), sha256_hex(&payload(i)));
        assert_eq!(r.size, payload(i).len() as u64);
        assert!(address(&root, &payload(i)).is_file());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_syncs_the_held_tmp_once_after_all_batch_renames() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::sync::{Arc, Mutex};

    const N: usize = 270; // multiple chunks through one held staging parent
    let root = temp_store("tmp-barrier");
    let _cleanup = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let tmp = root.join("tmp");
    let old_tmp = root.join("old-tmp");
    let old_id = StdRootedDir::open(&tmp).unwrap().identity();
    let source_syncs = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&source_syncs);
    let observed_root = root.clone();
    let current_id = Arc::new(Mutex::new(None));
    let current = Arc::clone(&current_id);
    let _hook = observe(move |dir| {
        if dir == old_id || Some(dir) == *current.lock().unwrap() {
            assert_eq!(object_files(&observed_root).len(), N);
            assert_eq!(tmp_entries(&observed_root), 0);
            assert_eq!(
                std::fs::read_dir(observed_root.join("old-tmp"))
                    .unwrap()
                    .count(),
                0
            );
            observed.lock().unwrap().push(dir);
        }
        Ok(())
    });

    publisher
        .with_batch(|batch| {
            for i in 0..N {
                if i == 140 {
                    // Moving the staging name cannot redirect this batch.
                    std::fs::rename(&tmp, &old_tmp).unwrap();
                    std::fs::create_dir(&tmp).unwrap();
                    *current_id.lock().unwrap() =
                        Some(StdRootedDir::open(&tmp).unwrap().identity());
                }
                batch.publish_bytes("files", &payload(i))?;
            }
            Ok(())
        })
        .unwrap();

    assert_eq!(*source_syncs.lock().unwrap(), [old_id]);
}

#[test]
fn duplicates_within_and_across_batches_and_publish_bytes_dedup() {
    let root = temp_store("dedup");
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let direct = publisher.publish_bytes("blob", &payload(0)).unwrap();
    assert!(!direct.deduped);
    let receipts = publisher
        .with_batch(|batch| {
            Ok(vec![
                batch.publish_bytes("files", &payload(0))?, // already stored
                batch.publish_bytes("files", &payload(1))?, // fresh
                batch.publish_bytes("files", &payload(1))?, // twin inside the batch
            ])
        })
        .unwrap();
    assert!(receipts[0].deduped);
    assert!(!receipts[1].deduped);
    assert!(receipts[2].deduped);
    assert_eq!(object_files(&root).len(), 2);
    assert_eq!(tmp_entries(&root), 0);
    // Next batch: both are dedup, nothing staged, nothing left.
    let again = publisher
        .with_batch(|batch| {
            Ok(vec![
                batch.publish_bytes("files", &payload(0))?,
                batch.publish_bytes("files", &payload(1))?,
            ])
        })
        .unwrap();
    assert!(again.iter().all(|r| r.deduped));
    assert_eq!(tmp_entries(&root), 0);
}

#[test]
fn failure_before_handoff_sweeps_every_staged_file() {
    let root = temp_store("sweep-small");
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let result: Result<(), _> = publisher.with_batch(|batch| {
        for i in 0..10 {
            batch.publish_bytes("files", &payload(i))?;
        }
        Err(boom())
    });
    assert_eq!(result.unwrap_err().code, "test/boom");
    assert_eq!(object_files(&root).len(), 0, "nothing was published");
    assert_eq!(tmp_entries(&root), 0, "staging files were swept");
}

#[test]
fn failure_after_a_chunk_landed_leaves_only_whole_objects_and_no_tmp() {
    let root = temp_store("sweep-big");
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let result: Result<(), _> = publisher.with_batch(|batch| {
        for i in 0..200 {
            batch.publish_bytes("files", &payload(i))?;
        }
        Err(boom())
    });
    assert_eq!(result.unwrap_err().code, "test/boom");
    // The handed-off chunk may or may not have been promoted before the
    // abort, but whatever is at an address is whole, and tmp/ is clean.
    assert_all_objects_intact(&root);
    assert!(object_files(&root).len() <= 200);
    assert_eq!(tmp_entries(&root), 0);
    // A later batch on the same store is unaffected.
    publisher
        .with_batch(|batch| {
            for i in 0..200 {
                batch.publish_bytes("files", &payload(i))?;
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(object_files(&root).len(), 200);
    assert_all_objects_intact(&root);
}

#[test]
fn corrupt_occupant_is_quarantined_and_republished_through_a_batch() {
    let root = temp_store("repair");
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let good = payload(7);
    let target = address(&root, &good);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, b"garbage of another size").unwrap();
    let receipts = publisher
        .with_batch(|batch| {
            Ok(vec![
                batch.publish_bytes("files", &good)?,
                batch.publish_bytes("files", &payload(8))?,
            ])
        })
        .unwrap();
    let repaired = receipts[0].repaired.as_ref().expect("repair reported");
    let quarantined = repaired.quarantined.as_ref().expect("damaged bytes filed");
    assert!(root.join(quarantined).is_file());
    assert_eq!(std::fs::read(&target).unwrap(), good);
    assert!(!receipts[1].deduped);
    assert_all_objects_intact(&root);
    assert_eq!(tmp_entries(&root), 0);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn failed_quarantine_restores_the_corrupt_loose_object_in_a_batch() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    let root = temp_store("failed-quarantine");
    let _cleanup = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let good = payload(7);
    let damaged = b"corrupt";
    publisher.publish_bytes("files", &good).unwrap();
    let target = address(&root, &good);
    std::fs::write(&target, damaged).unwrap();

    let shard = StdRootedDir::open(target.parent().unwrap())
        .unwrap()
        .identity();
    let quarantine = root.join("quarantine");
    let staged = quarantine.join(format!(
        "{}.{}.bin",
        sha256_hex(&good),
        &sha256_hex(damaged)[..8]
    ));
    let object = target.clone();
    let fired = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&fired);
    let hook = observe(move |dir| {
        if dir == shard && !observed.swap(true, Ordering::Relaxed) {
            assert!(!object.exists());
            assert_eq!(std::fs::read(&staged).unwrap(), damaged);
            return Err(std::io::Error::from_raw_os_error(5)); // EIO on Linux and macOS
        }
        Ok(())
    });
    let result = publisher.with_batch(|batch| batch.publish_bytes("files", &good));
    drop(hook);

    assert!(fired.load(Ordering::Relaxed));
    let error = result.unwrap_err();
    assert_eq!(error.code, "EIO", "{error}");
    assert!(
        error.message.contains("sync removal source parent"),
        "{error}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), damaged);
    assert_eq!(std::fs::read_dir(quarantine).unwrap().count(), 0);
    assert_eq!(tmp_entries(&root), 0);

    let receipt = publisher
        .with_batch(|batch| batch.publish_bytes("files", &good))
        .unwrap();
    assert!(receipt.repaired.is_some());
    assert_eq!(std::fs::read(target).unwrap(), good);
}

#[cfg(target_os = "linux")]
#[test]
fn aborting_a_batch_leaves_its_completed_repair_in_place() {
    let root = temp_store("aborted-repair");
    let _cleanup = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let good = payload(7);
    let target = address(&root, &good);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    let damaged = b"corrupt";
    std::fs::write(&target, damaged).unwrap();
    let result: Result<(), _> = publisher.with_batch(|batch| {
        assert!(batch.publish_bytes("files", &good)?.repaired.is_some());
        assert_eq!(std::fs::read(&target).unwrap(), good);
        Err(boom())
    });
    assert_eq!(result.unwrap_err().code, "test/boom");
    assert_eq!(std::fs::read(target).unwrap(), good);
    assert_eq!(tmp_entries(&root), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn a_batch_repairs_100_loose_objects_under_a_128_descriptor_limit() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::sync::Arc;

    const TEST: &str = "a_batch_repairs_100_loose_objects_under_a_128_descriptor_limit";
    const CHILD: &str = "CKPT_TEST_LOW_FD_REPAIR_PROBE";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new("sh")
            .args(["-c", "ulimit -n 128 && exec \"$0\" \"$@\""])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--test-threads", "4"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "repair probe failed: {}\n{}",
            stdout,
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    const N: usize = 100;
    let root = temp_store("many-repairs");
    let _cleanup = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    for i in 0..N {
        let target = address(&root, &payload(i));
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, b"corrupt").unwrap();
    }

    let tmp_id = StdRootedDir::open(&root.join("tmp")).unwrap().identity();
    let objects_id = StdRootedDir::open(&root.join("objects"))
        .unwrap()
        .identity();
    let source_syncs = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&source_syncs);
    let observed_root = root.clone();
    let _hook = observe(move |dir| {
        assert_ne!(dir, objects_id, "a repair-only batch defers only tmp/");
        if dir == tmp_id {
            assert_all_objects_intact(&observed_root);
            assert_eq!(object_files(&observed_root).len(), N);
            observed.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    });

    publisher
        .with_batch(|batch| {
            for i in 0..N {
                let expected = payload(i);
                assert!(batch.publish_bytes("files", &expected)?.repaired.is_some());
                assert_eq!(std::fs::read(address(&root, &expected)).unwrap(), expected);
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(source_syncs.load(Ordering::Relaxed), 1);
    assert_eq!(
        std::fs::read_dir(root.join("quarantine")).unwrap().count(),
        N
    );
    assert_eq!(tmp_entries(&root), 0);
}

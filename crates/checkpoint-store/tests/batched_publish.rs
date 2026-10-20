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
        let _ = std::fs::remove_dir_all(&self.0);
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

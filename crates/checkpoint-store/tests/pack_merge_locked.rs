//! Pack consolidation happens under the store lock, after a save's record is
//! published, and nowhere else.
//!
//! A merge reads every input pack, writes a replacement and unlinks the
//! inputs. Run outside the lock it could overlap a collection's inventory of
//! the same packs, or another merge. So a batch of object writes never merges
//! (it holds no lock); the save that follows it does, while it still holds
//! the lock.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use checkpoint_cas::pack::PACK_MERGE_TRIGGER;
use checkpoint_cas::BlobReader;
use checkpoint_format::{layout, sha256_hex, ContentHash, JsonObject, JsonValue};
use checkpoint_store::{
    checkpoint, garbage_collect, init_store, set_lock_wait, with_lock, CheckpointArgs, GcRequest,
    Publisher,
};

const FIXED_MS: u64 = 1_787_000_000_000;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-pack-merge-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempRoot(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pack_count(store: &Path) -> usize {
    std::fs::read_dir(store.join("objects/pack"))
        .map(|dir| {
            dir.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".pack"))
                .count()
        })
        .unwrap_or(0)
}

fn blob(tag: usize, i: usize) -> Vec<u8> {
    format!("merge-under-lock blob {tag}/{i}\n").into_bytes()
}

/// A files-lane payload naming exactly these blobs.
fn payload(blobs: &[Vec<u8>]) -> JsonValue {
    let entries = blobs
        .iter()
        .enumerate()
        .map(|(i, bytes)| {
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(format!("f{i}.txt"))),
                ("kind", JsonValue::from("file")),
                ("size", JsonValue::Int(bytes.len() as i64)),
                ("hash", JsonValue::from(sha256_hex(bytes))),
            ]))
        })
        .collect();
    JsonValue::Object(JsonObject::from([("entries", JsonValue::Array(entries))]))
}

fn write_blobs(publisher: &Publisher, blobs: &[Vec<u8>]) {
    publisher
        .with_batch(|batch| {
            for bytes in blobs {
                batch.publish_bytes("files", bytes)?;
            }
            Ok(())
        })
        .unwrap();
}

fn save(publisher: &Publisher, blobs: &[Vec<u8>], ts: &str) {
    checkpoint(
        publisher,
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs::new(vec![("files".to_string(), payload(blobs))], ts),
    )
    .unwrap();
}

#[test]
fn a_batch_never_merges_and_the_save_that_follows_does() {
    let root = TempRoot::new("serial");
    let store = root.0.join("store");
    let outcome = init_store(&store, "proj", "root", || FIXED_MS).unwrap();
    let publisher = outcome.store.publisher();
    let crossing = PACK_MERGE_TRIGGER + 3;

    // Other writers' batches, with the lock held by someone else for the
    // whole time: nothing here may touch the pack set but add to it.
    with_lock(&store, "someone-else", |_| {
        for b in 0..crossing {
            write_blobs(publisher, &[blob(0, b)]);
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(
        pack_count(&store),
        crossing,
        "a batch merged packs outside the store lock"
    );

    // The next save publishes its record and then merges, still locked.
    let blobs = vec![blob(0, 0)];
    save(publisher, &blobs, "t1");
    assert!(
        pack_count(&store) <= PACK_MERGE_TRIGGER,
        "the save left {} packs",
        pack_count(&store)
    );
    let reader = BlobReader::new(&layout(&store));
    for b in 0..crossing {
        let bytes = blob(0, b);
        let hash = ContentHash::new(sha256_hex(&bytes)).unwrap();
        assert_eq!(reader.read_bytes(&hash).unwrap(), bytes, "blob {b}");
    }
}

/// Writers saving in parallel while a collector runs: every save publishes
/// its blobs, then its record, then merges under the lock. At the end every
/// blob of every record is readable and the pack set is small.
#[test]
fn parallel_saves_and_collections_lose_nothing_and_keep_the_pack_set_small() {
    const WRITERS: usize = 6;
    const SAVES: usize = 8;
    let root = TempRoot::new("parallel");
    let store = root.0.join("store");
    init_store(&store, "proj", "root", || FIXED_MS).unwrap();

    std::thread::scope(|scope| {
        for w in 0..WRITERS {
            let store = store.clone();
            scope.spawn(move || {
                let _wait = set_lock_wait(Some(Duration::from_secs(120)));
                let publisher = Publisher::open(&store).unwrap();
                for s in 0..SAVES {
                    let blobs: Vec<Vec<u8>> = (0..2).map(|i| blob(w + 1, s * 2 + i)).collect();
                    write_blobs(&publisher, &blobs);
                    save(&publisher, &blobs, &format!("t-{w}-{s}"));
                }
            });
        }
        let store = store.clone();
        scope.spawn(move || {
            let _wait = set_lock_wait(Some(Duration::from_secs(120)));
            for _ in 0..4 {
                let _ = garbage_collect(GcRequest {
                    root: store.clone(),
                    consented: true,
                    project_id: None,
                });
            }
        });
    });

    assert!(
        pack_count(&store) <= PACK_MERGE_TRIGGER,
        "{} packs",
        pack_count(&store)
    );
    let reader = BlobReader::new(&layout(&store));
    for w in 0..WRITERS {
        for s in 0..SAVES {
            for i in 0..2 {
                let bytes = blob(w + 1, s * 2 + i);
                let hash = ContentHash::new(sha256_hex(&bytes)).unwrap();
                assert_eq!(
                    reader.read_bytes(&hash).unwrap(),
                    bytes,
                    "blob {w}/{s}/{i} lost"
                );
            }
        }
    }
    let records = checkpoint_history::records::RecordStoreReader::new(store.join("records"))
        .list_ids()
        .unwrap();
    assert_eq!(records.len(), WRITERS * SAVES);
}

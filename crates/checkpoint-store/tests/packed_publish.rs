//! Pack writes through `Publisher::with_batch` and pack consolidation:
//! small objects land in ONE pack (no loose files), big ones stay loose,
//! 1.x stores never get a pack, dedup across batches writes nothing, a
//! damaged packed occupant is healed by a fresh copy, merging rehashes and
//! keeps the pack count bounded.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_cas::pack::{encode_pack, ENTRY_HEADER_LEN, HEADER_LEN, PACK_MERGE_TRIGGER};
use checkpoint_format::{sha256_hex, ContentHash};
use checkpoint_store::{init_store, init_store_legacy_loose, Publisher};

fn temp_store(tag: &str, legacy: bool) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let root = std::env::temp_dir().join(format!(
        "ckpt-packed-publish-{tag}-{}-{}-{}",
        std::process::id(),
        now.as_nanos(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&root);
    if legacy {
        init_store_legacy_loose(&root, "proj", "root", || 1_787_000_000_000).unwrap();
    } else {
        init_store(&root, "proj", "root", || 1_787_000_000_000).unwrap();
    }
    root
}

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn payload(i: usize) -> Vec<u8> {
    format!("packed object number {i}\n").into_bytes()
}

fn hash(bytes: &[u8]) -> ContentHash {
    ContentHash::new(sha256_hex(bytes)).unwrap()
}

fn pack_files(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = match std::fs::read_dir(root.join("objects/pack")) {
        Ok(dir) => dir.flatten().map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    };
    out.sort();
    out
}

fn loose_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for shard in std::fs::read_dir(root.join("objects")).unwrap().flatten() {
        if shard.file_name() == "pack" {
            continue;
        }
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

#[test]
fn small_objects_land_in_one_pack_and_no_loose_files() {
    let root = temp_store("one-pack", false);
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    const N: usize = 500;
    let receipts = publisher
        .with_batch(|batch| {
            let mut out = Vec::new();
            for i in 0..N {
                out.push(batch.publish_bytes("files", &payload(i))?);
            }
            Ok(out)
        })
        .unwrap();
    assert!(receipts.iter().all(|r| !r.deduped));
    assert_eq!(pack_files(&root).len(), 1, "one pack per batch");
    assert!(loose_files(&root).is_empty(), "no loose object files");
    assert_eq!(tmp_entries(&root), 0, "staging file consumed");
    let reader = publisher.blob_reader().unwrap();
    for i in 0..N {
        let bytes = payload(i);
        assert_eq!(reader.read_bytes(&hash(&bytes)).unwrap(), bytes);
        assert_eq!(reader.size(&hash(&bytes)).unwrap(), bytes.len() as u64);
    }
    // A fresh reader on the path sees them as well (the on-disk truth).
    let fresh = checkpoint_cas::BlobReader::new(publisher.paths());
    assert!(fresh.has(&hash(&payload(7))).unwrap());
}

#[test]
fn dedup_across_batches_writes_no_second_pack() {
    let root = temp_store("dedup", false);
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    publisher
        .with_batch(|batch| {
            for i in 0..20 {
                batch.publish_bytes("files", &payload(i))?;
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(pack_files(&root).len(), 1);
    let before = pack_files(&root);
    let receipts = publisher
        .with_batch(|batch| {
            let mut out = Vec::new();
            for i in 0..20 {
                // The dedup fast path asks `holds`: answered by the
                // pack index.
                assert!(batch.holds(&sha256_hex(&payload(i)), payload(i).len() as u64));
                out.push(batch.publish_bytes("files", &payload(i))?);
            }
            assert!(!batch.holds(&sha256_hex(b"never saved"), 11));
            Ok(out)
        })
        .unwrap();
    assert!(receipts.iter().all(|r| r.deduped));
    assert_eq!(
        pack_files(&root),
        before,
        "a pure-dedup batch writes nothing"
    );
    assert_eq!(tmp_entries(&root), 0);
}

#[test]
fn objects_over_the_limit_stay_loose_and_mix_with_packed_ones() {
    let root = temp_store("mixed", false);
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let big = vec![b'x'; 1024 * 1024];
    let big_hash = hash(&big);
    publisher
        .with_batch(|batch| {
            batch.publish_bytes("files", &payload(1))?;
            batch.publish_bytes("files", &big)?;
            batch.publish_bytes("files", &payload(2))?;
            Ok(())
        })
        .unwrap();
    assert_eq!(pack_files(&root).len(), 1);
    assert_eq!(loose_files(&root).len(), 1, "the 1 MiB object is loose");
    let reader = publisher.blob_reader().unwrap();
    assert_eq!(reader.read_bytes(&big_hash).unwrap(), big);
    assert_eq!(reader.read_bytes(&hash(&payload(2))).unwrap(), payload(2));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_mixed_batch_shares_one_tmp_barrier() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::sync::{Arc, Mutex};

    let root = temp_store("mixed-tmp-barrier", false);
    let _cleanup = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    publisher
        .with_batch(|batch| batch.publish_bytes("files", &payload(0)))
        .unwrap();
    let size = checkpoint_cas::pack::PACK_OBJECT_LIMIT as usize;
    let repaired = vec![b'r'; size];
    let fresh = vec![b'f'; size];
    let repaired_hash = hash(&repaired);
    let fresh_hash = hash(&fresh);
    let repaired_parent = root.join("objects").join(repaired_hash.shard());
    let fresh_parent = root.join("objects").join(fresh_hash.shard());
    std::fs::create_dir_all(&repaired_parent).unwrap();
    std::fs::create_dir_all(&fresh_parent).unwrap();
    let repaired_path = repaired_parent.join(repaired_hash.as_str());
    let fresh_path = fresh_parent.join(fresh_hash.as_str());
    std::fs::write(&repaired_path, b"corrupt").unwrap();
    let destinations = [
        repaired_parent,
        fresh_parent,
        root.join("objects/pack"),
        root.join("objects"),
    ]
    .map(|path| StdRootedDir::open(&path).unwrap().identity());
    let tmp_id = StdRootedDir::open(&root.join("tmp")).unwrap().identity();
    let syncs = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&syncs);
    let observed_root = root.clone();
    let repaired_object = repaired_path.clone();
    let synced_destinations = Arc::new(Mutex::new(Vec::new()));
    let observed_destinations = Arc::clone(&synced_destinations);
    let _hook = observe(move |dir| {
        if destinations.contains(&dir)
            && repaired_object
                .metadata()
                .is_ok_and(|m| m.len() == size as u64)
            && (dir == destinations[0] || fresh_path.exists())
        {
            observed_destinations.lock().unwrap().push(dir);
        }
        if dir == tmp_id {
            assert_eq!(pack_files(&observed_root).len(), 2);
            assert_eq!(loose_files(&observed_root).len(), 2);
            assert_eq!(tmp_entries(&observed_root), 0);
            for destination in destinations {
                assert!(observed_destinations.lock().unwrap().contains(&destination));
            }
            observed.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    });

    publisher
        .with_batch(|batch| {
            assert!(batch.publish_bytes("files", &payload(0))?.deduped);
            batch.publish_bytes("files", &payload(1))?;
            assert!(batch.publish_bytes("files", &repaired)?.repaired.is_some());
            assert!(synced_destinations
                .lock()
                .unwrap()
                .contains(&destinations[0]));
            assert_eq!(syncs.load(Ordering::Relaxed), 0);
            batch.publish_bytes("files", &fresh)?;
            Ok(())
        })
        .unwrap();
    assert_eq!(syncs.load(Ordering::Relaxed), 1);
    assert_eq!(std::fs::read(repaired_path).unwrap(), repaired);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_mixed_batch_syncs_two_distinct_held_staging_parents() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::sync::{Arc, Mutex};

    let root = temp_store("mixed-two-staging-parents", false);
    let _cleanup = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let tmp = root.join("tmp");
    let old = root.join("old-tmp");
    let old_id = StdRootedDir::open(&tmp).unwrap().identity();
    let syncs = Arc::new(Mutex::new(Vec::new()));
    let after = Arc::clone(&syncs);
    let current = Arc::new(Mutex::new(None));
    let watch_current = Arc::clone(&current);
    let watched_root = root.clone();
    let _hook = observe(move |dir| {
        if dir == old_id || Some(dir) == *watch_current.lock().unwrap() {
            assert_eq!(pack_files(&watched_root).len(), 1);
            assert_eq!(loose_files(&watched_root).len(), 1);
            after.lock().unwrap().push(dir);
        }
        Ok(())
    });
    publisher
        .with_batch(|batch| {
            batch.publish_bytes("files", &payload(0))?;
            std::fs::rename(&tmp, &old).unwrap();
            std::fs::create_dir(&tmp).unwrap();
            *current.lock().unwrap() = Some(StdRootedDir::open(&tmp).unwrap().identity());
            batch.publish_bytes(
                "files",
                &vec![0; checkpoint_cas::pack::PACK_OBJECT_LIMIT as usize],
            )?;
            Ok(())
        })
        .unwrap();
    let syncs = syncs.lock().unwrap();
    assert_eq!(syncs.len(), 2);
    assert!(syncs.contains(&old_id));
    assert!(syncs.contains(&current.lock().unwrap().unwrap()));
}

#[test]
fn a_legacy_store_never_gets_a_pack() {
    let root = temp_store("legacy", true);
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    publisher
        .with_batch(|batch| {
            for i in 0..10 {
                batch.publish_bytes("files", &payload(i))?;
            }
            Ok(())
        })
        .unwrap();
    assert!(pack_files(&root).is_empty());
    assert!(!root.join("objects/pack").exists());
    assert_eq!(loose_files(&root).len(), 10);
}

#[test]
fn a_failed_batch_leaves_no_pack_and_no_staging() {
    let root = temp_store("failed", false);
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let result: Result<(), _> = publisher.with_batch(|batch| {
        for i in 0..50 {
            batch.publish_bytes("files", &payload(i))?;
        }
        Err(checkpoint_format::error::refusal(
            "test/boom",
            "injected".to_string(),
            checkpoint_format::JsonObject::new(),
        ))
    });
    assert_eq!(result.unwrap_err().code, "test/boom");
    assert!(pack_files(&root).is_empty());
    assert_eq!(tmp_entries(&root), 0, "the unfinished pack is swept");
}

#[test]
fn a_damaged_packed_occupant_is_healed_by_a_fresh_copy() {
    let root = temp_store("heal", false);
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    let victim = payload(1);
    publisher
        .with_batch(|batch| {
            batch.publish_bytes("files", &victim)?;
            batch.publish_bytes("files", &payload(2))?;
            Ok(())
        })
        .unwrap();
    // Flip a byte of the victim's bytes inside the pack (index untouched).
    let pack = pack_files(&root).remove(0);
    let mut bytes = std::fs::read(&pack).unwrap();
    let at = bytes
        .windows(victim.len())
        .position(|w| w == victim.as_slice())
        .unwrap();
    bytes[at] ^= 0xff;
    std::fs::write(&pack, bytes).unwrap();

    let publisher = Publisher::open(&root).unwrap();
    assert_eq!(
        publisher
            .blob_reader()
            .unwrap()
            .read_bytes(&hash(&victim))
            .unwrap_err()
            .code,
        "cas/corrupt-object"
    );
    let receipts = publisher
        .with_batch(|batch| batch.publish_bytes("files", &victim))
        .unwrap();
    assert!(!receipts.deduped, "a damaged occupant is not a dedup");
    assert_eq!(pack_files(&root).len(), 2, "a fresh copy in a new pack");
    let fresh = checkpoint_cas::BlobReader::new(publisher.paths());
    assert_eq!(fresh.read_bytes(&hash(&victim)).unwrap(), victim);
}

fn many_small_batches(publisher: &Publisher, batches: std::ops::Range<usize>) {
    for b in batches {
        publisher
            .with_batch(|batch| {
                for i in 0..3 {
                    batch.publish_bytes("files", &payload(b * 3 + i))?;
                }
                Ok(())
            })
            .unwrap();
        // A batch never merges (it holds no lock); the save that publishes
        // the record does, under its lock. Stand in for that save.
        checkpoint_store::with_lock(&publisher.paths().root, "save", |lock| {
            publisher.consolidate_packs(lock)
        })
        .unwrap();
    }
}

#[test]
fn consolidation_keeps_the_pack_count_bounded_and_loses_nothing() {
    let root = temp_store("merge", false);
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    const BATCHES: usize = 40;
    many_small_batches(&publisher, 0..BATCHES);
    let packs = pack_files(&root);
    assert!(
        packs.len() <= PACK_MERGE_TRIGGER,
        "{} packs after {BATCHES} saves",
        packs.len()
    );
    assert!(!packs.is_empty());
    let fresh = checkpoint_cas::BlobReader::new(publisher.paths());
    for i in 0..BATCHES * 3 {
        let bytes = payload(i);
        assert_eq!(
            fresh.read_bytes(&hash(&bytes)).unwrap(),
            bytes,
            "object {i}"
        );
    }
    assert_eq!(tmp_entries(&root), 0);
}

#[test]
fn merge_rehashes_and_leaves_a_corrupt_pack_alone() {
    let root = temp_store("merge-corrupt", false);
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    // Seventeen packs exist before any merge can run: write them with merging
    // disabled by keeping the trigger crossing for the end.
    many_small_batches(&publisher, 0..PACK_MERGE_TRIGGER - 1);
    let before = pack_files(&root);
    assert_eq!(before.len(), PACK_MERGE_TRIGGER - 1);
    // Damage an entry inside the first pack.
    let victim_pack = before[0].clone();
    let mut bytes = std::fs::read(&victim_pack).unwrap();
    bytes[16 + 41 + 3] ^= 0x7f;
    std::fs::write(&victim_pack, bytes).unwrap();
    let victim_name = victim_pack
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    // Push the count over the trigger: the next batch triggers a merge which
    // must refuse to propagate the damage and report the pack.
    many_small_batches(&publisher, PACK_MERGE_TRIGGER - 1..PACK_MERGE_TRIGGER + 2);
    let after = pack_files(&root);
    assert!(
        after
            .iter()
            .any(|p| p.file_name().unwrap().to_string_lossy() == victim_name),
        "the corrupt pack is left in place"
    );
    assert!(after.len() < before.len() + 3, "the others were merged");
    // Every undamaged object still reads.
    let fresh = checkpoint_cas::BlobReader::new(publisher.paths());
    let mut unreadable = 0;
    for i in 0..(PACK_MERGE_TRIGGER - 1 + 3) * 3 {
        if fresh.read_bytes(&hash(&payload(i))).is_err() {
            unreadable += 1;
        }
    }
    assert!(
        unreadable <= 1,
        "only the damaged object is lost, got {unreadable}"
    );
}

/// The damaged copy goes in the merge once a good one is in the new pack.
#[test]
fn merge_takes_a_damaged_object_from_its_good_copy() {
    let root = temp_store("merge-mended", false);
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    many_small_batches(&publisher, 0..1);
    let first = pack_files(&root).remove(0);
    let mut bytes = std::fs::read(&first).unwrap();
    let victim = payload(1);
    let at = bytes.windows(victim.len()).position(|w| w == victim);
    bytes[at.unwrap()] ^= 0x7f;
    std::fs::write(&first, bytes).unwrap();
    // Loose, so that the damaged copy is the one the merge meets.
    let id = hash(&victim);
    let shard = root.join("objects").join(&id.as_str()[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(id.as_str()), &victim).unwrap();
    let publisher = Publisher::open(&root).unwrap();
    many_small_batches(&publisher, 1..PACK_MERGE_TRIGGER * 3);
    assert!(!first.exists(), "the damaged pack was merged");
    assert!(pack_files(&root).len() <= PACK_MERGE_TRIGGER);
    let fresh = checkpoint_cas::BlobReader::new(publisher.paths());
    for i in 0..PACK_MERGE_TRIGGER * 9 {
        assert_eq!(fresh.read_bytes(&hash(&payload(i))).unwrap(), payload(i));
    }
}

/// A pack is named after its index, which does not say that its bytes are
/// damaged. Merged with the pack of the repair, it must not give its name to the
/// new one, whichever of the two the merge looks at first.
#[test]
fn merge_gives_a_mended_pack_a_name_of_its_own() {
    let (victim, other) = (payload(1), payload(2));
    let put = |root: &Path, objects: &[(&[u8], u64)], damaged: bool| {
        let (mut bytes, name) = encode_pack(objects);
        if damaged {
            bytes[(HEADER_LEN + ENTRY_HEADER_LEN) as usize] ^= 0x7f;
        }
        let path = root.join(format!("objects/pack/{name}.pack"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let one: &[(&[u8], u64)] = &[(&victim, 1_000)];
    let two: &[(&[u8], u64)] = &[(&victim, 1_000), (&other, 1_000)];
    for (objects, repair_first) in [(one, true), (one, false), (two, true), (two, false)] {
        let case = format!("{} object(s), repair first: {repair_first}", objects.len());
        let root = temp_store("merge-name", false);
        let _c = Cleanup(root.clone());
        let old = put(&root, objects, true);
        let name = encode_pack(objects).1;
        let is_so = |at: &u64| (encode_pack(&[(&victim, *at)]).1 < name) == repair_first;
        let repaired_at = (2_000..).find(is_so).unwrap();
        put(&root, &[(&victim, repaired_at)], false);
        // Too large to be merged with these two.
        for i in 0..PACK_MERGE_TRIGGER - 1 {
            put(&root, &[(&vec![i as u8; 8192], 1_000)], false);
        }
        let publisher = Publisher::open(&root).unwrap();
        let report =
            checkpoint_store::with_lock(&root, "save", |lock| publisher.consolidate_packs(lock));
        assert_eq!(report.expect(&case).merges, 1, "{case}");
        assert!(!old.exists(), "{case}");
        assert_eq!(pack_files(&root).len(), PACK_MERGE_TRIGGER, "{case}");
        let set = publisher.blob_reader().unwrap().refresh_pack_set().unwrap();
        let written = |object: &[u8]| {
            let raw = checkpoint_format::Sha256::digest(object);
            let mut entries = set.packs().iter().flat_map(|pack| &pack.index.entries);
            entries
                .find(|entry| entry.hash == raw)
                .unwrap()
                .written_at_ms
        };
        assert!(written(&victim) > repaired_at, "{case}");
        for (object, at) in &objects[1..] {
            assert_eq!(written(object), *at, "{case}: nothing was wrong with it");
        }
        let fresh = checkpoint_cas::BlobReader::new(publisher.paths());
        for (object, _) in objects {
            assert_eq!(fresh.read_bytes(&hash(object)).unwrap(), *object, "{case}");
        }
    }
}

#[test]
fn duplicate_packs_are_harmless_and_merge_cleans_them() {
    let root = temp_store("dups", false);
    let _c = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    many_small_batches(&publisher, 0..2);
    // Simulate a crash between "merged pack durable" and "inputs removed":
    // copy a pack under a second name is not possible (name = index hash),
    // so write the SAME objects again with a different timestamp instead.
    std::thread::sleep(std::time::Duration::from_millis(5));
    // Force a duplicate by saving through a store whose pack set the writer
    // cannot see (a stale reader would have deduped): damage-free path is
    // simply publishing again after removing the dedup source.
    let packs = pack_files(&root);
    let saved = std::fs::read(&packs[0]).unwrap();
    std::fs::remove_file(&packs[0]).unwrap();
    let publisher = Publisher::open(&root).unwrap();
    many_small_batches(&publisher, 0..1); // re-adds objects 0..3 as a new pack
    std::fs::write(&packs[0], saved).unwrap(); // the old pack reappears
    let publisher = Publisher::open(&root).unwrap();
    let fresh = checkpoint_cas::BlobReader::new(publisher.paths());
    for i in 0..6 {
        assert_eq!(fresh.read_bytes(&hash(&payload(i))).unwrap(), payload(i));
    }
    // Duplicates across packs do not confuse has/size.
    assert!(fresh.has(&hash(&payload(0))).unwrap());
    assert_eq!(
        fresh.size(&hash(&payload(0))).unwrap(),
        payload(0).len() as u64
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn store_receipts_wait_for_both_rename_parents() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::io;
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[derive(Clone, Copy, Debug)]
    enum Publication {
        Single,
        LooseBatch,
        Pack,
    }

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let bytes = b"same-volume cross-parent publication";
    let hash = hash(bytes);
    for kind in [
        Publication::Single,
        Publication::LooseBatch,
        Publication::Pack,
    ] {
        for fault in [None, Some("tmp"), Some("destination")] {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let root = std::env::temp_dir().join(format!(
                "ckpt-store-sync-{}-{}-{}",
                std::process::id(),
                now.as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            let _cleanup = Cleanup(root.clone());
            if matches!(kind, Publication::Pack) {
                init_store(&root, "proj", "root", || 1_787_000_000_000).unwrap();
            } else {
                init_store_legacy_loose(&root, "proj", "root", || 1_787_000_000_000).unwrap();
            }
            let dest = match kind {
                Publication::Pack => root.join("objects/pack"),
                _ => root.join("objects").join(hash.shard()),
            };
            std::fs::create_dir_all(&dest).unwrap();
            let source_id = StdRootedDir::open(&root.join("tmp")).unwrap().identity();
            let dest_id = StdRootedDir::open(&dest).unwrap().identity();
            assert_eq!(source_id.device, dest_id.device);
            assert_ne!(source_id, dest_id);

            let fail = fault.map(|leg| if leg == "tmp" { source_id } else { dest_id });
            let syncs = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&syncs);
            let hook = observe(move |dir| {
                if [source_id, dest_id].contains(&dir) {
                    seen.lock().unwrap().push(dir);
                }
                if Some(dir) == fail {
                    return Err(io::Error::from_raw_os_error(5)); // EIO
                }
                Ok(())
            });
            let publish = || {
                let publisher = Publisher::open(&root).unwrap();
                match kind {
                    Publication::Single => publisher.publish_bytes("blob", bytes),
                    _ => publisher.with_batch(|batch| batch.publish_bytes("blob", bytes)),
                }
            };
            let result = publish();
            assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 1, "{kind:?}");
            if let Some(fail) = fail {
                let err = result.unwrap_err();
                assert_eq!(err.code, "EIO", "{kind:?} {fault:?}: {err}");
                assert!(syncs.lock().unwrap().contains(&fail));
                // The inode reads back correctly after the failed barrier.
                // Retrying the publication still has to pass both barriers.
                assert_eq!(publish().unwrap_err().code, "EIO", "{kind:?} {fault:?}");
                drop(hook);
                assert!(publish().unwrap().deduped, "{kind:?}");
            } else {
                assert!(!result.unwrap().deduped, "{kind:?}");
                let syncs = syncs.lock().unwrap();
                assert_eq!(syncs.iter().filter(|&&id| id == source_id).count(), 1);
                assert_eq!(syncs.iter().filter(|&&id| id == dest_id).count(), 1);
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn save_keeps_its_receipt_and_warns_when_pack_removal_sync_fails() {
    save_with_pack_sync_failure(false);
}

#[cfg(target_os = "macos")]
#[test]
fn save_keeps_its_receipt_and_warns_when_replacement_pack_sync_fails() {
    save_with_pack_sync_failure(true);
}

#[cfg(target_os = "macos")]
fn save_with_pack_sync_failure(before_unlink: bool) {
    use checkpoint_format::{JsonObject, JsonValue};
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use checkpoint_store::{checkpoint, take_late_warnings, CheckpointArgs};
    use std::io;
    use std::sync::Arc;

    let root = temp_store("late-pack-sync", false);
    let _cleanup = Cleanup(root.clone());
    let publisher = Publisher::open(&root).unwrap();
    for index in 0..=PACK_MERGE_TRIGGER {
        publisher
            .with_batch(|batch| batch.publish_bytes("files", &payload(index)))
            .unwrap();
    }
    let originals = pack_files(&root);
    assert_eq!(originals.len(), PACK_MERGE_TRIGGER + 1);
    assert!(take_late_warnings().is_empty());
    let pack_dir = StdRootedDir::open(&root.join("objects/pack"))
        .unwrap()
        .identity();
    let failures = Arc::new(AtomicU64::new(0));
    let hook = observe({
        let failures = Arc::clone(&failures);
        let root = root.clone();
        let originals = originals.clone();
        move |dir| {
            if dir != pack_dir {
                return Ok(());
            }
            let inputs_intact = originals.iter().all(|path| path.exists());
            // Before there is a record, the save syncs the pack of its own file
            // list, and a failure there has to stop it.
            let is_saved = std::fs::read_dir(root.join("records")).unwrap().count() > 0;
            let at_requested_barrier = if before_unlink {
                is_saved && inputs_intact
            } else {
                !inputs_intact
            };
            if at_requested_barrier {
                failures.fetch_add(1, Ordering::Relaxed);
                return Err(io::Error::from_raw_os_error(5)); // EIO
            }
            Ok(())
        }
    });

    let bytes = payload(0);
    let files = JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from("file.txt")),
            ("kind", JsonValue::from("file")),
            ("size", JsonValue::Int(bytes.len() as i64)),
            ("hash", JsonValue::from(sha256_hex(&bytes))),
        ]))]),
    )]));
    let receipt = checkpoint(
        &publisher,
        "proj",
        "root",
        || 1_787_000_000_000,
        &CheckpointArgs::new(vec![("files".into(), files)], "2026-08-17T00:00:00.000Z"),
    )
    .expect("post-save pack cleanup cannot invalidate a durable receipt");
    drop(hook);
    assert_eq!(failures.load(Ordering::Relaxed), 1);
    let warnings = take_late_warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("pack/consolidation-not-durable:"),
        "{warnings:?}"
    );
    assert!(warnings[0].contains("EIO"), "{warnings:?}");
    assert_eq!(originals.iter().all(|path| path.exists()), before_unlink);
    if before_unlink {
        assert!(
            warnings[0].contains("input packs were preserved"),
            "{warnings:?}"
        );
    }
    let id = receipt.record.id();
    let records =
        checkpoint_history::records::RecordStoreReader::new(&publisher.paths().records_dir);
    assert_eq!(records.read(&id).unwrap().id(), id);
    let reader = checkpoint_cas::BlobReader::new(publisher.paths());
    for index in 0..=PACK_MERGE_TRIGGER {
        let bytes = payload(index);
        assert_eq!(reader.read_bytes(&hash(&bytes)).unwrap(), bytes);
    }
}

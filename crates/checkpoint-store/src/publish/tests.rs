#![cfg(test)]

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use super::*;

pub(super) struct TempRoot(pub(super) PathBuf);

impl TempRoot {
    pub(super) fn new() -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-publish-{}-{}-{}",
            std::process::id(),
            now.as_nanos(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempRoot(path)
    }

    fn publisher(&self) -> Publisher {
        Publisher::open(&self.0).unwrap()
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// putBytes parity: address = sha256 of bytes, filed at objects/<hh>/<hash>.
#[test]
fn published_bytes_land_at_their_sha256_address() {
    let root = TempRoot::new();
    let pubr = root.publisher();
    let receipt = pubr.publish_bytes("blob", b"hello").unwrap();
    assert_eq!(
        receipt.hash.as_str(),
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    assert_eq!(receipt.size, 5);
    assert!(!receipt.deduped);
    let stored = root
        .0
        .join("objects/2c/2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
    assert_eq!(std::fs::read(stored).unwrap(), b"hello");
}

/// A pre-existing address short-circuits with deduped=true.
#[test]
fn republishing_identical_bytes_dedupes() {
    let root = TempRoot::new();
    let pubr = root.publisher();
    let first = pubr.publish_bytes("blob", b"same").unwrap();
    assert!(!first.deduped);
    // Corrupt nothing; just republish.
    let second = pubr.publish_bytes("blob", b"same").unwrap();
    assert_eq!(second.hash, first.hash);
    assert!(second.deduped);
    assert_eq!(second.size, first.size);
}

/// Staging is confined to tmp/ with the pinned filename shape; after a
/// successful promote no staging orphan remains anywhere.
#[test]
fn no_staging_orphans_after_a_clean_publish() {
    let root = TempRoot::new();
    let pubr = root.publisher();
    pubr.publish_bytes("blob", b"x").unwrap();
    let leftovers: Vec<String> = std::fs::read_dir(root.0.join("tmp"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        leftovers.is_empty(),
        "unexpected staging leftovers: {leftovers:?}"
    );
}

/// Promote failure sweeps the staging file and rethrows.
///
/// The blocking must sit BETWEEN staging and promote: anything at
/// the target address dedupes short, and a non-directory at `objects/` or
/// its shard refuses the presence walk BEFORE staging. A read-only shard
/// directory is the one deterministic post-stage failure: the presence
/// walk only needs r-x, ensure_dir_all only opens existing components,
/// and the rename needs +w — EACCES after the staged file is fsynced.
#[cfg(unix)]
#[test]
fn promote_failure_sweeps_staging_and_rethrows() {
    use std::os::unix::fs::PermissionsExt;

    let root = TempRoot::new();
    let pubr = root.publisher();
    // Root ignores directory write bits; skip rather than lie green.
    let probe = root.0.join(".probe");
    std::fs::write(&probe, b"").unwrap();
    use std::os::unix::fs::MetadataExt;
    if std::fs::metadata(&probe).unwrap().uid() == 0 {
        return; // root ignores directory write bits; skip rather than lie green
    }

    let bytes = b"blocked-by-perms";
    let hash = ContentHash::new(sha256_hex(bytes)).unwrap();
    let shard = root.0.join(format!("objects/{}", hash.shard()));
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o555)).unwrap();

    let err = pubr.publish_bytes("blob", bytes).unwrap_err();

    // Typed propagation, not a raw errno leak.
    assert_eq!(err.code, "EACCES");
    // The staged file was swept: tmp/ holds no leftovers.
    let leftovers: Vec<String> = std::fs::read_dir(root.0.join("tmp"))
        .expect("tmp exists — staging happened")
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(leftovers.is_empty(), "staging swept, got {leftovers:?}");
    // The target address still holds no object.
    assert!(!shard.join(hash.as_str()).exists());

    // Restore perms so Drop can clean up.
    std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// CORRUPT-OBJECT REPAIR (replaces the old refuse-forever pin): corrupt
/// bytes at a valid address no longer block the publish. The damaged bytes
/// are MOVED to `quarantine/<hash>.<8hex of actual>.bin`, the verified bytes
/// are republished, the receipt carries the repair report, and no staging
/// file leaks into tmp/. (The full matrix lives in tests/cas_repair.rs.)
#[test]
fn dedup_onto_a_corrupt_object_is_repaired_into_quarantine() {
    let root = TempRoot::new();
    let pubr = root.publisher();
    let bytes = b"payload-for-corruption";
    let receipt = pubr.publish_bytes("blob", bytes).unwrap();
    assert!(!receipt.deduped);
    assert!(receipt.repaired.is_none());

    // The adversary plants corrupt bytes at the valid address.
    let rel = format!("objects/{}/{}", receipt.hash.shard(), receipt.hash.as_str());
    let address = root.0.join(&rel);
    let damaged = b"corrupt-not-the-payload";
    std::fs::write(&address, damaged).unwrap();

    let repaired = pubr.publish_bytes("blob", bytes).unwrap();
    assert!(!repaired.deduped);
    let quarantined = repaired
        .repaired
        .expect("repair reported")
        .quarantined
        .expect("damaged bytes filed");
    assert_eq!(
        quarantined,
        format!(
            "quarantine/{}.{}.bin",
            receipt.hash.as_str(),
            &sha256_hex(damaged)[..8]
        )
    );
    // Verified bytes at the address; damaged bytes preserved, not deleted.
    assert_eq!(std::fs::read(&address).unwrap(), bytes);
    assert_eq!(std::fs::read(root.0.join(&quarantined)).unwrap(), damaged);
    // No staging leftovers.
    let leftovers: Vec<String> = std::fs::read_dir(root.0.join("tmp"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(leftovers.is_empty(), "tmp swept, got {leftovers:?}");
}

/// ROLE-DERIVED SIZE GATE: an object of the WRONG LENGTH at a valid address
/// is detected WITHOUT hashing it against the payload (size gate) and is
/// repaired like any other damaged regular file; the quarantine name still
/// derives from the damaged bytes' real hash.
#[test]
fn dedup_onto_a_wrong_length_object_is_repaired() {
    let root = TempRoot::new();
    let pubr = root.publisher();
    let bytes = b"size-gate-payload";
    let receipt = pubr.publish_bytes("blob", bytes).unwrap();

    // Plant a wrong-LENGTH occupant (same prefix, different length).
    let rel = format!("objects/{}/{}", receipt.hash.shard(), receipt.hash.as_str());
    let address = root.0.join(&rel);
    let damaged = b"size-gate-payload-trailing";
    std::fs::write(&address, damaged).unwrap();

    let repaired = pubr.publish_bytes("blob", bytes).unwrap();
    let quarantined = repaired.repaired.unwrap().quarantined.unwrap();
    assert!(quarantined.ends_with(&format!("{}.bin", &sha256_hex(damaged)[..8])));
    assert_eq!(std::fs::read(&address).unwrap(), bytes);
    assert_eq!(std::fs::read(root.0.join(quarantined)).unwrap(), damaged);
}

/// Same-length wrong BYTES are repaired through the rehash arm.
#[test]
fn dedup_onto_same_length_wrong_bytes_is_repaired() {
    let root = TempRoot::new();
    let pubr = root.publisher();
    let bytes = b"equal-length-A";
    let receipt = pubr.publish_bytes("blob", bytes).unwrap();
    assert_eq!(bytes.len(), b"equal-length-B".len());

    let rel = format!("objects/{}/{}", receipt.hash.shard(), receipt.hash.as_str());
    let address = root.0.join(&rel);
    std::fs::write(&address, b"equal-length-B").unwrap();

    let repaired = pubr.publish_bytes("blob", bytes).unwrap();
    let quarantined = repaired.repaired.unwrap().quarantined.unwrap();
    assert_eq!(std::fs::read(&address).unwrap(), bytes);
    assert_eq!(
        std::fs::read(root.0.join(quarantined)).unwrap(),
        b"equal-length-B"
    );
}

/// STORE-ROOT REPLACEMENT: between validation and publish the whole root
/// directory is swapped for a fresh one. The publish fails TYPED
/// (`fs/root-identity-changed`), nothing lands in the replacement tree,
/// and outside sentinels prove nothing escaped.
#[test]
fn store_root_replaced_between_validation_and_publish_fails_typed() {
    let base = TempRoot::new();
    let root_path = base.0.join("store");
    std::fs::create_dir(&root_path).unwrap();
    let pubr = Publisher::open(&root_path).unwrap();

    // Outside sentinel: a sibling directory a redirected write could hit.
    let outside = base.0.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("sentinel"), b"untouched").unwrap();

    // Swap: rename the witnessed root away, put a fresh dir at its name.
    let old = base.0.join("store-old");
    std::fs::rename(&root_path, &old).unwrap();
    std::fs::create_dir(&root_path).unwrap();

    let err = pubr.publish_bytes("blob", b"escape").unwrap_err();
    assert_eq!(err.code, "fs/root-identity-changed", "{err}");

    // Nothing was written through the replaced path…
    let planted: Vec<String> = std::fs::read_dir(&root_path)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(planted.is_empty(), "fresh replacement tree got {planted:?}");
    // …and nothing escaped outside.
    assert_eq!(
        std::fs::read(outside.join("sentinel")).unwrap(),
        b"untouched"
    );
    let outside_entries: Vec<String> = std::fs::read_dir(&outside)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(outside_entries, vec!["sentinel".to_string()]);
    // The detached original tree holds no published object either: the
    // refusal fired BEFORE staging.
    let old_entries: Vec<String> = std::fs::read_dir(&old)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(old_entries.is_empty(), "old tree got {old_entries:?}");
}

/// STORE-ROOT REPLACEMENT via SYMLINK: the root name re-linked at a
/// directory OUTSIDE the original tree must fail typed and never write
/// through the link.
#[cfg(unix)]
#[test]
fn store_root_relinked_to_a_symlink_outside_fails_typed() {
    let base = TempRoot::new();
    let root_path = base.0.join("store");
    std::fs::create_dir(&root_path).unwrap();
    let pubr = Publisher::open(&root_path).unwrap();

    let decoy = base.0.join("decoy-store");
    std::fs::create_dir(&decoy).unwrap();
    std::fs::write(decoy.join("sentinel"), b"untouched").unwrap();

    std::fs::remove_dir(&root_path).unwrap();
    std::os::unix::fs::symlink(&decoy, &root_path).unwrap();

    let err = pubr.publish_bytes("blob", b"escape").unwrap_err();
    assert_eq!(err.code, "fs/root-identity-changed", "{err}");
    // The symlink target holds only the sentinel: nothing followed.
    let entries: Vec<String> = std::fs::read_dir(&decoy)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(entries, vec!["sentinel".to_string()]);
}

/// TMP REPLACEMENT: `<root>/tmp` swapped for a symlink pointing OUTSIDE
/// the root mid-flight — staging refuses typed instead of following it,
/// and the outside directory stays untouched.
#[cfg(unix)]
#[test]
fn tmp_replaced_by_an_outside_symlink_is_never_followed() {
    let base = TempRoot::new();
    let pubr = base.publisher();

    let outside = base.0.join("outside-tmp");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("sentinel"), b"untouched").unwrap();

    // Adversarial swap before the publish's staging step.
    let tmp = base.0.join("tmp");
    let _ = std::fs::remove_dir_all(&tmp);
    std::os::unix::fs::symlink(&outside, &tmp).unwrap();

    let err = pubr.publish_bytes("blob", b"escape-via-tmp").unwrap_err();
    assert_eq!(err.code, "fs/type-mismatch", "{err}");

    // The link target holds only the sentinel: staging never followed.
    let entries: Vec<String> = std::fs::read_dir(&outside)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(entries, vec!["sentinel".to_string()]);
}

/// SHARD REPLACEMENT: `objects/<hh>` replaced by a symlink to another
/// directory — inside the root or outside it — refuses typed and writes
/// nothing through the link.
#[cfg(unix)]
#[test]
fn shard_replaced_by_a_symlink_refuses_promotion() {
    for target_inside_root in [true, false] {
        let base = TempRoot::new();
        let pubr = base.publisher();

        let objects = base.0.join("objects");
        std::fs::create_dir(&objects).unwrap();
        let inside_decoy = objects.join("decoy");
        std::fs::create_dir(&inside_decoy).unwrap();
        let outside_decoy = base.0.join("outside-shard");
        std::fs::create_dir(&outside_decoy).unwrap();
        std::fs::write(outside_decoy.join("sentinel"), b"untouched").unwrap();

        let bytes = b"shard-swap-probe";
        let hash = ContentHash::new(sha256_hex(bytes)).unwrap();
        let shard_link = objects.join(hash.shard());
        let target = if target_inside_root {
            inside_decoy.clone()
        } else {
            outside_decoy.clone()
        };
        std::os::unix::fs::symlink(&target, &shard_link).unwrap();

        let err = pubr.publish_bytes("blob", bytes).unwrap_err();
        assert_eq!(
            err.code, "fs/type-mismatch",
            "{err} (inside={target_inside_root})"
        );

        // Neither decoy received the object; the outside sentinel stands.
        assert!(std::fs::read_dir(&inside_decoy).unwrap().next().is_none());
        let entries: Vec<String> = std::fs::read_dir(&outside_decoy)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(entries, vec!["sentinel".to_string()]);
        // And no staging leaked into tmp/.
        if let Ok(entries) = std::fs::read_dir(base.0.join("tmp")) {
            let leftovers: Vec<String> = entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            assert!(leftovers.is_empty(), "tmp swept, got {leftovers:?}");
        }
    }
}

/// RENAME RACE: while a burst of publishes runs, an adversary repeatedly
/// swaps the `objects/` tree. Every outcome is complete-or-refused, zero
/// partial files exist anywhere under objects/, every staged file is
/// consumed or swept (tmp/ ends empty), and sentinels stand.
#[test]
fn concurrent_shard_swaps_yield_complete_or_refused_never_partial() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    let base = TempRoot::new();
    let root_path = base.0.join("store");
    std::fs::create_dir(&root_path).unwrap();
    std::fs::write(root_path.join("sentinel"), b"untouched").unwrap();

    let publisher = Arc::new(Publisher::open(&root_path).unwrap());

    let stop = Arc::new(AtomicBool::new(false));
    let racer_stop = stop.clone();
    let racer_root = root_path.clone();
    let racer = thread::spawn(move || {
        let objects = racer_root.join("objects");
        let mut generation = 0u64;
        while !racer_stop.load(Ordering::SeqCst) {
            generation += 1;
            // Swap: move the live tree aside, discard it, start fresh.
            let _ = std::fs::rename(&objects, racer_root.join("objects.away"));
            let _ = std::fs::remove_dir_all(racer_root.join("objects.away"));
            let _ = std::fs::create_dir(&objects);
            let _ = generation;
            thread::sleep(std::time::Duration::from_micros(200));
            thread::yield_now();
        }
    });

    const THREADS: usize = 4;
    const PUBLISHES_PER_THREAD: usize = 40;
    // Rounds until the racer has won at least one swap: on Windows a rename
    // of a directory with open handles beneath it fails, so one round can
    // pass without a single refusal and the property below goes unchecked.
    const MAX_ROUNDS: usize = 50;
    type PublishResult = (Vec<u8>, Result<PublishedReceipt, CheckpointError>);
    let mut all: Vec<Vec<PublishResult>> = Vec::new();
    for round in 0..MAX_ROUNDS {
        let mut handles = Vec::new();
        for t in 0..THREADS {
            let publisher = publisher.clone();
            handles.push(thread::spawn(move || {
                let mut results: Vec<PublishResult> = Vec::new();
                for i in 0..PUBLISHES_PER_THREAD {
                    let bytes =
                        format!("race-payload-{round}-{t}-{i}-{}", std::process::id()).into_bytes();
                    let receipt = publisher.publish_bytes("blob", &bytes);
                    results.push((bytes, receipt));
                }
                results
            }));
        }
        all.extend(handles.into_iter().map(|h| h.join().unwrap()));
        if all.iter().flatten().any(|(_, result)| result.is_err()) {
            break;
        }
    }
    stop.store(true, Ordering::SeqCst);
    racer.join().unwrap();

    let mut oks = 0usize;
    let mut refused = 0usize;
    for results in &all {
        for (bytes, result) in results {
            match result {
                Ok(receipt) => {
                    assert_eq!(receipt.hash.as_str(), sha256_hex(bytes));
                    assert!(!receipt.deduped);
                    oks += 1;
                }
                Err(err) => {
                    // Typed refusals only; every code names its class.
                    assert!(!err.code.is_empty(), "empty code: {err}");
                    refused += 1;
                }
            }
        }
    }
    assert!(oks > 0, "race refused everything; test exercised nothing");
    assert!(
        refused > 0,
        "racer never won a swap; test exercised nothing"
    );

    // ZERO PARTIALS: every regular file anywhere under objects/ hashes
    // to the address it sits at. A torn promote would violate this.
    fn assert_whole_objects(dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                assert_whole_objects(&path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                let name = entry.file_name().into_string().unwrap();
                assert_eq!(sha256_hex(&bytes), name, "partial/torn object at {path:?}");
            }
        }
    }
    assert_whole_objects(&root_path.join("objects"));

    // Every staging file was promoted away or swept through authority.
    let leftovers: Vec<String> = std::fs::read_dir(root_path.join("tmp"))
        .expect("tmp exists")
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        leftovers.is_empty(),
        "staging swept under race, got {leftovers:?}"
    );

    // Sentinels intact.
    assert_eq!(
        std::fs::read(root_path.join("sentinel")).unwrap(),
        b"untouched"
    );
}

/// A prehashed batch publication lands at the same address as a hashing
/// one; a malformed claim is ignored (the bytes are hashed instead).
#[test]
fn prehashed_batch_publication_matches_hashing_publication() {
    let root = TempRoot::new();
    let pubr = root.publisher();
    let want = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    let (a, b) = pubr
        .with_batch(|batch| {
            let a = batch.publish_bytes_prehashed("blob", b"hello", want)?;
            let b = batch.publish_bytes_prehashed("blob", b"hello!", "not a hash")?;
            Ok((a, b))
        })
        .unwrap();
    assert_eq!(a.hash.as_str(), want);
    assert_eq!(a.size, 5);
    assert_eq!(b.hash.as_str(), checkpoint_format::sha256_hex(b"hello!"));
    let blobs = pubr.blob_reader().unwrap();
    assert_eq!(blobs.read_bytes(&a.hash).unwrap(), b"hello");
    assert_eq!(blobs.read_bytes(&b.hash).unwrap(), b"hello!");
}

/// A first batch into a loose store that creates many shards syncs
/// `objects/` once for the chunk's new shards, not once per shard (#82),
/// and every new shard exists before anything is renamed into it.
#[cfg(target_os = "linux")]
#[test]
fn a_batch_creating_many_shards_syncs_objects_once_per_chunk() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    let root = TempRoot::new();
    let objects_dir = root.0.join("objects");
    std::fs::create_dir_all(&objects_dir).unwrap();
    std::fs::create_dir_all(root.0.join("tmp")).unwrap();
    let objects_id = StdRootedDir::open(&objects_dir).unwrap().identity();
    let pubr = root.publisher();

    // 32 blobs, each in its own shard: one chunk (fewer than 128 objects).
    let mut shards = BTreeSet::new();
    let blobs: Vec<Vec<u8>> = (0u32..10_000)
        .map(|i| format!("shard blob #{i}").into_bytes())
        .filter(|bytes| shards.insert(checkpoint_format::sha256_hex(bytes)[..2].to_string()))
        .take(32)
        .collect();
    assert_eq!(blobs.len(), 32);

    let objects_syncs = Arc::new(Mutex::new(0usize));
    // At the first `objects/` barrier every new shard exists and is still
    // empty: created first, synced, and only then renamed into.
    let first_barrier_ok = Arc::new(Mutex::new(None));
    let _hook = observe({
        let objects_syncs = Arc::clone(&objects_syncs);
        let first_barrier_ok = Arc::clone(&first_barrier_ok);
        let objects_dir = objects_dir.clone();
        let shards = shards.clone();
        move |dir| {
            if dir == objects_id {
                let mut count = objects_syncs.lock().unwrap();
                if *count == 0 {
                    let all_empty = shards.iter().all(|shard| {
                        std::fs::read_dir(objects_dir.join(shard))
                            .is_ok_and(|mut entries| entries.next().is_none())
                    });
                    *first_barrier_ok.lock().unwrap() = Some(all_empty);
                }
                *count += 1;
            }
            Ok(())
        }
    });
    let receipts = pubr
        .with_batch(|batch| {
            blobs
                .iter()
                .map(|bytes| batch.publish_bytes("blob", bytes))
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap();
    assert!(receipts.iter().all(|receipt| !receipt.deduped));
    // One barrier for the chunk's 32 new shard entries, one in the final
    // directory barriers (main: 32 + 1).
    assert_eq!(*objects_syncs.lock().unwrap(), 2);
    assert_eq!(*first_barrier_ok.lock().unwrap(), Some(true));
    let blobs_reader = pubr.blob_reader().unwrap();
    for (receipt, bytes) in receipts.iter().zip(&blobs) {
        assert_eq!(blobs_reader.read_bytes(&receipt.hash).unwrap(), *bytes);
    }
}

/// If the one `objects/` barrier for a chunk's new shards fails, every
/// shard directory the chunk created is removed again, so a retry re-runs
/// `mkdir` and its barrier rather than trusting unsynced entries (#82).
#[cfg(target_os = "linux")]
#[test]
fn a_failed_shard_barrier_removes_the_chunks_new_shards_and_a_retry_succeeds() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;

    let root = TempRoot::new();
    let objects_dir = root.0.join("objects");
    std::fs::create_dir_all(&objects_dir).unwrap();
    std::fs::create_dir_all(root.0.join("tmp")).unwrap();
    let objects_id = StdRootedDir::open(&objects_dir).unwrap().identity();
    let pubr = root.publisher();
    let blobs: Vec<Vec<u8>> = (0u32..8)
        .map(|i| format!("barrier blob #{i}").into_bytes())
        .collect();
    let publish = |pubr: &Publisher| {
        pubr.with_batch(|batch| {
            for bytes in &blobs {
                batch.publish_bytes("blob", bytes)?;
            }
            Ok(())
        })
    };

    let hook = observe(move |dir| {
        if dir == objects_id {
            Err(std::io::Error::from_raw_os_error(5))
        } else {
            Ok(())
        }
    });
    let error = publish(&pubr).expect_err("the objects/ barrier failure propagates");
    assert_eq!(error.code, "EIO", "{error}");
    drop(hook);
    let left: Vec<_> = std::fs::read_dir(&objects_dir).unwrap().collect();
    assert!(left.is_empty(), "new shards were left behind: {left:?}");

    publish(&pubr).unwrap();
    let blobs_reader = pubr.blob_reader().unwrap();
    for bytes in &blobs {
        let receipt = pubr.publish_bytes("blob", bytes).unwrap();
        assert!(receipt.deduped);
        assert_eq!(blobs_reader.read_bytes(&receipt.hash).unwrap(), *bytes);
    }
}

/// `ensure_dirs_for_publish` failing part way (a later path runs into a
/// regular file) still syncs the parent of the directories it already made
/// and keeps them, as creating them one at a time left them (#82).
#[cfg(target_os = "linux")]
#[test]
fn a_mkdir_failure_part_way_keeps_the_directories_already_created_and_synced() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    let root = TempRoot::new();
    let objects_dir = root.0.join("objects");
    std::fs::create_dir_all(&objects_dir).unwrap();
    std::fs::write(objects_dir.join("zz"), b"not a directory").unwrap();
    let objects_id = StdRootedDir::open(&objects_dir).unwrap().identity();
    let rooted = StdRootedDir::open(&root.0).unwrap();

    let syncs = Arc::new(AtomicUsize::new(0));
    let _hook = observe({
        let syncs = Arc::clone(&syncs);
        move |dir| {
            if dir == objects_id {
                syncs.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
    });
    let rels: Vec<String> = ["objects/aa", "objects/ab", "objects/zz/deeper"]
        .map(String::from)
        .to_vec();
    rooted
        .ensure_dirs_for_publish(&rels)
        .expect_err("objects/zz is a file");
    assert_eq!(
        syncs.load(Ordering::SeqCst),
        1,
        "one barrier for what was made"
    );
    assert!(objects_dir.join("aa").is_dir() && objects_dir.join("ab").is_dir());
}

/// macOS: `durable_write` that creates its parent chain syncs each new
/// directory's parent at `mkdir` time, before the destination directory, and
/// a write into an existing directory syncs none of its ancestors (#82; the
/// Linux matrix is `checkpoint-fs` `rooted::tests`).
#[cfg(target_os = "macos")]
#[test]
fn durable_write_syncs_created_parents_at_mkdir_on_macos() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::{PublishOptions, StdRootedDir};
    use std::sync::{Arc, Mutex};

    let root = TempRoot::new();
    let rooted = StdRootedDir::open(&root.0).unwrap();
    let root_id = rooted.identity();
    let owner = std::thread::current().id();
    let synced = Arc::new(Mutex::new(Vec::new()));
    // What existed at each barrier: (a/b exists, a/b/first.txt exists).
    let seen_at = Arc::new(Mutex::new(Vec::new()));
    let _hook = observe({
        let synced = Arc::clone(&synced);
        let seen_at = Arc::clone(&seen_at);
        let base = root.0.clone();
        move |dir| {
            if std::thread::current().id() == owner {
                synced.lock().unwrap().push(dir);
                seen_at.lock().unwrap().push((
                    base.join("a/b").exists(),
                    base.join("a/b/first.txt").exists(),
                ));
            }
            Ok(())
        }
    });
    let take = || std::mem::take(&mut *synced.lock().unwrap());

    assert!(
        rooted
            .durable_write("a/b/first.txt", b"one", PublishOptions::DURABLE)
            .unwrap()
            .dir_synced
    );
    let a_id = StdRootedDir::open(&root.0.join("a")).unwrap().identity();
    let ab_id = StdRootedDir::open(&root.0.join("a/b")).unwrap().identity();
    let first = take();
    assert_eq!(
        first.get(..3),
        Some(&[root_id, a_id, ab_id][..]),
        "{first:?}"
    );
    // The root's barrier ran before `a/b` existed, `a`'s before the file did.
    let seen = std::mem::take(&mut *seen_at.lock().unwrap());
    assert_eq!(
        seen.get(..2),
        Some(&[(false, false), (true, false)][..]),
        "{seen:?}"
    );

    assert!(
        rooted
            .durable_write("a/b/second.txt", b"two", PublishOptions::DURABLE)
            .unwrap()
            .dir_synced
    );
    let second = take();
    assert_eq!(second.first(), Some(&ab_id), "{second:?}");
    assert!(
        !second.contains(&root_id) && !second.contains(&a_id),
        "{second:?}"
    );
}

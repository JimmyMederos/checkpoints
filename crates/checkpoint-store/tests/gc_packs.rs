//! GC over packed objects: inventory, the grace window read from the index's
//! `written_at_ms` (never the pack file's mtime), per-object receipts, pack
//! rewrite with rehash, and refusals when a pack cannot be trusted.

#[allow(dead_code)]
#[path = "gc/support.rs"]
mod support;

use std::path::{Path, PathBuf};

use checkpoint_cas::pack::encode_pack;
use checkpoint_cas::BlobReader;
use checkpoint_format::{layout, sha256_hex, ContentHash, JsonValue};
use checkpoint_store::{garbage_collect, GcRequest};

/// The clock: year 2100 in ms. The grace window is one hour.
const NOW: &str = "4102444800000";
const NOW_MS: u64 = 4_102_444_800_000;

fn old() -> u64 {
    1_000
}
fn young() -> u64 {
    NOW_MS - 1_000
}

/// A loose blob of the fixture (reachable).
fn reachable_blob(root: &Path) -> Vec<u8> {
    let path = std::fs::read_dir(root.join("objects"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name() != "pack")
        .flat_map(|shard| std::fs::read_dir(shard.path()).unwrap())
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::read(path).unwrap()
}

fn write_pack(root: &Path, objects: &[(&[u8], u64)]) -> PathBuf {
    let (bytes, name) = encode_pack(objects);
    std::fs::create_dir_all(root.join("objects/pack")).unwrap();
    let path = root.join(format!("objects/pack/{name}.pack"));
    std::fs::write(&path, bytes).unwrap();
    path
}

fn packs(root: &Path) -> Vec<PathBuf> {
    match std::fs::read_dir(root.join("objects/pack")) {
        Ok(dir) => dir.flatten().map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    }
}

fn readable(root: &Path, bytes: &[u8]) -> bool {
    BlobReader::new(&layout(root))
        .read_bytes(&ContentHash::new(sha256_hex(bytes)).unwrap())
        .is_ok()
}

fn gc(
    root: &Path,
    consented: bool,
) -> Result<checkpoint_store::GcOutcome, checkpoint_format::CheckpointError> {
    support::with_clock(NOW, || {
        garbage_collect(GcRequest {
            root: root.to_path_buf(),
            consented,
            project_id: None,
        })
    })
}

fn ids(payload: &checkpoint_format::JsonObject, key: &str) -> Vec<String> {
    let JsonValue::Array(rows) = payload.get(key).unwrap() else {
        panic!("{key} is not an array");
    };
    let mut out: Vec<String> = rows
        .iter()
        .map(|row| {
            row.as_object()
                .unwrap()
                .get("id")
                .and_then(JsonValue::as_str)
                .unwrap()
                .to_string()
        })
        .collect();
    out.sort();
    out
}

#[test]
fn preview_lists_packed_collectables_and_withholds_young_ones_by_index_time() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let (a, b, c) = (
        b"old orphan a\n".to_vec(),
        b"old orphan b\n".to_vec(),
        b"young orphan\n".to_vec(),
    );
    let pack = write_pack(
        &root,
        &[(&a, old()), (&b, old()), (&c, young()), (&survivor, old())],
    );
    // The pack FILE is brand new (mtime = now), which is irrelevant: age is
    // the index's written_at_ms.
    assert!(pack.metadata().unwrap().modified().is_ok());
    let outcome = gc(&root, false).unwrap();
    let mut want = vec![sha256_hex(&a), sha256_hex(&b)];
    want.sort();
    assert_eq!(ids(&outcome.payload, "collectable"), want);
    assert_eq!(
        ids(&outcome.payload, "withheld_young"),
        vec![sha256_hex(&c)]
    );
    assert!(readable(&root, &a), "a preview deletes nothing");
}

#[test]
fn sweep_rewrites_the_pack_keeps_survivors_and_writes_per_object_receipts() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let (a, b, c) = (
        b"old orphan a\n".to_vec(),
        b"old orphan b\n".to_vec(),
        b"young orphan\n".to_vec(),
    );
    let old_pack = write_pack(
        &root,
        &[(&a, old()), (&b, old()), (&c, young()), (&survivor, old())],
    );
    let outcome = gc(&root, true).unwrap();
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    assert_eq!(sweep.get("swept_objects"), Some(&JsonValue::Int(2)));
    assert!(!old_pack.exists(), "the old pack is gone");
    let remaining = packs(&root);
    assert_eq!(remaining.len(), 1, "one replacement pack");
    assert!(!readable(&root, &a));
    assert!(!readable(&root, &b));
    assert!(
        readable(&root, &c),
        "the young orphan survives, still packed"
    );
    assert!(readable(&root, &survivor));
    // The replacement carries the young object's ORIGINAL timestamp.
    let set = BlobReader::new(&layout(&root)).pack_set().unwrap();
    let entry = set.packs()[0]
        .index
        .find(&checkpoint_cas::pack::raw_from_hex(&sha256_hex(&c)).unwrap())
        .copied()
        .unwrap();
    assert_eq!(entry.written_at_ms, young());
    // Receipts: per object, kind blob.
    let run = std::fs::read_dir(root.join("gc"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .unwrap();
    let swept = std::fs::read_to_string(run.join("swept.jsonl")).unwrap();
    for id in [sha256_hex(&a), sha256_hex(&b)] {
        assert!(
            swept
                .lines()
                .any(|l| l.contains(&format!("\"id\":\"{id}\""))
                    && l.contains("\"kind\":\"blob\"")
                    && l.contains("\"present\":true")),
            "no swept row for {id}"
        );
    }
    // A second run finds nothing left to collect.
    let again = gc(&root, true).unwrap();
    let sweep = again.payload.get("sweep").unwrap().as_object().unwrap();
    assert_eq!(sweep.get("swept_objects"), Some(&JsonValue::Int(0)));
}

#[test]
fn a_pack_of_only_garbage_is_removed_without_a_replacement() {
    let root = support::fixture();
    let (a, b) = (b"garbage a\n".to_vec(), b"garbage b\n".to_vec());
    write_pack(&root, &[(&a, old()), (&b, old())]);
    gc(&root, true).unwrap();
    assert!(packs(&root).is_empty());
    assert!(!readable(&root, &a));
}

#[test]
fn a_duplicate_across_loose_and_pack_loses_every_copy() {
    let root = support::fixture();
    let a = b"both loose and packed\n".to_vec();
    write_pack(&root, &[(&a, old())]);
    let id = sha256_hex(&a);
    let loose = root.join("objects").join(&id[..2]).join(&id);
    std::fs::create_dir_all(loose.parent().unwrap()).unwrap();
    std::fs::write(&loose, &a).unwrap();
    // Make the loose copy old too.
    let file = std::fs::File::options().write(true).open(&loose).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
        .unwrap();
    drop(file);
    gc(&root, true).unwrap();
    assert!(!loose.exists());
    assert!(!readable(&root, &a));
}

/// Damage the bytes of one object inside a pack.
fn damage(pack: &Path, object: &[u8]) {
    let mut bytes = std::fs::read(pack).unwrap();
    let at = bytes
        .windows(object.len())
        .position(|window| window == object)
        .unwrap();
    bytes[at] ^= 0xff;
    std::fs::write(pack, bytes).unwrap();
}

fn remove_loose(root: &Path, object: &[u8]) {
    let hash = sha256_hex(object);
    std::fs::remove_file(root.join("objects").join(&hash[..2]).join(&hash)).unwrap();
}

/// What a save leaves that wrote a damaged object anew. The sweep takes the
/// good copy, wherever it is, and the damaged one goes.
#[test]
fn a_damaged_survivor_is_taken_from_its_good_copy() {
    for loose in [false, true] {
        let root = support::fixture();
        let survivor = reachable_blob(&root);
        let a = b"old orphan a\n".to_vec();
        let pack = write_pack(&root, &[(&a, old()), (&survivor, old())]);
        damage(&pack, &survivor);
        if !loose {
            write_pack(&root, &[(&survivor, young())]);
            remove_loose(&root, &survivor);
        }
        assert!(readable(&root, &survivor));
        gc(&root, true).unwrap();
        assert!(!pack.exists() && !readable(&root, &a), "loose: {loose}");
        assert!(readable(&root, &survivor), "loose: {loose}");
        for left in packs(&root) {
            let bytes = std::fs::read(&left).unwrap();
            assert!(bytes.windows(survivor.len()).any(|w| w == survivor));
        }
        gc(&root, true).unwrap();
    }
}

/// The new pack would have the name of a damaged one that is there already, as
/// one of a collection that was stopped can be.
#[test]
fn a_mended_survivor_does_not_meet_its_damaged_twin() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let a = b"old orphan a\n".to_vec();
    let pack = write_pack(&root, &[(&survivor, old()), (&a, old())]);
    let twin = write_pack(&root, &[(&survivor, old())]);
    damage(&pack, &survivor);
    damage(&twin, &survivor);
    write_pack(&root, &[(&survivor, young())]);
    remove_loose(&root, &survivor);
    gc(&root, true).unwrap();
    assert!(!pack.exists() && !readable(&root, &a));
    assert!(readable(&root, &survivor));
    gc(&root, true).unwrap();
}

#[test]
fn a_damaged_survivor_refuses_the_sweep_before_anything_is_removed() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let a = b"old orphan a\n".to_vec();
    let pack = write_pack(&root, &[(&a, old()), (&survivor, old())]);
    damage(&pack, &survivor);
    remove_loose(&root, &survivor);
    let err = gc(&root, true).unwrap_err();
    assert_eq!(err.code, "gc/cannot-assess");
    assert!(pack.exists(), "the damaged pack is untouched");
    assert!(readable(&root, &a), "nothing was swept");
}

#[test]
fn an_unreadable_pack_makes_the_plan_refuse() {
    let root = support::fixture();
    let pack = write_pack(&root, &[(b"x\n", old())]);
    let len = pack.metadata().unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&pack)
        .unwrap()
        .set_len(len - 5)
        .unwrap();
    for consented in [false, true] {
        let err = gc(&root, consented).unwrap_err();
        assert_eq!(err.code, "gc/cannot-assess");
    }
    assert!(pack.exists());
}

#[test]
fn an_unknown_file_in_the_pack_directory_makes_the_plan_refuse() {
    let root = support::fixture();
    write_pack(&root, &[(b"x\n", old())]);
    std::fs::write(root.join("objects/pack/README"), b"hi").unwrap();
    assert_eq!(gc(&root, false).unwrap_err().code, "gc/cannot-assess");
}

fn run_paused_at_planned_before_receipts(
    root: &Path,
    while_paused: impl FnOnce(),
) -> Result<checkpoint_store::GcOutcome, checkpoint_format::CheckpointError> {
    let signal = checkpoint_testdir::TestDir::adopt(root.with_extension("pack-signal"));
    let release = checkpoint_testdir::TestDir::adopt(root.with_extension("pack-release"));
    let _ = std::fs::remove_file(&signal);
    let _ = std::fs::remove_file(&release);
    let result = support::with_clock(NOW, || {
        std::env::set_var("CHECKPOINT_ALLOW_PAUSE_POINTS", "1");
        std::env::set_var("CHECKPOINT_PAUSE_AT", "gc:planned-before-receipts");
        std::env::set_var("CHECKPOINT_PAUSE_SIGNAL", signal.as_os_str());
        std::env::set_var("CHECKPOINT_PAUSE_RELEASE", release.as_os_str());
        let root_clone = root.to_path_buf();
        let child = std::thread::spawn(move || {
            garbage_collect(GcRequest {
                root: root_clone,
                consented: true,
                project_id: None,
            })
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !signal.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "gc:planned-before-receipts pause seam did not engage"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        while_paused();
        std::fs::write(&release, b"release\n").unwrap();
        let result = child.join().unwrap();
        for name in [
            "CHECKPOINT_ALLOW_PAUSE_POINTS",
            "CHECKPOINT_PAUSE_AT",
            "CHECKPOINT_PAUSE_SIGNAL",
            "CHECKPOINT_PAUSE_RELEASE",
        ] {
            std::env::remove_var(name);
        }
        result
    });
    let _ = std::fs::remove_file(&signal);
    let _ = std::fs::remove_file(&release);
    result
}

#[test]
fn truncated_file_at_survivor_pack_name_refuses_and_keeps_original_pack() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let survivor_id = sha256_hex(&survivor);
    // Remove the loose copy so the mixed pack is the ONLY copy of the survivor.
    std::fs::remove_file(
        root.join("objects")
            .join(&survivor_id[..2])
            .join(&survivor_id),
    )
    .unwrap();
    let orphan = b"old orphan for truncated survivor test\n".to_vec();
    let original_pack = write_pack(&root, &[(&orphan, old()), (&survivor, old())]);
    let (survivor_bytes, survivor_pack_name) = encode_pack(&[(&survivor, old())]);
    let survivor_pack_path = root.join(format!("objects/pack/{survivor_pack_name}.pack"));

    let err = run_paused_at_planned_before_receipts(&root, || {
        std::fs::write(&survivor_pack_path, &survivor_bytes[..12]).unwrap();
    })
    .unwrap_err();
    assert_eq!(err.code, "pack/existing-unverified", "{err}");
    assert_eq!(
        err.detail.get("reason").and_then(JsonValue::as_str),
        Some("invalid-pack"),
        "{err}"
    );
    assert!(
        original_pack.exists(),
        "original mixed pack must stay intact when existing survivor pack fails validation"
    );
    assert!(
        readable(&root, &survivor),
        "reachable survivor must remain readable from the original pack"
    );
}

#[cfg(unix)]
#[test]
fn dangling_symlink_at_survivor_pack_name_refuses_and_keeps_original_pack() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let survivor_id = sha256_hex(&survivor);
    std::fs::remove_file(
        root.join("objects")
            .join(&survivor_id[..2])
            .join(&survivor_id),
    )
    .unwrap();
    let orphan = b"old orphan for dangling symlink survivor test\n".to_vec();
    let original_pack = write_pack(&root, &[(&orphan, old()), (&survivor, old())]);
    let (_, survivor_pack_name) = encode_pack(&[(&survivor, old())]);
    let survivor_pack_path = root.join(format!("objects/pack/{survivor_pack_name}.pack"));

    let err = run_paused_at_planned_before_receipts(&root, || {
        std::os::unix::fs::symlink("does-not-exist", &survivor_pack_path).unwrap();
    })
    .unwrap_err();
    assert_eq!(err.code, "pack/existing-unverified", "{err}");
    assert_eq!(
        err.detail.get("reason").and_then(JsonValue::as_str),
        Some("not-regular"),
        "{err}"
    );
    assert!(
        original_pack.exists(),
        "original mixed pack must stay intact when survivor pack path is a dangling symlink"
    );
    assert!(
        readable(&root, &survivor),
        "reachable survivor must remain readable from the original pack"
    );
}

#[cfg(unix)]
#[test]
fn symlink_to_valid_pack_at_survivor_pack_name_refuses_and_keeps_original_pack() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let survivor_id = sha256_hex(&survivor);
    std::fs::remove_file(
        root.join("objects")
            .join(&survivor_id[..2])
            .join(&survivor_id),
    )
    .unwrap();
    let orphan = b"old orphan for valid-target symlink test\n".to_vec();
    let original_pack = write_pack(&root, &[(&orphan, old()), (&survivor, old())]);
    let (survivor_bytes, survivor_pack_name) = encode_pack(&[(&survivor, old())]);
    let outside = checkpoint_testdir::TestDir::adopt(root.with_extension("outside-pack"));
    std::fs::write(&outside, &survivor_bytes).unwrap();
    let survivor_pack_path = root.join(format!("objects/pack/{survivor_pack_name}.pack"));

    let err = run_paused_at_planned_before_receipts(&root, || {
        std::os::unix::fs::symlink(&outside, &survivor_pack_path).unwrap();
    })
    .unwrap_err();
    assert_eq!(err.code, "pack/existing-unverified", "{err}");
    assert_eq!(
        err.detail.get("reason").and_then(JsonValue::as_str),
        Some("not-regular"),
        "{err}"
    );
    assert!(
        original_pack.exists(),
        "original mixed pack must stay intact when survivor pack path is a symlink"
    );
    assert!(
        readable(&root, &survivor),
        "reachable survivor must remain readable from the original pack"
    );
    std::fs::remove_file(&outside).unwrap();
}

#[test]
fn corrupt_body_pack_with_valid_index_at_survivor_name_refuses_and_keeps_original_pack() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let survivor_id = sha256_hex(&survivor);
    std::fs::remove_file(
        root.join("objects")
            .join(&survivor_id[..2])
            .join(&survivor_id),
    )
    .unwrap();
    let orphan = b"old orphan for corrupt-body survivor test\n".to_vec();
    let original_pack = write_pack(&root, &[(&orphan, old()), (&survivor, old())]);
    let (mut corrupt_survivor, survivor_pack_name) = encode_pack(&[(&survivor, old())]);
    // Corrupt the survivor payload bytes while keeping header, footer, and index checksum valid.
    let payload_at =
        checkpoint_cas::pack::HEADER_LEN as usize + checkpoint_cas::pack::ENTRY_HEADER_LEN as usize;
    corrupt_survivor[payload_at] ^= 0xff;
    let survivor_pack_path = root.join(format!("objects/pack/{survivor_pack_name}.pack"));

    let err = run_paused_at_planned_before_receipts(&root, || {
        std::fs::write(&survivor_pack_path, &corrupt_survivor).unwrap();
    })
    .unwrap_err();
    assert_eq!(err.code, "pack/existing-unverified", "{err}");
    assert_eq!(
        err.detail.get("reason").and_then(JsonValue::as_str),
        Some("corrupt-pack"),
        "{err}"
    );
    assert!(
        original_pack.exists(),
        "original mixed pack must stay intact when existing survivor pack body fails verification"
    );
    assert!(
        readable(&root, &survivor),
        "reachable survivor must remain readable from the original pack"
    );
}

#[test]
fn valid_existing_survivor_pack_is_reused_after_verification() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let survivor_id = sha256_hex(&survivor);
    std::fs::remove_file(
        root.join("objects")
            .join(&survivor_id[..2])
            .join(&survivor_id),
    )
    .unwrap();
    let orphan = b"old orphan for valid-reuse survivor test\n".to_vec();
    let original_pack = write_pack(&root, &[(&orphan, old()), (&survivor, old())]);
    let (survivor_bytes, survivor_pack_name) = encode_pack(&[(&survivor, old())]);
    let survivor_pack_path = root.join(format!("objects/pack/{survivor_pack_name}.pack"));

    let outcome = run_paused_at_planned_before_receipts(&root, || {
        std::fs::write(&survivor_pack_path, &survivor_bytes).unwrap();
    })
    .expect("verified regular survivor pack should be reused cleanly");
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    assert_eq!(sweep.get("swept_objects"), Some(&JsonValue::Int(1)));
    assert!(
        !original_pack.exists(),
        "old mixed pack removed after reuse"
    );
    assert!(survivor_pack_path.is_file());
    assert!(readable(&root, &survivor));
    assert!(!readable(&root, &orphan));
}

#[test]
fn hard_linked_old_pack_keeps_outside_copy_intact() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let orphan = b"old orphan in hard-linked pack\n".to_vec();
    let old_pack = write_pack(&root, &[(&orphan, old()), (&survivor, old())]);
    let old_pack_bytes = std::fs::read(&old_pack).unwrap();
    let outside = checkpoint_testdir::TestDir::adopt(root.with_extension("pack-backup"));
    std::fs::create_dir_all(&outside).unwrap();
    let backup_pack = outside.join("old.pack");
    std::fs::hard_link(&old_pack, &backup_pack).unwrap();

    let outcome = gc(&root, true).unwrap();
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    assert_eq!(sweep.get("swept_objects"), Some(&JsonValue::Int(1)));
    assert!(!old_pack.exists(), "old pack removed from store");
    assert!(readable(&root, &survivor));
    assert!(!readable(&root, &orphan));
    assert_eq!(
        std::fs::read(&backup_pack).unwrap(),
        old_pack_bytes,
        "hard-linked outside copy of old pack must keep its bytes intact"
    );
}

#[test]
fn recovery_refuses_corrupt_pack_at_canonical_name_and_keeps_stranded_copy() {
    let strand_pack = |root: &Path, run: &str, name: &str, bytes: &[u8]| -> PathBuf {
        let dir = root.join("gc").join(run);
        std::fs::create_dir_all(dir.join("removals")).unwrap();
        std::fs::write(
            dir.join("packs.jsonl"),
            format!(r#"{{"pack":"{name}","record_type":"checkpoint-gc-pack","run":"{run}"}}"#)
                + "\n",
        )
        .unwrap();
        let staged = dir.join("removals").join(format!("pack-{name}"));
        std::fs::write(&staged, bytes).unwrap();
        staged
    };

    // 1. Truncated file at canonical pack name refuses instead of skipping the stranded copy.
    {
        let root = support::fixture();
        let survivor = reachable_blob(&root);
        let (good, name) = encode_pack(&[(&survivor, old())]);
        let staged = strand_pack(&root, "gc-stranded-truncated", &name, &good);
        let canonical = root.join(format!("objects/pack/{name}.pack"));
        std::fs::create_dir_all(canonical.parent().unwrap()).unwrap();
        std::fs::write(&canonical, &good[..12]).unwrap();

        let err = gc(&root, true).unwrap_err();
        assert_eq!(err.code, "pack/existing-unverified", "{err}");
        assert_eq!(std::fs::read(&staged).unwrap(), good);
        assert!(!root.join("gc/gc-stranded-truncated/done.json").exists());
    }

    // 2. Corrupt body with valid index at canonical pack name refuses.
    {
        let root = support::fixture();
        let survivor = reachable_blob(&root);
        let (good, name) = encode_pack(&[(&survivor, old())]);
        let staged = strand_pack(&root, "gc-stranded-corrupt", &name, &good);
        let mut corrupt = good.clone();
        let payload_at = checkpoint_cas::pack::HEADER_LEN as usize
            + checkpoint_cas::pack::ENTRY_HEADER_LEN as usize;
        corrupt[payload_at] ^= 0xff;
        let canonical = root.join(format!("objects/pack/{name}.pack"));
        std::fs::create_dir_all(canonical.parent().unwrap()).unwrap();
        std::fs::write(&canonical, &corrupt).unwrap();

        let err = gc(&root, true).unwrap_err();
        assert_eq!(err.code, "pack/existing-unverified", "{err}");
        assert_eq!(
            err.detail.get("reason").and_then(JsonValue::as_str),
            Some("corrupt-pack"),
            "{err}"
        );
        assert_eq!(std::fs::read(&staged).unwrap(), good);
    }

    // 3. Non-empty temp marker in removals/ is refused; 0-byte temp marker is tolerated.
    {
        let root = support::fixture();
        let survivor = reachable_blob(&root);
        let (good, name) = encode_pack(&[(&survivor, old())]);
        let _staged = strand_pack(&root, "gc-stranded-marker", &name, &good);
        let bad_marker =
            root.join("gc/gc-stranded-marker/removals/marker-1a2b-0123456789abcdef.tmp");
        std::fs::write(&bad_marker, b"not empty").unwrap();
        let err = gc(&root, true).unwrap_err();
        assert_eq!(err.code, "gc/cannot-assess", "{err}");

        std::fs::write(&bad_marker, b"").unwrap();
        gc(&root, true).expect("0-byte leftover temp marker should recover cleanly");
        assert!(root.join(format!("objects/pack/{name}.pack")).is_file());
    }
}

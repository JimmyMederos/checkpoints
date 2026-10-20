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
    std::fs::remove_dir_all(root).unwrap();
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
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_pack_of_only_garbage_is_removed_without_a_replacement() {
    let root = support::fixture();
    let (a, b) = (b"garbage a\n".to_vec(), b"garbage b\n".to_vec());
    write_pack(&root, &[(&a, old()), (&b, old())]);
    gc(&root, true).unwrap();
    assert!(packs(&root).is_empty());
    assert!(!readable(&root, &a));
    std::fs::remove_dir_all(root).unwrap();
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
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_damaged_survivor_refuses_the_sweep_before_anything_is_removed() {
    let root = support::fixture();
    let survivor = reachable_blob(&root);
    let a = b"old orphan a\n".to_vec();
    let pack = write_pack(&root, &[(&a, old()), (&survivor, old())]);
    // Damage the survivor's bytes inside the pack.
    let mut bytes = std::fs::read(&pack).unwrap();
    let at = bytes
        .windows(survivor.len())
        .position(|w| w == survivor.as_slice())
        .unwrap();
    bytes[at] ^= 0xff;
    std::fs::write(&pack, bytes).unwrap();
    let err = gc(&root, true).unwrap_err();
    assert_eq!(err.code, "gc/cannot-assess");
    assert!(pack.exists(), "the damaged pack is untouched");
    assert!(readable(&root, &a), "nothing was swept");
    std::fs::remove_dir_all(root).unwrap();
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
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_unknown_file_in_the_pack_directory_makes_the_plan_refuse() {
    let root = support::fixture();
    write_pack(&root, &[(b"x\n", old())]);
    std::fs::write(root.join("objects/pack/README"), b"hi").unwrap();
    assert_eq!(gc(&root, false).unwrap_err().code, "gc/cannot-assess");
    std::fs::remove_dir_all(root).unwrap();
}

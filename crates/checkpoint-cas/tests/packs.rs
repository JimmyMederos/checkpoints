//! Pack-aware reads: packs before loose, next-copy fallback, torn packs are
//! cannot-tell (never "absent"), index-only `has`/`size`, rooted readers.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_cas::pack::{encode_pack, PackIndex, PACK_DIR};
use checkpoint_cas::BlobReader;
use checkpoint_format::{layout, sha256_hex, ContentHash, StorePaths};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Temp {
    root: PathBuf,
    paths: StorePaths,
}

impl Temp {
    fn new() -> Temp {
        let root = std::env::temp_dir().join(format!(
            "ckpt-cas-packs-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let paths = layout(&root);
        fs::create_dir_all(root.join(PACK_DIR)).unwrap();
        Temp { root, paths }
    }
    fn put_pack(&self, objects: &[&[u8]]) -> (PathBuf, String) {
        let timed: Vec<(&[u8], u64)> = objects.iter().map(|o| (*o, 1_000)).collect();
        let (bytes, name) = encode_pack(&timed);
        let path = self.root.join(PACK_DIR).join(format!("{name}.pack"));
        fs::write(&path, bytes).unwrap();
        (path, name)
    }
    fn put_loose(&self, bytes: &[u8]) {
        let hash = sha256_hex(bytes);
        let dir = self.paths.objects_dir.join(&hash[..2]);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(&hash), bytes).unwrap();
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn hash(bytes: &[u8]) -> ContentHash {
    ContentHash::new(sha256_hex(bytes)).unwrap()
}

#[test]
fn round_trip_reads_has_size_without_loose() {
    let t = Temp::new();
    t.put_pack(&[b"alpha", b"bravo", b""]);
    let reader = t.reader_path();
    for body in [&b"alpha"[..], b"bravo", b""] {
        assert_eq!(reader.read_bytes(&hash(body)).unwrap(), body);
        assert!(reader.has(&hash(body)).unwrap());
        assert_eq!(reader.size(&hash(body)).unwrap(), body.len() as u64);
    }
    assert!(!reader.has(&hash(b"charlie")).unwrap());
    assert_eq!(
        reader.read_bytes(&hash(b"charlie")).unwrap_err().code,
        "cas/missing-object"
    );
}

impl Temp {
    fn reader_path(&self) -> BlobReader {
        BlobReader::new(&self.paths)
    }
    fn reader_rooted(&self) -> BlobReader {
        let root = checkpoint_fs::RootedDir::open(&self.root).unwrap();
        BlobReader::from_authority(&self.paths, &root).unwrap()
    }
}

#[test]
fn rooted_reader_reads_packs_too() {
    let t = Temp::new();
    t.put_pack(&[b"alpha"]);
    let reader = t.reader_rooted();
    assert_eq!(reader.read_bytes(&hash(b"alpha")).unwrap(), b"alpha");
    assert_eq!(reader.size(&hash(b"alpha")).unwrap(), 5);
    assert!(!reader.has(&hash(b"zzz")).unwrap());
}

#[test]
fn corrupt_packed_entry_falls_back_to_loose_then_to_corrupt() {
    let t = Temp::new();
    let (path, _) = t.put_pack(&[b"alpha-bytes"]);
    // Flip a byte inside the entry (index untouched, so the pack loads).
    let mut bytes = fs::read(&path).unwrap();
    let at = 16 + 41 + 2;
    bytes[at] ^= 0xff;
    fs::write(&path, bytes).unwrap();
    let h = hash(b"alpha-bytes");
    let err = t.reader_path().read_bytes(&h).unwrap_err();
    assert_eq!(err.code, "cas/corrupt-object");
    t.put_loose(b"alpha-bytes");
    assert_eq!(t.reader_path().read_bytes(&h).unwrap(), b"alpha-bytes");
}

#[test]
fn duplicate_across_packs_serves_the_good_copy() {
    let t = Temp::new();
    let (bad, _) = t.put_pack(&[b"dup-object", b"padding-one"]);
    let mut bytes = fs::read(&bad).unwrap();
    // Corrupt only after the pack is written under its (index-derived) name.
    bytes[16 + 41 + 1] ^= 0x55;
    fs::write(&bad, bytes).unwrap();
    t.put_pack(&[b"dup-object"]);
    let h = hash(b"dup-object");
    assert_eq!(t.reader_path().read_bytes(&h).unwrap(), b"dup-object");
}

#[test]
fn torn_pack_is_cannot_tell_never_absent() {
    let t = Temp::new();
    let (path, _) = t.put_pack(&[b"alpha", b"bravo"]);
    let len = fs::metadata(&path).unwrap().len();
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(len - 10).unwrap(); // torn footer
    drop(file);
    let reader = t.reader_path();
    let set = reader.pack_set().unwrap();
    assert_eq!(set.unreadable.len(), 1);
    let err = reader.read_bytes(&hash(b"alpha")).unwrap_err();
    assert_eq!(err.code, "cas/object-unreadable");
    assert!(reader.has(&hash(b"alpha")).is_err());
    assert!(reader.size(&hash(b"alpha")).is_err());
    // A loose copy still serves.
    t.put_loose(b"alpha");
    assert_eq!(
        t.reader_path().read_bytes(&hash(b"alpha")).unwrap(),
        b"alpha"
    );
}

#[test]
fn index_corruption_is_detected_by_checksum() {
    let t = Temp::new();
    let (path, _) = t.put_pack(&[b"alpha", b"bravo"]);
    let mut bytes = fs::read(&path).unwrap();
    let n = bytes.len();
    bytes[n - 56 - 20] ^= 1; // inside the index rows
    fs::write(&path, &bytes).unwrap();
    let file = fs::File::open(&path).unwrap();
    assert!(PackIndex::read(&file).is_err());
    assert!(t.reader_path().pack_set().unwrap().has_unreadable());
}

#[test]
fn pack_set_picks_up_packs_that_appear_after_load() {
    let t = Temp::new();
    t.put_pack(&[b"alpha"]);
    let reader = t.reader_path();
    assert!(reader.has(&hash(b"alpha")).unwrap());
    t.put_pack(&[b"late"]);
    assert!(reader.has(&hash(b"late")).unwrap());
    assert_eq!(reader.read_bytes(&hash(b"late")).unwrap(), b"late");
}

#[test]
fn unknown_files_are_ignored_and_listed() {
    let t = Temp::new();
    fs::write(t.root.join(PACK_DIR).join("README"), b"x").unwrap();
    t.put_pack(&[b"alpha"]);
    let set = t.reader_path().pack_set().unwrap();
    assert_eq!(set.unknown, vec!["README".to_string()]);
    assert_eq!(set.packs().len(), 1);
}

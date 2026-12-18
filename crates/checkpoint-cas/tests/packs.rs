//! Pack-aware reads: packs before loose, next-copy fallback, torn packs are
//! cannot-tell (never "absent"), index-only `has`/`size`, rooted readers.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_cas::pack::{encode_pack, PackIndex, UnreadablePackCause, PACK_DIR};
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
        let _ = checkpoint_testdir::remove_tree(&self.root);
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
fn caller_limit_applies_to_packs_and_loose_objects() {
    let t = Temp::new();
    t.put_pack(&[b"packed"]);
    t.put_loose(b"loose");
    for reader in [t.reader_path(), t.reader_rooted()] {
        for bytes in [b"packed".as_slice(), b"loose"] {
            let address = hash(bytes);
            let size = bytes.len() as u64;
            assert_eq!(reader.read_bytes_bounded(&address, size).unwrap(), bytes);
            let error = reader.read_bytes_bounded(&address, size - 1).unwrap_err();
            assert_eq!(error.code, "cas/object-too-large");
            assert_eq!(
                error.detail.get("limit").and_then(|v| v.as_int()),
                Some(size as i64 - 1)
            );
            assert_eq!(reader.read_bytes(&address).unwrap(), bytes);
        }
    }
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
    let err = t.reader_rooted().read_bytes_bounded(&h, 1).unwrap_err();
    assert_eq!(err.code, "cas/corrupt-object");
    t.put_loose(b"alpha-bytes");
    assert_eq!(t.reader_path().read_bytes(&h).unwrap(), b"alpha-bytes");
    let err = t.reader_rooted().read_bytes_bounded(&h, 1).unwrap_err();
    assert_eq!(err.code, "cas/object-too-large");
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
    assert_eq!(set.unreadable[0].cause, UnreadablePackCause::Malformed);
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

#[test]
fn dt_unknown_packs_load_and_read_through_authority() {
    use std::sync::{Arc, Mutex};

    let t = Temp::new();
    let (pack_path, pack_name) = t.put_pack(&[b"alpha", b"bravo"]);
    fs::write(t.root.join(PACK_DIR).join("README"), b"ignore me").unwrap();
    let dir_pack = format!("{}.pack", "a".repeat(64));
    fs::create_dir(t.root.join(PACK_DIR).join(&dir_pack)).unwrap();
    #[cfg(unix)]
    let link_pack = {
        let name = format!("{}.pack", "b".repeat(64));
        std::os::unix::fs::symlink(&pack_path, t.root.join(PACK_DIR).join(&name)).unwrap();
        name
    };
    let _ = &pack_path;

    let observed_meta = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed_clone = Arc::clone(&observed_meta);
    let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
    let _meta = checkpoint_fs::dt_unknown_test::on_metadata(move |rel| {
        observed_clone.lock().unwrap().push(rel.to_string());
        Ok(())
    });

    let reader = t.reader_rooted();
    let set = reader.pack_set().unwrap();
    assert_eq!(set.packs().len(), 1);
    assert_eq!(set.packs()[0].name, pack_name);
    assert_eq!(set.unknown, vec!["README".to_string()]);
    assert_eq!(reader.read_bytes(&hash(b"alpha")).unwrap(), b"alpha");
    assert!(reader.has(&hash(b"bravo")).unwrap());
    assert_eq!(reader.size(&hash(b"bravo")).unwrap(), 5);

    // Non-file pack-named entries are still rejected as not a regular file,
    // and symlinks are never followed.
    assert!(set.unreadable.iter().any(|u| u.file_name == dir_pack
        && u.cause == UnreadablePackCause::NotRegular
        && u.reason == "not a regular file"));
    #[cfg(unix)]
    assert!(set.unreadable.iter().any(|u| u.file_name == link_pack
        && u.cause == UnreadablePackCause::NotRegular
        && u.reason == "not a regular file"));

    // Unknown filenames that are not pack names never pay a metadata call.
    let calls = observed_meta.lock().unwrap();
    assert!(
        !calls.iter().any(|rel| rel.ends_with("/README")),
        "unexpected metadata call on non-pack entry: {calls:?}"
    );
}

#[test]
fn known_entry_kind_makes_no_metadata_calls() {
    use std::sync::{Arc, Mutex};

    let t = Temp::new();
    t.put_pack(&[b"alpha"]);
    let root = checkpoint_fs::PlatformRootedDir::open(&t.root).unwrap();
    let listed = root.read_dir(PACK_DIR).unwrap().unwrap();
    if listed
        .iter()
        .any(|e| e.kind == checkpoint_fs::EntryKind::Unknown)
    {
        return;
    }

    let observed_meta = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed_clone = Arc::clone(&observed_meta);
    let _meta = checkpoint_fs::dt_unknown_test::on_metadata(move |rel| {
        observed_clone.lock().unwrap().push(rel.to_string());
        Ok(())
    });

    let reader = t.reader_rooted();
    let set = reader.pack_set().unwrap();
    assert_eq!(set.packs().len(), 1);
    assert!(
        observed_meta.lock().unwrap().is_empty(),
        "known d_type must make zero metadata calls, saw: {:?}",
        observed_meta.lock().unwrap()
    );
}

#[test]
fn dt_unknown_metadata_failure_is_cannot_tell_not_damaged() {
    let t = Temp::new();
    let (_, good_name) = t.put_pack(&[b"good-object"]);
    let (_, blocked_name) = t.put_pack(&[b"blocked-object"]);
    let blocked_rel = format!("{PACK_DIR}/{blocked_name}.pack");
    let blocked_file = format!("{blocked_name}.pack");

    let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
    let _meta = checkpoint_fs::dt_unknown_test::on_metadata(move |rel| {
        if rel == blocked_rel {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected EACCES on pack metadata",
            ));
        }
        Ok(())
    });

    let reader = t.reader_rooted();
    let set = reader.pack_set().unwrap();
    assert_eq!(set.packs().len(), 1);
    assert_eq!(set.packs()[0].name, good_name);
    assert_eq!(set.unreadable.len(), 1);
    assert_eq!(set.unreadable[0].file_name, blocked_file);
    assert_eq!(set.unreadable[0].cause, UnreadablePackCause::Io);
    assert!(
        set.unreadable[0].reason.starts_with("i/o error:"),
        "metadata failure must keep i/o error reason text, got: {}",
        set.unreadable[0].reason
    );

    // Healthy sibling pack remains readable; missing/blocked object is cannot-tell.
    assert_eq!(
        reader.read_bytes(&hash(b"good-object")).unwrap(),
        b"good-object"
    );
    let err = reader.read_bytes(&hash(b"blocked-object")).unwrap_err();
    assert_eq!(err.code, "cas/object-unreadable");
    assert_eq!(
        reader.has(&hash(b"blocked-object")).unwrap_err().code,
        "cas/object-unreadable"
    );
    assert_eq!(
        reader.size(&hash(b"blocked-object")).unwrap_err().code,
        "cas/object-unreadable"
    );
}

#[test]
fn dt_unknown_vanished_pack_is_skipped() {
    let t = Temp::new();
    let (_, pack_name) = t.put_pack(&[b"vanished"]);
    let pack_rel = format!("{PACK_DIR}/{pack_name}.pack");

    let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
    let _meta = checkpoint_fs::dt_unknown_test::on_metadata(move |rel| {
        if rel == pack_rel {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        Ok(())
    });

    let set = t.reader_rooted().pack_set().unwrap();
    assert!(set.packs().is_empty());
    assert!(set.unreadable.is_empty());
}

#[cfg(unix)]
#[test]
fn mode_000_pack_on_typed_listing_records_io_error_not_damaged() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreMode(PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o644));
        }
    }

    let t = Temp::new();
    let (pack_path, pack_name) = t.put_pack(&[b"alpha"]);
    let pack_file = format!("{pack_name}.pack");
    fs::set_permissions(&pack_path, fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = RestoreMode(pack_path.clone());
    if fs::File::open(&pack_path).is_ok() {
        eprintln!(
            "SKIP mode_000_pack_on_typed_listing_records_io_error_not_damaged: \
             chmod 000 did not deny read (running as root or CAP_DAC_OVERRIDE)"
        );
        return;
    }

    // Normal typed listing (no force_unknown_entries): both the authority and
    // path readers must record UnreadablePackCause::Io (keeping the i/o error
    // reason text) so verify classifies it as CANNOT TELL rather than DAMAGED.
    for reader in [t.reader_rooted(), t.reader_path()] {
        let set = reader.pack_set().unwrap();
        assert!(set.packs().is_empty());
        assert_eq!(set.unreadable.len(), 1);
        assert_eq!(set.unreadable[0].file_name, pack_file);
        assert_eq!(set.unreadable[0].cause, UnreadablePackCause::Io);
        assert!(
            set.unreadable[0].reason.starts_with("i/o error:"),
            "expected i/o error reason text on mode-000 pack, got: {}",
            set.unreadable[0].reason
        );
    }
}

#[test]
fn unsupported_pack_version_records_unsupported_cause() {
    let t = Temp::new();
    let (pack_path, pack_name) = t.put_pack(&[b"future-format"]);
    let pack_file = format!("{pack_name}.pack");
    let mut bytes = fs::read(&pack_path).unwrap();

    // Version 2 (> PACK_VERSION): newer format -> Unsupported (CANNOT TELL).
    bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
    fs::write(&pack_path, &bytes).unwrap();
    for reader in [t.reader_rooted(), t.reader_path()] {
        let set = reader.pack_set().unwrap();
        assert!(set.packs().is_empty());
        assert_eq!(set.unreadable.len(), 1);
        assert_eq!(set.unreadable[0].file_name, pack_file);
        assert_eq!(set.unreadable[0].cause, UnreadablePackCause::Unsupported);
        assert_eq!(set.unreadable[0].reason, "unsupported pack version 2");
    }

    // Version 0 (< PACK_VERSION): never a valid version -> Malformed (DAMAGED).
    bytes[8..12].copy_from_slice(&0u32.to_le_bytes());
    fs::write(&pack_path, &bytes).unwrap();
    for reader in [t.reader_rooted(), t.reader_path()] {
        let set = reader.pack_set().unwrap();
        assert!(set.packs().is_empty());
        assert_eq!(set.unreadable.len(), 1);
        assert_eq!(set.unreadable[0].file_name, pack_file);
        assert_eq!(set.unreadable[0].cause, UnreadablePackCause::Malformed);
        assert_eq!(set.unreadable[0].reason, "unsupported pack version 0");
    }
}

#[test]
fn pack_index_bounds_count_to_entry_region_and_verify_body_streams_large_payloads() {
    use checkpoint_cas::pack::{
        encode_header, PackError, PackFile, PackIndex, FOOTER_LEN, FOOTER_MAGIC, HEADER_LEN,
        INDEX_ROW_LEN,
    };

    let t = Temp::new();

    // 1. Streaming verify_body handles multi-chunk payloads (> 64 KiB) and
    //    detects corruption past the first 64 KiB chunk.
    let large = vec![0x5a_u8; 150 * 1024];
    let (pack_path, pack_name) = t.put_pack(&[&large]);
    let opened = PackFile::open(pack_name.clone(), fs::File::open(&pack_path).unwrap()).unwrap();
    opened.verify_body().unwrap();

    let mut damaged = fs::read(&pack_path).unwrap();
    let corrupt_at = HEADER_LEN as usize + 41 + 100 * 1024;
    damaged[corrupt_at] ^= 0x01;
    let damaged_path = t.root.join("damaged-large.pack");
    fs::write(&damaged_path, &damaged).unwrap();
    let opened = PackFile::open(pack_name, fs::File::open(&damaged_path).unwrap()).unwrap();
    assert!(matches!(opened.verify_body(), Err(PackError::Malformed(_))));

    // 2. Crafted footer claiming more entries than the entry region can hold
    //    is rejected before allocating the index buffer.
    let crafted_path = t.root.join("crafted-index.pack");
    let mut crafted = encode_header().to_vec();
    let index_offset = HEADER_LEN;
    let fake_count = 10u64;
    let fake_index_len = 8 + fake_count * INDEX_ROW_LEN as u64;
    crafted.resize(
        HEADER_LEN as usize + fake_index_len as usize + FOOTER_LEN as usize,
        0,
    );
    let footer_at = crafted.len() - FOOTER_LEN as usize;
    crafted[footer_at..footer_at + 8].copy_from_slice(&index_offset.to_le_bytes());
    crafted[footer_at + 8..footer_at + 16].copy_from_slice(&fake_count.to_le_bytes());
    crafted[footer_at + 48..footer_at + 56].copy_from_slice(&FOOTER_MAGIC);
    fs::write(&crafted_path, &crafted).unwrap();
    let err = PackIndex::read(&fs::File::open(&crafted_path).unwrap()).unwrap_err();
    assert!(
        matches!(err, PackError::Malformed(ref msg) if msg.contains("entry region")),
        "expected entry-region refusal, got {err:?}"
    );
}

#[test]
fn verify_chunk_len_handles_u64_above_u32_max() {
    use checkpoint_cas::pack::verify_chunk_len;

    const BUF: usize = 64 * 1024;
    assert_eq!(verify_chunk_len(1u64 << 32, BUF), BUF);
    assert_eq!(verify_chunk_len(u64::from(u32::MAX) + 1, BUF), BUF);
    assert_eq!(verify_chunk_len(u64::MAX, BUF), BUF);
    assert_eq!(verify_chunk_len((1u64 << 32) + 17, BUF), BUF);
    assert_eq!(verify_chunk_len(17, BUF), 17);
    assert_eq!(verify_chunk_len(0, BUF), 0);
    assert_eq!(verify_chunk_len(1u64 << 32, 0), 0);
}

#[test]
fn reader_accepts_pack_at_writer_max_entries() {
    use checkpoint_cas::pack::{
        encode_entry_header, encode_header, encode_tail, IndexEntry, PackFile, HEADER_LEN,
        PACK_MAX_ENTRIES,
    };
    use checkpoint_format::Sha256;
    use std::io::{BufWriter, Write};

    let t = Temp::new();
    let pack_path = t.root.join("max-entries.pack");
    let mut out = BufWriter::with_capacity(256 * 1024, fs::File::create(&pack_path).unwrap());
    out.write_all(&encode_header()).unwrap();
    let mut offset = HEADER_LEN;
    let mut entries = Vec::with_capacity(PACK_MAX_ENTRIES);
    for i in 0..PACK_MAX_ENTRIES {
        let payload = (i as u32).to_le_bytes();
        let hash = Sha256::digest(payload);
        out.write_all(&encode_entry_header(&hash, payload.len() as u64))
            .unwrap();
        out.write_all(&payload).unwrap();
        entries.push(IndexEntry {
            hash,
            offset,
            len: payload.len() as u64,
            written_at_ms: 1,
        });
        offset += 41 + payload.len() as u64;
    }
    let tail = encode_tail(&mut entries, offset);
    out.write_all(&tail.bytes).unwrap();
    out.flush().unwrap();
    drop(out);

    let opened = PackFile::open(tail.name, fs::File::open(&pack_path).unwrap())
        .expect("reader must accept a pack at PACK_MAX_ENTRIES");
    assert_eq!(opened.index.entries.len(), PACK_MAX_ENTRIES);
    for sample in [0usize, PACK_MAX_ENTRIES / 2, PACK_MAX_ENTRIES - 1] {
        let hash = Sha256::digest((sample as u32).to_le_bytes());
        let entry = opened
            .index
            .find(&hash)
            .expect("entry present in max-entries pack");
        opened.verify_entry(entry).unwrap();
    }
}

#[test]
fn read_entry_and_verify_entry_bytes_reject_u64_lengths_above_address_limit() {
    use checkpoint_cas::pack::{checked_entry_alloc_len, IndexEntry, PackFile, HEADER_LEN};
    use checkpoint_format::Sha256;

    // On 32-bit targets, 1u64 << 32 truncated to 0 via `as usize`; bounded
    // conversion must reject any length above the addressable limit.
    let err = checked_entry_alloc_len(1u64 << 32, u64::from(u32::MAX)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    let err = checked_entry_alloc_len(u64::from(u32::MAX) + 1, u64::from(u32::MAX)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(
        checked_entry_alloc_len(4096, u64::from(u32::MAX)).unwrap(),
        4096
    );

    // Fabricated IndexEntry claiming 4 GiB with the empty-string SHA-256 hash
    // must be rejected by both `read_entry` and `verify_entry_bytes`, never
    // silently reading 0 bytes and verifying as empty.
    let t = Temp::new();
    let (bytes, name) = encode_pack(&[(b"tiny".as_slice(), 1)]);
    let path = t.root.join(PACK_DIR).join(format!("{name}.pack"));
    fs::write(&path, &bytes).unwrap();
    let opened = PackFile::open(name, fs::File::open(&path).unwrap()).unwrap();
    let bogus = IndexEntry {
        hash: Sha256::digest(b""),
        offset: HEADER_LEN,
        len: 1u64 << 32,
        written_at_ms: 1,
    };
    assert!(opened.read_entry(&bogus).is_err());
    assert!(opened.verify_entry_bytes(&bogus).is_err());
}

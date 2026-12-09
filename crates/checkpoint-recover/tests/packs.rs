//! recover over packed objects. The pack here is built by hand from the
//! format spec (neither checkpoint-cas nor checkpoint-store is a
//! dependency of recover), so the independent reader is checked against an
//! independent writer.

mod common;

use std::path::Path;

use checkpoint_format::sha256_hex;
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::recover;
use common::{mint_record, TempDir};

fn raw(hex: &str) -> Vec<u8> {
    (0..32)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

fn build_pack(objects: &[Vec<u8>]) -> (Vec<u8>, String) {
    let mut out = Vec::new();
    out.extend_from_slice(b"CKPTPACK");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let mut rows: Vec<(Vec<u8>, u64, u64)> = Vec::new();
    for bytes in objects {
        let hash = raw(&sha256_hex(bytes));
        rows.push((hash.clone(), out.len() as u64, bytes.len() as u64));
        out.push(0);
        out.extend_from_slice(&hash);
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(bytes);
    }
    rows.sort();
    let index_offset = out.len() as u64;
    let mut index = Vec::new();
    index.extend_from_slice(&(rows.len() as u64).to_le_bytes());
    for (hash, offset, len) in &rows {
        index.extend_from_slice(hash);
        index.extend_from_slice(&offset.to_le_bytes());
        index.extend_from_slice(&len.to_le_bytes());
        index.extend_from_slice(&7u64.to_le_bytes());
    }
    let digest = sha256_hex(&index);
    out.extend_from_slice(&index);
    out.extend_from_slice(&index_offset.to_le_bytes());
    out.extend_from_slice(&(rows.len() as u64).to_le_bytes());
    out.extend_from_slice(&raw(&digest));
    out.extend_from_slice(b"CKPTPEND");
    (out, digest)
}

/// A store whose manifest and two content blobs are ALL packed.
fn packed_store() -> (TempDir, std::path::PathBuf, String) {
    let dir = TempDir::new("packed-store");
    let store = dir.path().join(".checkpoints");
    let readme = b"top level\n".to_vec();
    let deep = b"deep content\n".to_vec();
    let manifest = format!(
        "{{\"payload\":{{\"captured_at\":\"2026-08-21T02:00:00.000Z\",\"entries\":[{{\"path\":\"readme.md\",\"kind\":\"file\",\"size\":10,\"hash\":\"{}\",\"mode\":420}},{{\"path\":\"src/deep.txt\",\"kind\":\"file\",\"size\":13,\"hash\":\"{}\",\"mode\":420}}]}}}}",
        sha256_hex(&readme),
        sha256_hex(&deep)
    )
    .into_bytes();
    let manifest_hash = sha256_hex(&manifest);
    let (bytes, name) = build_pack(&[readme, deep, manifest]);
    let pack = store.join(format!("objects/pack/{name}.pack"));
    std::fs::create_dir_all(pack.parent().unwrap()).unwrap();
    std::fs::write(&pack, bytes).unwrap();
    let id = mint_record(&store, &manifest_hash);
    (dir, pack, id)
}

/// `Ok(receipt json)` when the run completed with no bad entry; `Err` with
/// the named failures otherwise (a bad entry costs exactly that entry).
fn go(store: &Path, id: &str, out: &Path) -> Result<(), String> {
    let outcome = recover(store, id, Some(out), false, &BudgetPolicy::new(), false)
        .map_err(|e| e.to_string())?;
    if outcome.exit_code == 0 {
        Ok(())
    } else {
        Err(outcome.receipt_json)
    }
}

#[test]
fn recovers_a_checkpoint_whose_objects_are_all_packed() {
    let (dir, _pack, id) = packed_store();
    let out = dir.path().join("out");
    go(&dir.path().join(".checkpoints"), &id, &out).unwrap();
    assert_eq!(
        std::fs::read(out.join("readme.md")).unwrap(),
        b"top level\n"
    );
    assert_eq!(
        std::fs::read(out.join("src/deep.txt")).unwrap(),
        b"deep content\n"
    );
}

#[test]
fn a_corrupt_packed_blob_is_refused_never_served() {
    let (dir, pack, id) = packed_store();
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[16 + 41 + 2] ^= 0xff; // inside the first packed object
    std::fs::write(&pack, bytes).unwrap();
    let out = dir.path().join("out");
    let err = go(&dir.path().join(".checkpoints"), &id, &out).unwrap_err();
    assert!(err.contains("BLOB CORRUPT"), "{err}");
    assert!(
        !out.join("readme.md").exists(),
        "damaged bytes are never written"
    );
    assert!(
        out.join("src/deep.txt").exists(),
        "the rest still comes back"
    );
}

#[test]
fn a_torn_pack_is_not_consulted_and_the_blob_reads_as_absent() {
    let (dir, pack, id) = packed_store();
    let len = std::fs::metadata(&pack).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&pack)
        .unwrap()
        .set_len(len - 7)
        .unwrap();
    let out = dir.path().join("out");
    let err = go(&dir.path().join(".checkpoints"), &id, &out).unwrap_err();
    assert!(!err.contains("BLOB CORRUPT"), "{err}");
}

#[test]
fn a_damaged_loose_copy_does_not_hide_a_good_packed_one() {
    let (dir, _pack, id) = packed_store();
    let store = dir.path().join(".checkpoints");
    let readme = b"top level\n";
    let hash = sha256_hex(readme);
    let loose = store.join("objects").join(&hash[..2]).join(&hash);
    std::fs::create_dir_all(loose.parent().unwrap()).unwrap();
    std::fs::write(&loose, b"not the readme").unwrap();
    let out = dir.path().join("out");
    go(&store, &id, &out).unwrap();
    assert_eq!(std::fs::read(out.join("readme.md")).unwrap(), readme);
}

#[test]
fn a_cached_pack_entry_is_checked_against_the_current_file_length() {
    use checkpoint_recover::store::StoreRoot;

    let (dir, pack, _) = packed_store();
    let store = StoreRoot::open(&dir.path().join(".checkpoints")).unwrap();
    let hash = sha256_hex(b"top level\n");
    let policy = BudgetPolicy::new();
    assert_eq!(store.read_blob(&policy, &hash).unwrap(), b"top level\n");
    // Preserve the entry header and truncate the body after the index was cached.
    std::fs::OpenOptions::new()
        .write(true)
        .open(pack)
        .unwrap()
        .set_len(16 + 41 + 2)
        .unwrap();
    let error = store.read_blob(&policy, &hash).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("pack range lies outside the file"),
        "{error}"
    );
}

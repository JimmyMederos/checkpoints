//! Salvage over a store whose objects live in a pack. The pack is built
//! here by hand from the format spec (not with checkpoint-cas, which this
//! crate does not use), so the scanner's independent parse is checked
//! against an independent writer.

mod support;

use std::path::{Path, PathBuf};

use checkpoint_format::sha256_hex;
use checkpoint_fs::PlatformRootedDir;
use checkpoint_salvage::reconstruct::{
    execute_reconstruction_with, plan_reconstruction, ReconstructAuthority,
};
use checkpoint_salvage::report::{assess, exit_code};
use checkpoint_salvage::scan::scan_store;
use support::*;

type StdAuthority = ReconstructAuthority<checkpoint_fs::PlatformDir>;

fn raw(hex: &str) -> Vec<u8> {
    (0..32)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

/// Build a pack file by the docs/STORE-FORMAT.md §11 layout. Returns (file bytes, name).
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
        index.extend_from_slice(&1_000u64.to_le_bytes());
    }
    let digest = sha256_hex(&index);
    out.extend_from_slice(&index);
    out.extend_from_slice(&index_offset.to_le_bytes());
    out.extend_from_slice(&(rows.len() as u64).to_le_bytes());
    out.extend_from_slice(&raw(&digest));
    out.extend_from_slice(b"CKPTPEND");
    (out, digest)
}

/// `mint_store`, then move every loose object into one pack.
fn packed_store(tag: &str) -> (TempDir, PathBuf, Vec<(String, Vec<u8>)>) {
    let store = TempDir::new(tag);
    mint_store(store.path());
    let mut objects: Vec<(String, Vec<u8>)> = Vec::new();
    for shard in std::fs::read_dir(store.path().join("objects"))
        .unwrap()
        .flatten()
    {
        for file in std::fs::read_dir(shard.path()).unwrap().flatten() {
            objects.push((
                file.file_name().to_string_lossy().into_owned(),
                std::fs::read(file.path()).unwrap(),
            ));
        }
        std::fs::remove_dir_all(shard.path()).unwrap();
    }
    assert!(objects.len() >= 2, "a blob and a manifest");
    let (bytes, name) = build_pack(&objects.iter().map(|(_, b)| b.clone()).collect::<Vec<_>>());
    let pack = store.path().join(format!("objects/pack/{name}.pack"));
    std::fs::create_dir_all(pack.parent().unwrap()).unwrap();
    std::fs::write(&pack, bytes).unwrap();
    (store, pack, objects)
}

fn reconstruct(store: &Path) -> (TempDir, u8) {
    let root = PlatformRootedDir::open(store).unwrap();
    let plan = plan_reconstruction(&scan_store(&root));
    let dest = TempDir::new("packs-dest");
    let authority = StdAuthority::acquire(dest.path()).unwrap();
    let receipt = execute_reconstruction_with(
        &plan,
        &root,
        &authority,
        &checkpoint_fs::budget::BudgetPolicy::new(),
    )
    .unwrap();
    let mut report = assess(&root, store);
    report.receipt = Some(receipt);
    let code = exit_code(&report);
    (dest, code)
}

#[test]
fn a_packed_store_is_intact_reachable_and_reconstructs_loose() {
    let (store, _pack, objects) = packed_store("packs-intact");
    let root = PlatformRootedDir::open(store.path()).unwrap();
    let report = assess(&root, store.path());
    assert_eq!(exit_code(&report), 0, "an honest packed store is intact");
    let (dest, code) = reconstruct(store.path());
    assert_eq!(code, 0);
    for (hash, bytes) in &objects {
        let path = dest.path().join(format!("objects/{}/{hash}", &hash[..2]));
        assert_eq!(
            &std::fs::read(&path).unwrap(),
            bytes,
            "{hash} reconstructed"
        );
    }
    assert!(!dest.path().join("objects/pack").exists());
}

#[test]
fn a_torn_index_is_damage_but_the_entries_are_walked_and_kept() {
    let (store, pack, objects) = packed_store("packs-torn");
    let len = std::fs::metadata(&pack).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&pack)
        .unwrap()
        .set_len(len - 20)
        .unwrap();
    let root = PlatformRootedDir::open(store.path()).unwrap();
    let report = assess(&root, store.path());
    assert_eq!(exit_code(&report), 1, "a torn index is damage");
    let (dest, _) = reconstruct(store.path());
    for (hash, bytes) in &objects {
        let path = dest.path().join(format!("objects/{}/{hash}", &hash[..2]));
        assert_eq!(
            &std::fs::read(&path).unwrap(),
            bytes,
            "{hash} walked out of the torn pack"
        );
    }
}

#[test]
fn a_corrupt_packed_entry_is_not_reconstructed() {
    let (store, pack, objects) = packed_store("packs-corrupt");
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[16 + 41 + 1] ^= 0xff; // inside the first entry's bytes
    std::fs::write(&pack, bytes).unwrap();
    let root = PlatformRootedDir::open(store.path()).unwrap();
    assert_eq!(exit_code(&assess(&root, store.path())), 1);
    let (dest, _) = reconstruct(store.path());
    let first = &objects[0];
    let path = dest
        .path()
        .join(format!("objects/{}/{}", &first.0[..2], first.0));
    assert!(!path.exists(), "damaged bytes are never carried forward");
    let second = &objects[1];
    assert!(dest
        .path()
        .join(format!("objects/{}/{}", &second.0[..2], second.0))
        .exists());
}

#[test]
fn a_pack_with_a_noncanonical_filename_is_salvaged_and_reported() {
    let (store, pack, objects) = packed_store("pack-bad-name");
    std::fs::rename(&pack, pack.with_file_name("renamed.pack")).unwrap();
    let root = PlatformRootedDir::open(store.path()).unwrap();
    let report = assess(&root, store.path());
    assert_eq!(exit_code(&report), 1);
    assert!(report
        .scan
        .blobs
        .iter()
        .any(|blob| blob.rel_path.ends_with("renamed.pack") && blob.state.is_damaged()));
    for (hash, _) in objects {
        assert!(report.scan.blobs.iter().any(|blob| {
            blob.filed_hash.as_deref() == Some(hash.as_str())
                && blob.state == checkpoint_salvage::verdict::State::Authentic
        }));
    }
}

#[test]
fn a_reconstruction_read_checks_the_current_pack_length() {
    let (store, pack, _) = packed_store("pack-range");
    let root = PlatformRootedDir::open(store.path()).unwrap();
    let rel = format!(
        "objects/pack/{}",
        pack.file_name().unwrap().to_str().unwrap()
    );
    let observed_len = std::fs::metadata(&pack).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&pack)
        .unwrap()
        .set_len(1)
        .unwrap();
    let error = checkpoint_salvage::pack::read_packed(&root, &rel, 0, observed_len, observed_len)
        .unwrap_err();
    assert!(
        error.contains("pack range lies outside the file"),
        "{error}"
    );
}

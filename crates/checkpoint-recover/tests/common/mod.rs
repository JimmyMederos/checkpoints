//! Shared helpers for the checkpoint-recover integration tests: a unique
//! temp dir that cleans itself up, and a hand-rolled store builder that
//! writes the two on-disk shapes the tool reads
//! (`records/<shard>/<id>.json`, `objects/<2>/<sha256>`) with real
//! content-addressed bytes — no engine code involved.
//!
//! `dead_code` is allowed because each test binary compiles this module
//! separately and uses a different subset.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::records::{compute_id, compute_integrity, SCHEMA_VERSION};
use checkpoint_format::{canonicalize, sha256_hex, JsonObject, JsonValue};

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        for _ in 0..100 {
            std::fs::create_dir_all(std::env::temp_dir()).unwrap();
            let candidate = std::env::temp_dir().join(format!(
                "ckpt-recover-test-{label}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&candidate) {
                Ok(()) => return TempDir { path: candidate },
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("cannot create temp dir {}: {err}", candidate.display()),
            }
        }
        panic!("cannot mint a unique temp dir for {label}");
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.path);
    }
}

/// Store `bytes` as a content-addressed blob; returns the hash (its name).
pub fn put_blob(store: &Path, bytes: &[u8]) -> String {
    let hash = sha256_hex(bytes);
    let path = store.join("objects").join(&hash[..2]).join(&hash);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    hash
}

/// Write a record file (`<store>/records/<id[..2]>/<id>.json`).
pub fn put_record(store: &Path, id: &str, record_json: &str) {
    let path = store
        .join("records")
        .join(&id[..2])
        .join(format!("{id}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, record_json).unwrap();
}

/// Build a files-lane manifest blob from an entries JSON array; returns the
/// manifest hash for the record's `lanes.files.manifest_hash`.
pub fn put_manifest(store: &Path, entries_json: &str) -> String {
    let manifest = format!(
        "{{\"payload\":{{\"captured_at\":\"2026-08-21T02:00:00.000Z\",\"entries\":{entries_json}}}}}"
    );
    put_blob(store, manifest.as_bytes())
}

/// Build a canonical, cryptographically verified record JSON object (`schema_version: "1.0"`,
/// real `id`, `short_serial`, and `integrity`), returning `(id, canonical_json)`.
pub fn build_valid_record(
    ts: &str,
    lanes: JsonObject,
    short_serial: Option<&str>,
    extra: &[(&str, JsonValue)],
) -> (String, String) {
    let mut record = JsonObject::from([
        ("schema_version", JsonValue::from(SCHEMA_VERSION)),
        ("ts", JsonValue::from(ts)),
        ("lanes", JsonValue::Object(lanes)),
    ]);
    for (key, value) in extra {
        record.set(*key, value.clone());
    }
    let id = compute_id(&record).unwrap().as_str().to_string();
    record.set("id", JsonValue::from(id.as_str()));
    let serial = short_serial.unwrap_or(&id[..8]);
    record.set("short_serial", JsonValue::from(serial));
    let integrity = compute_integrity(&record).unwrap().as_str().to_string();
    record.set("integrity", JsonValue::from(integrity.as_str()));
    let json = canonicalize(&JsonValue::Object(record)).unwrap();
    (id, json)
}

/// Build a `lanes` object carrying one files lane pointing at `manifest_hash`.
pub fn files_lanes(manifest_hash: &str) -> JsonObject {
    files_lanes_of(manifest_hash, 1)
}

fn files_lanes_of(manifest_hash: &str, codec: i64) -> JsonObject {
    let files = JsonObject::from([
        ("codec_version", JsonValue::Int(codec)),
        ("manifest_hash", JsonValue::from(manifest_hash)),
    ]);
    JsonObject::from([("files", JsonValue::Object(files))])
}

/// Mint and write a valid record carrying a files lane for `manifest_hash`.
/// Returns the computed 64-hex record id.
pub fn mint_record(store: &Path, manifest_hash: &str) -> String {
    mint_record_with_codec(store, manifest_hash, 1)
}

pub fn mint_record_with_codec(store: &Path, manifest_hash: &str, codec: i64) -> String {
    let (id, json) = build_valid_record(
        "2026-08-21T02:00:01.000Z",
        files_lanes_of(manifest_hash, codec),
        Some("0042"),
        &[],
    );
    put_record(store, &id, &json);
    id
}

/// Mint and write a valid record whose computed 64-hex id starts with `prefix`
/// (e.g. a 2-hex shard like `"aa"`). Returns `(id, json)`.
pub fn mint_record_with_prefix(
    store: &Path,
    prefix: &str,
    ts: &str,
    lanes: JsonObject,
    short_serial: Option<&str>,
    start_nonce: u64,
) -> (String, String) {
    for nonce in start_nonce.. {
        let extra = [("nonce", JsonValue::Int(nonce as i64))];
        let (id, json) = build_valid_record(ts, lanes.clone(), short_serial, &extra);
        if id.starts_with(prefix) {
            put_record(store, &id, &json);
            return (id, json);
        }
    }
    unreachable!("exhaustive nonce search")
}

/// A sorted `(relpath, sha256)` snapshot of every regular file under `dir`
/// — the "not one byte changed" witness for race assertions.
pub fn tree_snapshot(dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stack.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                out.push((
                    path.strip_prefix(dir)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    sha256_hex(&bytes),
                ));
            }
        }
    }
    out.sort();
    out
}

/// Read a symlink's target verbatim.
#[cfg(unix)]
pub fn read_link(path: &Path) -> String {
    std::fs::read_link(path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// Mode bits (permissions only) of a file.
#[cfg(unix)]
pub fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

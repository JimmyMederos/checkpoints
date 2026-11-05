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

use checkpoint_format::sha256_hex;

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
        let _ = std::fs::remove_dir_all(&self.path);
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

/// A record JSON carrying a files lane pointing at `manifest_hash`.
pub fn record_json(manifest_hash: &str) -> String {
    format!(
        "{{\"schema_version\":1,\"ts\":\"2026-08-21T02:00:01.000Z\",\"lanes\":{{\"files\":{{\"codec_version\":1,\"manifest_hash\":\"{manifest_hash}\"}}}},\"short_serial\":\"0042\"}}"
    )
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

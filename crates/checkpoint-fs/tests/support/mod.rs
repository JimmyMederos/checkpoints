//! Shared test support: disposable tempdirs and environment probes.
//! Everything here lives under the system temp dir; no test ever touches a
//! real store or fixture.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(windows)]
pub mod bindlink;

/// A disposable directory, removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> TempDir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "checkpoint-fs-test-{}-{}-{label}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create tempdir");
        TempDir { path }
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

/// Effective uid, read from /proc/self/status (std-only). Returns u32::MAX
/// when unreadable — treated as "not root", which is the safe direction for
/// skip-loud-if-root decisions (a non-root skip would hide coverage).
#[allow(dead_code)] // used only by test targets with permission cases
pub fn euid() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                let fields: Vec<&str> = rest.split_whitespace().collect();
                if fields.len() >= 2 {
                    if let Ok(euid) = fields[1].parse() {
                        return euid;
                    }
                }
            }
        }
    }
    u32::MAX
}

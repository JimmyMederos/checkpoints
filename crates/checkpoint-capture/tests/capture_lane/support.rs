//! Shared disposable roots and independent payload/hash observations.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::JsonValue;

pub(super) struct TempDir(PathBuf);

impl TempDir {
    pub(super) fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-capture-test-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        TempDir(path)
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Gives back the permissions an unreadable fixture took away first.
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn field<'a>(payload: &'a JsonValue, key: &str) -> &'a JsonValue {
    payload.as_object().unwrap().get(key).unwrap()
}

/// True when the process can read things it chmod'd 000 (i.e. running with
/// privileges that make the EACCES fixtures meaningless).
pub(super) fn reads_through_chmod_zero(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000));
    let readable = std::fs::read_dir(path).is_ok();
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    readable
}

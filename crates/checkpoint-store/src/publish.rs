//! Immutable object publication — the write side of the content-addressed
//! store, mirroring `BlobStore.putBytes` (`src/cas.mjs:86-109`) and
//! `durableWrite` (`src/durable.mjs:68-91`).
//!
//! Protocol pins (rust-campaign/GATE2-INTERFACES.md, "Publication protocol
//! pins"):
//!
//! 1. `hash = sha256(bytes)`; target `objects/<hh>/<hash>`; a pre-existing
//!    address short-circuits with `deduped = true`. There is deliberately NO
//!    O_EXCL on the final path — concurrent identical publishes are safe
//!    because addresses are content-derived (write-path archaeology
//!    ambiguity #2). The promote rename may therefore overwrite a twin,
//!    which is byte-identical by construction.
//! 2. staging under `<root>/tmp/` with an exclusive create (`wx`,
//!    `durable.mjs:42-44`), filename `<label>-<pid hex>-<16 random hex>.tmp`.
//! 3. fsync of the staged file, rename into the shard, then fsync of the
//!    shard directory — best-effort and no-op on Windows exactly like JS
//!    `syncDir` (`durable.mjs:17`, honest platform note).
//! 4. a promote failure sweeps the staging file and rethrows
//!    (`cas.mjs:101-107`).
//!
//! # Authority routing (documented divergence)
//!
//! Directory creation, presence inspection, and every path component are
//! validated through the [`checkpoint_fs::RootedDir`] authority opened on
//! the store root (`ensure_dir_all` / `metadata`; C5/C2/C3 containment).
//! The two RENAMES themselves go through `std::fs::rename` on paths derived
//! from `checkpoint_format::layout` + validated components, because the fs
//! crate's `durable_promote` only renames WITHIN one directory while the JS
//! protocol promotes ACROSS directories (`tmp/` → shard). Classification:
//! required-parity behavior implemented at the layer available; all names in
//! those renames are validated single components joined under root, so no
//! ambient path resolution is added. A second divergence, mirrored from the
//! JS rather than introduced: `durableWrite` does NOT sweep its staging file
//! on failure (only `putBytes`' promote does) — orphans are confined to
//! `tmp/` where GC sweeps them.

use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_format::layout::{layout, StorePaths};
use checkpoint_format::{sha256_hex, CheckpointError, ContentHash};
use checkpoint_fs::path::validate_rel_path;
use checkpoint_fs::{RootedDir, StdRootedDir};

use crate::rand::staging_name;

/// The result of an object publication (`putBytes` return shape):
/// `{hash, size, deduped}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedReceipt {
    pub hash: ContentHash,
    pub size: u64,
    pub deduped: bool,
}

/// The write authority over one store layout: a rooted handle on the store
/// root plus the pinned paths. All publication flows through this type.
pub struct Publisher {
    paths: StorePaths,
    root: StdRootedDir,
}

impl Publisher {
    /// Acquire the store root. Fails typed when the root cannot be opened as
    /// a directory (init creates it first; see `crate::init`).
    pub fn open(root: &Path) -> Result<Publisher, CheckpointError> {
        Ok(Publisher {
            paths: layout(root),
            root: RootedDir::open(root)?,
        })
    }

    /// The pinned layout this publisher writes into.
    pub fn paths(&self) -> &StorePaths {
        &self.paths
    }

    /// The rooted authority over the store root (for callers composing
    /// rooted reads around their publications).
    pub(crate) fn rooted(&self) -> &StdRootedDir {
        &self.root
    }

    /// `objects/<hh>/<hash>` presence check (`BlobStore.has`, `cas.mjs:58`):
    /// ENOENT is the recognized absence (`Ok(None)` from the rooted lstat);
    /// any other I/O error propagates — absent and unreadable are different
    /// facts everywhere.
    fn object_present(&self, hash: &ContentHash) -> Result<bool, CheckpointError> {
        let rel = format!("objects/{}/{}", hash.shard(), hash.as_str());
        Ok(self.root.metadata(&rel)?.is_some())
    }

    /// Store bytes; returns the address. Storing content already present is
    /// free (`putBytes`, `src/cas.mjs:86-109`).
    pub fn publish_bytes(
        &self,
        label: &str,
        bytes: &[u8],
    ) -> Result<PublishedReceipt, CheckpointError> {
        // pathFor's regex gate over the address we just computed — always
        // true for sha256_hex output, kept because the gate owns the code.
        let hash = ContentHash::new(sha256_hex(bytes))?;
        let size = bytes.len() as u64;
        if self.object_present(&hash)? {
            return Ok(PublishedReceipt {
                hash,
                size,
                deduped: true,
            });
        }

        let staged_path = self.stage_in_tmp(label, bytes)?;
        let shard_rel = format!("objects/{}", hash.shard());
        let promote = || -> Result<(), CheckpointError> {
            self.root.ensure_dir_all(&shard_rel)?;
            let target = self
                .paths
                .objects_dir
                .join(hash.shard())
                .join(hash.as_str());
            std::fs::rename(&staged_path, &target).map_err(|e| {
                checkpoint_fs::error::io(e, "promote", &target.display().to_string())
            })?;
            sync_dir_best_effort(&self.paths.objects_dir.join(hash.shard()));
            Ok(())
        };
        let result = promote();
        if result.is_err() {
            // HANDLER: cleanup then rethrow — the staging file is swept, the
            // failure propagates (cas.mjs:101-107).
            let _ = std::fs::remove_file(&staged_path);
        }
        result?;
        Ok(PublishedReceipt {
            hash,
            size,
            deduped: false,
        })
    }

    /// Stage bytes under `<root>/tmp/` with an exclusive create and fsync
    /// them (`putBytes` stage arm, `cas.mjs:92-99`). Returns the staged
    /// path. On failure the orphan stays in `tmp/` for GC sweep, exactly as
    /// the JS.
    pub(crate) fn stage_in_tmp(
        &self,
        label: &str,
        bytes: &[u8],
    ) -> Result<PathBuf, CheckpointError> {
        self.root.ensure_dir_all("tmp")?;
        let staged_rel = staging_name(label);
        validate_rel_path(&staged_rel)?;
        let staged_path = self.paths.tmp_dir.join(&staged_rel);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_path)
            .map_err(|e| {
                checkpoint_fs::error::io(e, "stage", &staged_path.display().to_string())
            })?;
        file.write_all(bytes)
            .map_err(|e| checkpoint_fs::error::io(e, "write staging", &staged_rel))?;
        file.sync_all()
            .map_err(|e| checkpoint_fs::error::io(e, "fsync staging", &staged_rel))?;
        drop(file);
        Ok(staged_path)
    }

    /// Write-or-nothing publication of a small entity (record, config),
    /// mirroring `durableWrite(target, bytes, {tmpDir})`
    /// (`src/durable.mjs:68-91`): stage in `tmp/`, fsync the file, ensure
    /// the destination directory, rename, fsync the destination directory
    /// (best-effort / win32 no-op). Atomicity comes from the rename;
    /// durability from the syncs.
    ///
    /// Mirrored JS behavior (not a defect introduced here): this path has NO
    /// staging sweep on failure — an orphan stays under `tmp/`.
    pub(crate) fn durable_write_via_tmp(
        &self,
        target_rel: &str,
        bytes: &[u8],
    ) -> Result<(), CheckpointError> {
        validate_rel_path(target_rel)?;
        let (parent_rel, final_name) = match target_rel.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", target_rel),
        };
        if !parent_rel.is_empty() {
            self.root.ensure_dir_all(parent_rel)?;
        }
        let staged_path = self.stage_in_tmp("write", bytes)?;
        let target_path = self.paths.root.join(target_rel);
        std::fs::rename(&staged_path, &target_path)
            .map_err(|e| checkpoint_fs::error::io(e, "rename", target_rel))?;
        if !parent_rel.is_empty() {
            sync_dir_best_effort(&self.paths.root.join(parent_rel));
        }
        let _ = final_name;
        Ok(())
    }
}

/// fsync a directory where the platform supports it; a documented no-op on
/// Windows (`syncDir`, `src/durable.mjs:11-31`). Best-effort like the JS: a
/// failed dir sync means "no extra guarantee", never an error — the
/// file-level fsync + atomic rename still hold.
fn sync_dir_best_effort(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(handle) = std::fs::File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    #[cfg(windows)]
    {
        let _ = dir;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-store-publish-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempRoot(path)
        }

        fn publisher(&self) -> Publisher {
            Publisher::open(&self.0).unwrap()
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// putBytes parity: address = sha256 of bytes, filed at objects/<hh>/<hash>.
    #[test]
    fn published_bytes_land_at_their_sha256_address() {
        let root = TempRoot::new();
        let pubr = root.publisher();
        let receipt = pubr.publish_bytes("blob", b"hello").unwrap();
        assert_eq!(
            receipt.hash.as_str(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(receipt.size, 5);
        assert!(!receipt.deduped);
        let stored = root
            .0
            .join("objects/2c/2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
        assert_eq!(std::fs::read(stored).unwrap(), b"hello");
    }

    /// A pre-existing address short-circuits with deduped=true (cas.mjs:89).
    #[test]
    fn republishing_identical_bytes_dedupes() {
        let root = TempRoot::new();
        let pubr = root.publisher();
        let first = pubr.publish_bytes("blob", b"same").unwrap();
        assert!(!first.deduped);
        // Corrupt nothing; just republish.
        let second = pubr.publish_bytes("blob", b"same").unwrap();
        assert_eq!(second.hash, first.hash);
        assert!(second.deduped);
        assert_eq!(second.size, first.size);
    }

    /// Staging is confined to tmp/ with the pinned filename shape; after a
    /// successful promote no staging orphan remains anywhere.
    #[test]
    fn no_staging_orphans_after_a_clean_publish() {
        let root = TempRoot::new();
        let pubr = root.publisher();
        pubr.publish_bytes("blob", b"x").unwrap();
        let leftovers: Vec<String> = std::fs::read_dir(root.0.join("tmp"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            leftovers.is_empty(),
            "unexpected staging leftovers: {leftovers:?}"
        );
    }

    /// Promote failure sweeps the staging file and rethrows (cas.mjs:101-107).
    ///
    /// The blocking must sit BETWEEN staging and promote: anything at the
    /// target address dedupes short, and a non-directory at `objects/` or
    /// its shard refuses the presence walk BEFORE staging. A read-only shard
    /// directory is the one deterministic post-stage failure: the presence
    /// walk only needs r-x, ensure_dir_all only opens existing components,
    /// and the rename needs +w — EACCES after the staged file is fsynced.
    #[cfg(unix)]
    #[test]
    fn promote_failure_sweeps_staging_and_rethrows() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempRoot::new();
        let pubr = root.publisher();
        // Root ignores directory write bits; skip rather than lie green.
        let probe = root.0.join(".probe");
        std::fs::write(&probe, b"").unwrap();
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(&probe).unwrap().uid() == 0 {
            return; // root ignores directory write bits; skip rather than lie green
        }

        let bytes = b"blocked-by-perms";
        let hash = ContentHash::new(sha256_hex(bytes)).unwrap();
        let shard = root.0.join(format!("objects/{}", hash.shard()));
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o555)).unwrap();

        let err = pubr.publish_bytes("blob", bytes).unwrap_err();

        // Typed propagation, not a raw errno leak.
        assert_eq!(err.code, "EACCES");
        // The staged file was swept: tmp/ holds no leftovers.
        let leftovers: Vec<String> = std::fs::read_dir(root.0.join("tmp"))
            .expect("tmp exists — staging happened")
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(leftovers.is_empty(), "staging swept, got {leftovers:?}");
        // The target address still holds no object.
        assert!(!shard.join(hash.as_str()).exists());

        // Restore perms so Drop can clean up.
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

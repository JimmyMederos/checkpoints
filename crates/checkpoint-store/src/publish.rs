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
//!    shard directory — POSIX; win32 reports the honest `dir_synced: false`
//!    exactly like JS `syncDir` (`durable.mjs:17`, honest platform note).
//! 4. a promote failure sweeps the staging file and rethrows
//!    (`cas.mjs:101-107`).
//!
//! # Authority continuity (Gate 2 wave-1 writer hardening)
//!
//! EVERY filesystem effect of this module runs through the
//! [`checkpoint_fs::RootedDir`] authority — there are no ambient
//! `std::fs::rename`/`OpenOptions`/`remove_file` calls on joined paths left.
//! Staging, promotion, verification, and cleanup all flow through
//! [`checkpoint_fs::RootedDir::stage_publication`] /
//! [`checkpoint_fs::StagedPublication`]: the tmp directory and destination
//! shard are held as pinned, identity-witnessed handles derived through the
//! root handle chain (no-follow per component), the promotion is one
//! *at()-style relative rename between two held handles, a root renamed or
//! replaced after open refuses typed (`fs/root-identity-changed`) before any
//! effect, and any post-create failure sweeps the staged file THROUGH the
//! pinned tmp handle. A successful promotion is additionally VERIFIED
//! through a fresh authority walk before its receipt is issued
//! (`fs/promote-unverified` otherwise) — an Ok receipt names bytes visible
//! at their address, never bytes stranded in a detached inode by a mid-air
//! shard swap.
//!
//! # Dedup integrity correction (documented classification:
//! contract-compatible safety correction)
//!
//! The JS short-circuits dedup on mere ADDRESS presence (`has(hash)`,
//! `cas.mjs:89`): corrupt bytes at the target address yield a successful
//! deduped receipt pointing at bad data. This port verifies BEFORE deduping,
//! under the ROLE-DERIVED protocol (R-10, as refined by the wave-2
//! adversarial round):
//!
//! 1. **stat** the existing object through authority
//!    ([`RootedDir::metadata`], no-follow);
//! 2. **size gate**: its length != `bytes.len()` — the expected size, which
//!    this call itself knows because it holds the payload — refuses typed
//!    `cas/corrupt-object` with detail `{hash, actual: "size-mismatch",
//!    quarantined: null}` (the reader's verdict shape);
//! 3. **bounded rehash**: equal size stream-hashes EXACTLY `bytes.len()`
//!    bytes (the budget IS the expected size — bounded by construction,
//!    zero unbounded memory) and compares against the address; a mismatch
//!    refuses typed `cas/corrupt-object` as today.
//!
//! A match returns `deduped = true`. The writer does NOT republish over the
//! corrupt object and does NOT quarantine it — the bytes stay exactly where
//! they are, and the refusal mirrors what a reader of the same address
//! would report. Classification: a safety correction to an unsafe JS
//! short-circuit; the success surfaces (`deduped` receipt shape, hash,
//! size) are byte-identical to the contract, only the corrupt-at-address
//! case changes from "silently succeed" to a typed refusal.
//!
//! # Role-derived budgets, not a global ceiling
//!
//! There is deliberately NO fixed byte ceiling on dedup rehash or on
//! publication itself. Governing law (rust-campaign/GOVERNING-DIRECTION.md,
//! §"Streaming and role-specific budgets") forbids imposing the FILES 256
//! MiB per-file capture ceiling on every CAS object: custom lane manifests
//! may legally exceed it. The rehash bound is derived FROM THE CALL — the
//! expected size is `bytes.len()` — so any legitimately published object of
//! any size rehashes in O(size) streamed I/O with O(1) buffered memory,
//! and publication above the old cap stays IDEMPOTENT (first publish and
//! republish of identical bytes both succeed). R-10 (dedup rehash before
//! `deduped = true`) and R-13 (publish internally consistent entries:
//! size == length hashed, hash == bytes hashed) both hold at every size.
//!
//! # Fresh-publish receipt proof (`PublishOptions.expected_content`)
//!
//! ADOPTED: checkpoint-fs landed the pinned `ContentExpectation
//! { sha256_hex, budget }` interface, and [`Publisher::publish_bytes`]
//! supplies it on every fresh publish — `sha256_hex = sha256(bytes)` (the
//! content address) and `budget = ByteBudget { role: "cas-object", bytes:
//! bytes.len() }`, role-derived by construction (the budget is exactly the
//! payload size). The post-promote verification therefore stream-hashes the
//! published bytes through the no-follow handle before the receipt issues:
//! every object receipt certifies PROMOTED BYTES, not merely a name. The
//! record/manifest/store.json writers (`record.rs`, `manifest.rs`,
//! `init.rs`) are OTHER LANES' files and should adopt `expected_content`
//! next — their hashes are known pre-write.

use std::path::Path;
use std::sync::Arc;

use checkpoint_format::error::integrity_error;
use checkpoint_format::layout::{layout, StorePaths};
use checkpoint_format::{sha256_hex, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::{
    ByteBudget, ContentExpectation, EntryKind, PublishOptions, RootedDir, StdRootedDir,
};

use crate::rand::{default_source, try_staging_name, EntropySource};

/// The seam observer wired into every OBJECT publication: checkpoint-fs
/// announces the boundary; this side owns the policy — the JS-protocol crash
/// seam (`crate::seam`). Function item, so the `&dyn` coercion is `'static`.
fn seam_on_boundary(boundary: &str) {
    crate::seam::crash_point(boundary);
}

/// [`PublishOptions::DURABLE`] plus the five publication-boundary seams AND
/// the FRESH-PUBLISH RECEIPT PROOF: `expected_content` carries the content
/// address just computed from the very bytes being staged, under a
/// ROLE-DERIVED budget sized exactly to the payload (`bytes.len()`), so the
/// post-promote verification makes every success receipt certify PROMOTED
/// BYTES, not merely a name (checkpoint-fs BLOCKER 1 interface; R-13:
/// published entries are internally consistent — size == length hashed,
/// hash == bytes hashed). Wired ONLY on object publication (`publish_bytes`,
/// the path lane manifests ride); record and config writes keep their own
/// coarser save-level seams, so an armed boundary name can never fire during
/// init's bootstrap write or a record mint.
fn object_publish_options(hash_hex: &str, payload_len: u64) -> PublishOptions<'_> {
    let on_boundary: &(dyn Fn(&str) + Send + Sync) = &seam_on_boundary;
    PublishOptions {
        fsync: true,
        on_boundary: Some(on_boundary),
        on_pre_promote: None,
        expected_content: Some(ContentExpectation {
            sha256_hex: hash_hex,
            budget: ByteBudget {
                role: "cas-object",
                bytes: payload_len,
            },
        }),
    }
}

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
    /// The entropy source minting staging-name suffixes (Gate 2 wave-1
    /// entropy seam). Production carries [`crate::rand::GetrandomSource`];
    /// tests inject a failing source to kill-test the typed refusal.
    entropy: Arc<dyn EntropySource>,
}

impl Publisher {
    /// Acquire the store root. Fails typed when the root cannot be opened as
    /// a directory (init creates it first; see `crate::init`). The opened
    /// handle's identity is witnessed against the acquisition path, and
    /// every publication revalidates that binding before its effects
    /// (`fs/root-identity-changed` when the path stops naming the witnessed
    /// inode).
    pub fn open(root: &Path) -> Result<Publisher, CheckpointError> {
        Publisher::open_with_entropy(root, default_source())
    }

    /// [`Publisher::open`] with an INJECTED ENTROPY SOURCE for staging-name
    /// minting — the test seam of the fail-closed entropy law. The public
    /// contract is identical; production uses [`Publisher::open`], which
    /// supplies the OS-entropy [`GetrandomSource`].
    pub fn open_with_entropy(
        root: &Path,
        entropy: Arc<dyn EntropySource>,
    ) -> Result<Publisher, CheckpointError> {
        Ok(Publisher {
            paths: layout(root),
            root: RootedDir::open(root)?,
            entropy,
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

    /// The typed `cas/corrupt-object` refusal with the reader's exact
    /// verdict shape (`{hash, actual, quarantined: null}`, mirroring
    /// checkpoint-cas' read-side nucleus): bytes left in place, not
    /// quarantined, not overwritten.
    fn corrupt_object_error(&self, hash: &ContentHash, actual: &str) -> CheckpointError {
        integrity_error(
            "cas/corrupt-object",
            format!(
                "object {hash} failed verification (actual: {actual}); \
                 refusing dedup onto corrupt bytes (not quarantined, not \
                 overwritten — the corrupt verdict is left for the reader)"
            ),
            JsonObject::from([
                ("hash", JsonValue::from(hash.as_str())),
                ("actual", JsonValue::from(actual)),
                ("quarantined", JsonValue::Null),
            ]),
        )
    }

    /// `objects/<hh>/<hash>` integrity witness (`BlobStore.has` hardened):
    /// `Ok(None)` = absent at the address (the rooted walk answers ENOENT as
    /// absent, C8); `Ok(true)` = present AND its stored bytes re-hash to the
    /// address they were filed under; `Err(cas/corrupt-object)` = present
    /// but corrupt — mirrored from the reader's verdict, bytes left in
    /// place (see the module doc's dedup correction note).
    ///
    /// ROLE-DERIVED PROTOCOL (R-10; GOVERNING-DIRECTION §"Streaming and
    /// role-specific budgets"): `expected_len` is `bytes.len()` — the size
    /// this very call holds — never a global constant. Stat first; a
    /// wrong-length or non-regular occupant refuses
    /// `actual: "size-mismatch"` WITHOUT reading a byte; an equal-size
    /// occupant is stream-hashed under a budget that is exactly
    /// `expected_len`, so the rehash is bounded by construction at every
    /// payload size and idempotency holds above any fixed cap.
    fn verified_object_at_address(
        &self,
        hash: &ContentHash,
        expected_len: u64,
    ) -> Result<bool, CheckpointError> {
        let rel = format!("objects/{}/{}", hash.shard(), hash.as_str());
        let Some(meta) = self.root.metadata(&rel)? else {
            return Ok(false);
        };
        if meta.kind != EntryKind::File || meta.len != expected_len {
            return Err(self.corrupt_object_error(hash, "size-mismatch"));
        }
        let budget = ByteBudget {
            role: "cas-object",
            bytes: expected_len,
        };
        match self.root.hash_file_streaming(&rel, budget)? {
            Some((outcome, actual)) if outcome.bytes == expected_len && actual == hash.as_str() => {
                Ok(true)
            }
            Some((_, actual)) => Err(self.corrupt_object_error(hash, &actual)),
            // Vanished between stat and read (C8): treat as absent; the
            // caller proceeds to a fresh publish of the very bytes it holds.
            None => Ok(false),
        }
    }

    /// Store bytes; returns the address. Storing content already present is
    /// free (`putBytes`, `src/cas.mjs:86-109`) — after the stored bytes are
    /// verified against their address (see the module doc).
    pub fn publish_bytes(
        &self,
        label: &str,
        bytes: &[u8],
    ) -> Result<PublishedReceipt, CheckpointError> {
        // pathFor's regex gate over the address we just computed — always
        // true for sha256_hex output, kept because the gate owns the code.
        let hash = ContentHash::new(sha256_hex(bytes))?;
        let size = bytes.len() as u64;
        // Dedup verification is ROLE-DERIVED: the expected size is exactly
        // this call's payload length (see `verified_object_at_address`).
        if self.verified_object_at_address(&hash, size)? {
            return Ok(PublishedReceipt {
                hash,
                size,
                deduped: true,
            });
        }

        // Stage in tmp/ THROUGH AUTHORITY, then promote into the shard with
        // a handle-relative rename + post-promote visibility verification.
        // Any failure sweeps the staging file through the pinned tmp handle
        // (StagedPublication's Drop) and propagates (cas.mjs:101-107).
        let shard_rel = format!("objects/{}", hash.shard());
        let staging = try_staging_name(self.entropy.as_ref(), label)?;
        let options = object_publish_options(hash.as_str(), size);
        let staged = self
            .root
            .stage_named_publication("tmp", &staging, bytes, options)?;
        staged.promote(&shard_rel, hash.as_str(), options)?;
        Ok(PublishedReceipt {
            hash,
            size,
            deduped: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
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
    /// The blocking must sit BETWEEN staging and promote: anything at
    /// the target address dedupes short, and a non-directory at `objects/` or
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

    /// DEDUP INTEGRITY CORRECTION: corrupt bytes at a valid address refuse
    /// the publish typed (`cas/corrupt-object`, the reader's verdict), the
    /// original bytes stay untouched, nothing is quarantined or republished,
    /// and no staging file leaks into tmp/.
    #[test]
    fn dedup_onto_a_corrupt_object_refuses_and_leaves_bytes_in_place() {
        let root = TempRoot::new();
        let pubr = root.publisher();
        let bytes = b"payload-for-corruption";
        let receipt = pubr.publish_bytes("blob", bytes).unwrap();
        assert!(!receipt.deduped);

        // The adversarial actor plants corrupt bytes at the valid address.
        let rel = format!("objects/{}/{}", receipt.hash.shard(), receipt.hash.as_str());
        let address = root.0.join(&rel);
        std::fs::write(&address, b"corrupt-not-the-payload").unwrap();

        let err = pubr.publish_bytes("blob", bytes).unwrap_err();
        assert_eq!(err.code, "cas/corrupt-object", "{err}");

        // Original (corrupt) bytes untouched — not republished, not moved.
        assert_eq!(std::fs::read(&address).unwrap(), b"corrupt-not-the-payload");
        // No staging leftovers from the refused publish.
        let leftovers: Vec<String> = std::fs::read_dir(root.0.join("tmp"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(leftovers.is_empty(), "tmp swept, got {leftovers:?}");
    }

    /// ROLE-DERIVED SIZE GATE: an object of the WRONG LENGTH at a valid
    /// address refuses WITHOUT reading its bytes — typed
    /// `cas/corrupt-object` with detail `actual: "size-mismatch"`, the
    /// reader's verdict shape.
    #[test]
    fn dedup_onto_a_wrong_length_object_refuses_size_mismatch() {
        let root = TempRoot::new();
        let pubr = root.publisher();
        let bytes = b"size-gate-payload";
        let receipt = pubr.publish_bytes("blob", bytes).unwrap();

        // Plant a wrong-LENGTH occupant (same prefix, different length).
        let rel = format!("objects/{}/{}", receipt.hash.shard(), receipt.hash.as_str());
        let address = root.0.join(&rel);
        std::fs::write(&address, b"size-gate-payload-trailing").unwrap();

        let err = pubr.publish_bytes("blob", bytes).unwrap_err();
        assert_eq!(err.code, "cas/corrupt-object", "{err}");
        assert_eq!(
            err.detail.get("actual").and_then(|v| v.as_str()),
            Some("size-mismatch"),
            "detail: {:?}",
            err.detail
        );
        assert_eq!(err.detail.get("quarantined"), Some(&JsonValue::Null));
        // The occupant is untouched — not republished over.
        assert_eq!(
            std::fs::read(&address).unwrap(),
            b"size-gate-payload-trailing"
        );
    }

    /// Same-length wrong BYTES still refuse via the rehash arm, with
    /// `actual` naming what the occupant hashes to (the reader's shape).
    #[test]
    fn dedup_onto_same_length_wrong_bytes_refuses_with_hash_detail() {
        let root = TempRoot::new();
        let pubr = root.publisher();
        let bytes = b"equal-length-A";
        let receipt = pubr.publish_bytes("blob", bytes).unwrap();
        assert_eq!(bytes.len(), b"equal-length-B".len());

        let rel = format!("objects/{}/{}", receipt.hash.shard(), receipt.hash.as_str());
        let address = root.0.join(&rel);
        std::fs::write(&address, b"equal-length-B").unwrap();

        let err = pubr.publish_bytes("blob", bytes).unwrap_err();
        assert_eq!(err.code, "cas/corrupt-object", "{err}");
        assert_eq!(
            err.detail.get("actual").and_then(|v| v.as_str()),
            Some(sha256_hex(b"equal-length-B").as_str()),
            "detail: {:?}",
            err.detail
        );
        // Occupant untouched.
        assert_eq!(std::fs::read(&address).unwrap(), b"equal-length-B");
    }

    /// STORE-ROOT REPLACEMENT: between validation and publish the whole root
    /// directory is swapped for a fresh one. The publish fails TYPED
    /// (`fs/root-identity-changed`), nothing lands in the replacement tree,
    /// and outside sentinels prove nothing escaped.
    #[test]
    fn store_root_replaced_between_validation_and_publish_fails_typed() {
        let base = TempRoot::new();
        let root_path = base.0.join("store");
        std::fs::create_dir(&root_path).unwrap();
        let pubr = Publisher::open(&root_path).unwrap();

        // Outside sentinel: a sibling directory a redirected write could hit.
        let outside = base.0.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("sentinel"), b"untouched").unwrap();

        // Swap: rename the witnessed root away, put a fresh dir at its name.
        let old = base.0.join("store-old");
        std::fs::rename(&root_path, &old).unwrap();
        std::fs::create_dir(&root_path).unwrap();

        let err = pubr.publish_bytes("blob", b"escape").unwrap_err();
        assert_eq!(err.code, "fs/root-identity-changed", "{err}");

        // Nothing was written through the replaced path…
        let planted: Vec<String> = std::fs::read_dir(&root_path)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(planted.is_empty(), "fresh replacement tree got {planted:?}");
        // …and nothing escaped outside.
        assert_eq!(
            std::fs::read(outside.join("sentinel")).unwrap(),
            b"untouched"
        );
        let outside_entries: Vec<String> = std::fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(outside_entries, vec!["sentinel".to_string()]);
        // The detached original tree holds no published object either: the
        // refusal fired BEFORE staging.
        let old_entries: Vec<String> = std::fs::read_dir(&old)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(old_entries.is_empty(), "old tree got {old_entries:?}");
    }

    /// STORE-ROOT REPLACEMENT via SYMLINK: the root name re-linked at a
    /// directory OUTSIDE the original tree must fail typed and never write
    /// through the link.
    #[cfg(unix)]
    #[test]
    fn store_root_relinked_to_a_symlink_outside_fails_typed() {
        let base = TempRoot::new();
        let root_path = base.0.join("store");
        std::fs::create_dir(&root_path).unwrap();
        let pubr = Publisher::open(&root_path).unwrap();

        let decoy = base.0.join("decoy-store");
        std::fs::create_dir(&decoy).unwrap();
        std::fs::write(decoy.join("sentinel"), b"untouched").unwrap();

        std::fs::remove_dir(&root_path).unwrap();
        std::os::unix::fs::symlink(&decoy, &root_path).unwrap();

        let err = pubr.publish_bytes("blob", b"escape").unwrap_err();
        assert_eq!(err.code, "fs/root-identity-changed", "{err}");
        // The symlink target holds only the sentinel: nothing followed.
        let entries: Vec<String> = std::fs::read_dir(&decoy)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(entries, vec!["sentinel".to_string()]);
    }

    /// TMP REPLACEMENT: `<root>/tmp` swapped for a symlink pointing OUTSIDE
    /// the root mid-flight — staging refuses typed instead of following it,
    /// and the outside directory stays untouched.
    #[cfg(unix)]
    #[test]
    fn tmp_replaced_by_an_outside_symlink_is_never_followed() {
        let base = TempRoot::new();
        let pubr = base.publisher();

        let outside = base.0.join("outside-tmp");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("sentinel"), b"untouched").unwrap();

        // Adversarial swap before the publish's staging step.
        let tmp = base.0.join("tmp");
        let _ = std::fs::remove_dir_all(&tmp);
        std::os::unix::fs::symlink(&outside, &tmp).unwrap();

        let err = pubr.publish_bytes("blob", b"escape-via-tmp").unwrap_err();
        assert_eq!(err.code, "fs/type-mismatch", "{err}");

        // The link target holds only the sentinel: staging never followed.
        let entries: Vec<String> = std::fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(entries, vec!["sentinel".to_string()]);
    }

    /// SHARD REPLACEMENT: `objects/<hh>` replaced by a symlink to another
    /// directory — inside the root or outside it — refuses typed and writes
    /// nothing through the link.
    #[cfg(unix)]
    #[test]
    fn shard_replaced_by_a_symlink_refuses_promotion() {
        for target_inside_root in [true, false] {
            let base = TempRoot::new();
            let pubr = base.publisher();

            let objects = base.0.join("objects");
            std::fs::create_dir(&objects).unwrap();
            let inside_decoy = objects.join("decoy");
            std::fs::create_dir(&inside_decoy).unwrap();
            let outside_decoy = base.0.join("outside-shard");
            std::fs::create_dir(&outside_decoy).unwrap();
            std::fs::write(outside_decoy.join("sentinel"), b"untouched").unwrap();

            let bytes = b"shard-swap-probe";
            let hash = ContentHash::new(sha256_hex(bytes)).unwrap();
            let shard_link = objects.join(hash.shard());
            let target = if target_inside_root {
                inside_decoy.clone()
            } else {
                outside_decoy.clone()
            };
            std::os::unix::fs::symlink(&target, &shard_link).unwrap();

            let err = pubr.publish_bytes("blob", bytes).unwrap_err();
            assert_eq!(
                err.code, "fs/type-mismatch",
                "{err} (inside={target_inside_root})"
            );

            // Neither decoy received the object; the outside sentinel stands.
            assert!(std::fs::read_dir(&inside_decoy).unwrap().next().is_none());
            let entries: Vec<String> = std::fs::read_dir(&outside_decoy)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(entries, vec!["sentinel".to_string()]);
            // And no staging leaked into tmp/.
            if let Ok(entries) = std::fs::read_dir(base.0.join("tmp")) {
                let leftovers: Vec<String> = entries
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect();
                assert!(leftovers.is_empty(), "tmp swept, got {leftovers:?}");
            }
        }
    }

    /// RENAME RACE: while a burst of publishes runs, an adversary repeatedly
    /// swaps the `objects/` tree. Every outcome is complete-or-refused, zero
    /// partial files exist anywhere under objects/, every staged file is
    /// consumed or swept (tmp/ ends empty), and sentinels stand.
    #[test]
    fn concurrent_shard_swaps_yield_complete_or_refused_never_partial() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::thread;

        let base = TempRoot::new();
        let root_path = base.0.join("store");
        std::fs::create_dir(&root_path).unwrap();
        std::fs::write(root_path.join("sentinel"), b"untouched").unwrap();

        let publisher = Arc::new(Publisher::open(&root_path).unwrap());

        let stop = Arc::new(AtomicBool::new(false));
        let racer_stop = stop.clone();
        let racer_root = root_path.clone();
        let racer = thread::spawn(move || {
            let objects = racer_root.join("objects");
            let mut generation = 0u64;
            while !racer_stop.load(Ordering::SeqCst) {
                generation += 1;
                // Swap: move the live tree aside, discard it, start fresh.
                let _ = std::fs::rename(&objects, racer_root.join("objects.away"));
                let _ = std::fs::remove_dir_all(racer_root.join("objects.away"));
                let _ = std::fs::create_dir(&objects);
                let _ = generation;
                thread::sleep(std::time::Duration::from_micros(200));
                thread::yield_now();
            }
        });

        const THREADS: usize = 4;
        const PUBLISHES_PER_THREAD: usize = 40;
        type PublishResult = (Vec<u8>, Result<PublishedReceipt, CheckpointError>);
        let mut handles = Vec::new();
        for t in 0..THREADS {
            let publisher = publisher.clone();
            handles.push(thread::spawn(move || {
                let mut results: Vec<PublishResult> = Vec::new();
                for i in 0..PUBLISHES_PER_THREAD {
                    let bytes = format!("race-payload-{t}-{i}-{}", std::process::id()).into_bytes();
                    let receipt = publisher.publish_bytes("blob", &bytes);
                    results.push((bytes, receipt));
                }
                results
            }));
        }
        let all: Vec<Vec<PublishResult>> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        stop.store(true, Ordering::SeqCst);
        racer.join().unwrap();

        let mut oks = 0usize;
        let mut refused = 0usize;
        for results in &all {
            for (bytes, result) in results {
                match result {
                    Ok(receipt) => {
                        assert_eq!(receipt.hash.as_str(), sha256_hex(bytes));
                        assert!(!receipt.deduped);
                        oks += 1;
                    }
                    Err(err) => {
                        // Typed refusals only; every code names its class.
                        assert!(!err.code.is_empty(), "empty code: {err}");
                        refused += 1;
                    }
                }
            }
        }
        assert!(oks > 0, "race refused everything; test exercised nothing");
        assert!(
            refused > 0,
            "racer never won a swap; test exercised nothing"
        );

        // ZERO PARTIALS: every regular file anywhere under objects/ hashes
        // to the address it sits at. A torn promote would violate this.
        fn assert_whole_objects(dir: &Path) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.is_dir() {
                    assert_whole_objects(&path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    let name = entry.file_name().into_string().unwrap();
                    assert_eq!(sha256_hex(&bytes), name, "partial/torn object at {path:?}");
                }
            }
        }
        assert_whole_objects(&root_path.join("objects"));

        // Every staging file was promoted away or swept through authority.
        let leftovers: Vec<String> = std::fs::read_dir(root_path.join("tmp"))
            .expect("tmp exists")
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            leftovers.is_empty(),
            "staging swept under race, got {leftovers:?}"
        );

        // Sentinels intact.
        assert_eq!(
            std::fs::read(root_path.join("sentinel")).unwrap(),
            b"untouched"
        );
    }
}

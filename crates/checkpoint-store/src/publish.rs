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
//! # Dedup passes through the SAME receipt discipline as fresh publication
//! (Gate 2 wave-1 hardening REVISION 3)
//!
//! VERIFIED BLOCKER (this revision): the dedup short-circuit returned
//! `deduped: true` from address-presence + content verification alone, with
//! NONE of the fresh-publication receipt guards. A root renamed away and
//! replaced mid-dedup certified hashes of a DETACHED old root while the
//! operator-visible store did not contain the object; a final-name
//! replacement after the hash certified stale truth. Correction — dedup is
//! now guarded end to end, in this exact order:
//!
//! 1. **PRE**: [`RootedDir::revalidate_binding`] — the store path must
//!    still name the witnessed inode before anything is read
//!    (`fs/root-identity-changed` on swap);
//! 2. **NO-FOLLOW OPEN** of `objects/<hh>/<hash>` THROUGH the root
//!    authority; the opened handle is HELD for the whole verification (the
//!    continuous witness — every later step reads THE SAME inode);
//! 3. **fstat** via [`checkpoint_fs::backend::file_identity`]: a non-file
//!    or wrong-size occupant refuses `cas/corrupt-object` with
//!    `{actual: "size-mismatch"}` exactly as before, zero content read;
//! 4. **stream-hash THROUGH THE HELD HANDLE** under
//!    `ByteBudget { role: "cas-object", bytes: expected_len }`; mismatch →
//!    `cas/corrupt-object` as before;
//! 5. **FINAL ADDRESS WITNESS**: the name is re-derived through a FRESH
//!    authority walk (promote's directory-leg discipline) and must STILL
//!    resolve — no-follow reopen — to THE SAME inode that was just hashed;
//!    any swap/replacement refuses typed `cas/address-unverified`;
//! 6. **POST**: [`RootedDir::revalidate_binding`] once more immediately
//!    BEFORE `deduped: true` is returned.
//!
//! ## Classification note: `cas/address-unverified`
//!
//! A distinct store-side code (not a reuse of checkpoint-fs'
//! `fs/promote-unverified`): dedup promotes nothing, so "promote-unverified"
//! is the wrong vocabulary — the failed proof is that an ADDRESS stopped
//! naming the bytes just verified. Constructor follows the existing
//! `integrity_error` pattern with detail `{hash, reason}` where reason is
//! one of `identity` (fresh-walk reopen saw a different inode),
//! `absent` (the verified name vanished), or `type` (the name no longer
//! resolves as a regular file through no-follow — a symlink is refused and
//! its target NEVER followed). Like `fs/promote-unverified`, it certifies
//! nothing: no receipt, no overwrite, bytes left exactly as found.
//!
//! # Deterministic injection ([`DedupProbe`])
//!
//! Following the established probe conventions (`InitAuthorityProbe`,
//! `EntropySource`), an optional observer fires between the guards so tests
//! can act inside the verification window deterministically. Production
//! default is the no-op unit type.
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
    backend::file_identity, ByteBudget, ContentExpectation, EntryKind, HandleIdentity,
    PlatformRootedDir, PublishOptions, RootedDir,
};

use crate::rand::{default_source, try_staging_name, EntropySource};

/// The seam observer wired into every OBJECT publication: checkpoint-fs
/// announces the boundary; this side owns the policy — the JS-protocol crash
/// seam (`crate::seam`). Function item, so the `&dyn` coercion is `'static`.
fn seam_on_boundary(boundary: &str) {
    crate::seam::crash_point(boundary);
}

/// Test seam for the DEDUP RECEIPT GUARDS (Gate 2 wave-1 hardening
/// REVISION 3), mirroring the [`crate::init::InitAuthorityProbe`]
/// convention: the hooks fire at the two points inside the dedup
/// verification window where a racing attacker could swap the store root or
/// the final address, and no boundary observer covers. Production passes
/// `()` — the no-op default.
pub trait DedupProbe: Send + Sync {
    /// Called after the existing object has been OPENED through the root
    /// authority, fstat-witnessed and its identity recorded, BEFORE the
    /// content leg hashes the held handle. Fires with the hex address.
    fn on_object_opened(&self, _hash: &str) {}
    /// Called after the content leg verified the held handle's bytes
    /// against their address, BEFORE the final-address witness re-derives
    /// the name through a fresh authority walk. Fires with the hex address.
    fn on_content_verified(&self, _hash: &str) {}
}

impl DedupProbe for () {}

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
    root: PlatformRootedDir,
    /// The entropy source minting staging-name suffixes (Gate 2 wave-1
    /// entropy seam). Production carries [`crate::rand::GetrandomSource`];
    /// tests inject a failing source to kill-test the typed refusal.
    entropy: Arc<dyn EntropySource>,
    /// The dedup-receipt-guard probe (REVISION 3). Production carries the
    /// no-op unit; tests inject a [`DedupProbe`] to swap the root or the
    /// final address mid-verification deterministically.
    dedup_probe: Arc<dyn DedupProbe>,
    /// The identity policy (REVISION 4): how a publication witnesses a
    /// file's inode identity. Production carries [`PlatformIdentity`]
    /// (backend `file_identity`; honest `None` on platforms without inode
    /// witness support). Tests may inject a policy answering None on ANY
    /// platform, exercising the content-only fail-closed path through the
    /// real production code.
    identity: Arc<dyn IdentityPolicy>,
}

/// How a publication witnesses a file's inode identity (REVISION 4).
///
/// Production carries [`PlatformIdentity`]. The trait exists so the
/// identity-UNAVAILABLE platform shape (Windows today) can be exercised by
/// integration tests on every platform WITHOUT a production behavior
/// switch: the test injects a policy that answers `Ok(None)` and the whole
/// guard chain runs exactly as it would on Windows — the final-address
/// CONTENT hash alone must fail closed.
pub trait IdentityPolicy: Send + Sync {
    /// Witness an open file's identity. `Ok(None)` = this platform/policy
    /// cannot witness inode identity (never pretend to match).
    fn witness(&self, file: &std::fs::File) -> std::io::Result<Option<HandleIdentity>>;
}

/// Production identity policy: the backend's `file_identity` (dev/ino where
/// the OS exposes it; honest `None` where it does not).
pub struct PlatformIdentity;

impl IdentityPolicy for PlatformIdentity {
    fn witness(&self, file: &std::fs::File) -> std::io::Result<Option<HandleIdentity>> {
        file_identity(file)
    }
}

impl Publisher {
    /// Acquire the store root. Fails typed when the root cannot be opened as
    /// a directory (init creates it first; see `crate::init`). The opened
    /// handle's identity is witnessed against the acquisition path, and
    /// every publication revalidates that binding before its effects
    /// (`fs/root-identity-changed` when the path stops naming the witnessed
    /// inode).
    pub fn open(root: &Path) -> Result<Publisher, CheckpointError> {
        Publisher::open_with_entropy_and_probe(root, default_source(), Arc::new(()))
    }

    /// [`Publisher::open`] with an INJECTED ENTROPY SOURCE for staging-name
    /// minting — the test seam of the fail-closed entropy law. The public
    /// contract is identical; production uses [`Publisher::open`], which
    /// supplies the OS-entropy [`GetrandomSource`].
    pub fn open_with_entropy(
        root: &Path,
        entropy: Arc<dyn EntropySource>,
    ) -> Result<Publisher, CheckpointError> {
        Publisher::open_with_entropy_and_probe(root, entropy, Arc::new(()))
    }

    /// [`Publisher::open`] with an INJECTED DEDUP PROBE — the test seam of
    /// the dedup receipt guards (see [`DedupProbe`]). The public contract is
    /// identical; production uses [`Publisher::open`] (no-op probe).
    pub fn open_with_probe(
        root: &Path,
        probe: Arc<dyn DedupProbe>,
    ) -> Result<Publisher, CheckpointError> {
        Publisher::open_with_entropy_and_probe(root, default_source(), probe)
    }

    /// The full injection constructor: entropy source AND dedup probe.
    pub fn open_with_entropy_and_probe(
        root: &Path,
        entropy: Arc<dyn EntropySource>,
        dedup_probe: Arc<dyn DedupProbe>,
    ) -> Result<Publisher, CheckpointError> {
        Publisher::open_full(root, entropy, dedup_probe, Arc::new(PlatformIdentity))
    }

    /// The complete injection constructor (REVISION 4): entropy source,
    /// dedup probe, AND identity policy. Tests inject an
    /// [`IdentityPolicy`] answering `None` to exercise the
    /// identity-unavailable platform shape through the unmodified
    /// production path.
    pub fn open_full(
        root: &Path,
        entropy: Arc<dyn EntropySource>,
        dedup_probe: Arc<dyn DedupProbe>,
        identity: Arc<dyn IdentityPolicy>,
    ) -> Result<Publisher, CheckpointError> {
        Ok(Publisher {
            paths: layout(root),
            root: RootedDir::open(root)?,
            entropy,
            dedup_probe,
            identity,
        })
    }

    /// The pinned layout this publisher writes into.
    pub fn paths(&self) -> &StorePaths {
        &self.paths
    }

    /// The rooted authority over the store root (for callers composing
    /// rooted reads around their publications).
    pub(crate) fn rooted(&self) -> &PlatformRootedDir {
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

    /// `objects/<hh>/<hash>` integrity witness (`BlobStore.has` hardened),
    /// under the FULL RECEIPT DISCIPLINE of fresh publication (REVISION 3 —
    /// see the module doc's guard chain): PRE root-binding revalidation;
    /// no-follow open THROUGH the root authority with the handle HELD as the
    /// continuous witness; fstat type/size gate (zero content read on
    /// mismatch); stream-hash THROUGH THE HELD HANDLE under the role-derived
    /// budget; the [`DedupProbe`] seam; FINAL ADDRESS WITNESS (fresh
    /// authority walk + no-follow reopen + inode identity compare); POST
    /// root-binding revalidation immediately before `deduped: true`.
    ///
    /// `Ok(None)`-shaped `Ok(false)` = absent at the address (the rooted
    /// walk answers ENOENT as absent, C8) → caller publishes fresh.
    /// `Err(cas/corrupt-object)` = present but corrupt — mirrored from the
    /// reader's verdict, bytes left in place. `Err(cas/address-unverified)`
    /// = content verified but the address changed mid-verification —
    /// nothing certified. `Err(fs/root-identity-changed)` = the store path
    /// stopped naming the witnessed inode before/after verification.
    ///
    /// ROLE-DERIVED PROTOCOL (R-10; GOVERNING-DIRECTION §"Streaming and
    /// role-specific budgets"): `expected_len` is `bytes.len()` — the size
    /// this very call holds — never a global constant, so idempotency holds
    /// at every payload size.
    fn verified_object_at_address(
        &self,
        hash: &ContentHash,
        expected_len: u64,
    ) -> Result<bool, CheckpointError> {
        // 1. PRE: the store path must still name the witnessed inode before
        // anything is read — a swapped root refuses typed here instead of
        // verifying a DETACHED tree.
        self.root.revalidate_binding()?;

        let rel = format!("objects/{}/{}", hash.shard(), hash.as_str());
        let Some(meta) = self.root.metadata(&rel)? else {
            return Ok(false);
        };
        // 2./3. NO-FOLLOW OPEN through the authority, held for the whole
        // verification. The lstat classification first keeps today's exact
        // refusal shape for a non-file occupant (`size-mismatch`, zero
        // bytes read).
        if meta.kind != EntryKind::File || meta.len != expected_len {
            return Err(self.corrupt_object_error(hash, "size-mismatch"));
        }
        let mut held = match self.root.open_regular_file(&rel)? {
            Some(file) => file,
            // Vanished between stat and open (C8/R3): treat as absent; the
            // caller proceeds to a fresh publish of the very bytes it holds.
            None => return Ok(false),
        };
        // fstat ON THE HELD HANDLE via file_identity: closes the
        // lstat→open window and records THE INODE whose bytes are about to
        // be hashed — the identity the final-address witness compares
        // against.
        let stat = held
            .metadata()
            .map_err(|e| checkpoint_fs::error::io(e, "fstat", &rel))?;
        if !stat.is_file() || stat.len() != expected_len {
            return Err(self.corrupt_object_error(hash, "size-mismatch"));
        }
        let hashed_identity = self
            .identity
            .witness(&held)
            .map_err(|e| checkpoint_fs::error::io(e, "witness dedup identity", &rel))?;

        // Injection seam #1: the occupant is opened, witnessed, sized — an
        // attacker may act before its bytes are hashed.
        self.dedup_probe.on_object_opened(hash.as_str());

        // 4. stream-hash THROUGH THE HELD HANDLE under the role budget (the
        // budget IS the expected size — bounded by construction, zero
        // unbounded memory at every payload size).
        let budget = ByteBudget {
            role: "cas-object",
            bytes: expected_len,
        };
        let actual = Self::stream_hash_held(&mut held, budget, &rel)?;
        if actual != hash.as_str() {
            return Err(self.corrupt_object_error(hash, &actual));
        }

        // Injection seam #2: content verified — an attacker may swap the
        // root or the final name before the witness legs run.
        self.dedup_probe.on_content_verified(hash.as_str());

        // 5. FINAL ADDRESS WITNESS: re-derive the name through a FRESH
        // authority walk (promote's directory-leg discipline) and confirm it
        // STILL resolves — no-follow reopen — to THE SAME inode just hashed.
        let fresh = match self.root.open_regular_file(&rel) {
            Ok(Some(file)) => file,
            Ok(None) => return Err(self.address_unverified_error(hash, "absent")),
            Err(err) => {
                // A terminal symlink refuses fs/type-mismatch from the
                // no-follow reopen WITHOUT following its target (C3); any
                // other walk failure equally means the name stopped naming
                // the verified object. Both refuse this typed code.
                let reason = if err.code == "fs/type-mismatch" {
                    "type"
                } else {
                    "walk"
                };
                return Err(self.address_unverified_error(hash, reason));
            }
        };
        if let (Some(witnessed), Some(now)) = (
            hashed_identity,
            self.identity
                .witness(&fresh)
                .map_err(|e| checkpoint_fs::error::io(e, "witness dedup address", &rel))?,
        ) {
            if witnessed != now {
                return Err(self.address_unverified_error(hash, "identity"));
            }
        }

        // Leg 4 — CONTENT OF THE FRESH WITNESS (REVISION 4): the identity
        // comparison alone cannot certify bytes. A same-inode same-length
        // rewrite after step 4 changes content WITHOUT changing identity,
        // and on platforms where `file_identity` answers None even a
        // wholesale final-name replacement passes the identity leg. So the
        // freshly reopened handle is hashed AGAIN under the same exact-length
        // role budget and must equal the expected content address — on EVERY
        // platform, unconditionally. The identity comparison above remains
        // as an additional guard where available.
        let mut fresh = fresh;
        let witness_digest = Self::stream_hash_held(&mut fresh, budget, &rel)?;
        if witness_digest != hash.as_str() {
            // The occupant at the address does not hash to its address:
            // the reader's own verdict shape, not a promote-shaped refusal.
            return Err(self.corrupt_object_error(hash, &witness_digest));
        }
        drop(fresh);
        drop(held);

        // 6. POST: one more binding revalidation BEFORE the receipt — a root
        // swapped during verification means the verified truth is detached
        // from the operator-visible store path; certify nothing.
        self.root.revalidate_binding()?;
        Ok(true)
    }

    /// The typed `cas/address-unverified` refusal (REVISION 3): content
    /// verified through the held handle, but the address did not re-resolve
    /// to THE SAME inode through a fresh authority walk. Certifies nothing.
    /// Classification: a store-side code distinct from checkpoint-fs'
    /// `fs/promote-unverified` — dedup promotes nothing; the failed proof is
    /// that an ADDRESS stopped naming the bytes just verified (see the
    /// module doc's classification note).
    fn address_unverified_error(&self, hash: &ContentHash, reason: &str) -> CheckpointError {
        integrity_error(
            "cas/address-unverified",
            format!(
                "object {hash} matched by content but its address did not re-resolve \
                 to the same inode through a fresh authority walk ({reason}); \
                 refusing to certify dedup onto an address that changed \
                 mid-verification"
            ),
            JsonObject::from([
                ("hash", JsonValue::from(hash.as_str())),
                ("reason", JsonValue::from(reason)),
            ]),
        )
    }

    /// Stream-hash an OPENED, HELD file handle to lowercase sha256 hex under
    /// `budget` — the dedup content leg reads THE SAME inode the fstat
    /// witnessed, never a re-resolved path. Size is measured on the handle
    /// first (an oversized occupant refuses before a byte is read); growth
    /// past the budget mid-stream refuses at the breach. Mirrors
    /// checkpoint-fs' post-promote hashing discipline at the caller side,
    /// because `RootedDir::hash_file_streaming` would open a FRESH walk and
    /// break the continuous-witness property this guard exists to prove.
    fn stream_hash_held(
        file: &mut std::fs::File,
        budget: ByteBudget,
        rel: &str,
    ) -> Result<String, CheckpointError> {
        use sha2::Digest;
        use std::io::Read;
        let stat = file
            .metadata()
            .map_err(|e| checkpoint_fs::error::io(e, "fstat", rel))?;
        if stat.len() > budget.bytes {
            return Err(checkpoint_fs::error::budget_exceeded(
                rel,
                budget.role,
                stat.len(),
                budget.bytes,
            ));
        }
        let mut hasher = sha2::Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| checkpoint_fs::error::io(e, "read", rel))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > budget.bytes {
                return Err(checkpoint_fs::error::budget_exceeded(
                    rel,
                    budget.role,
                    total,
                    budget.bytes,
                ));
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher.finalize()[..]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect())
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

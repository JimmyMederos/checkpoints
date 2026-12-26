//! Immutable object publication — the write side of the content-addressed
//! store: durable, verified promotion of content-addressed bytes.
//!
//! Protocol:
//!
//! 1. `hash = sha256(bytes)`; target `objects/<hh>/<hash>`; a pre-existing
//!    address short-circuits with `deduped = true`. There is deliberately NO
//!    O_EXCL on the final path — concurrent identical publishes are safe
//!    because addresses are content-derived. The promote rename may
//!    therefore overwrite a twin, which is byte-identical by construction.
//! 2. staging under `<root>/tmp/` with an exclusive create,
//!    filename `<label>-<pid hex>-<16 random hex>.tmp`.
//! 3. fsync of the staged file, rename into the shard, then fsync of the
//!    shard directory — POSIX, and NTFS on Windows; elsewhere win32 reports
//!    the honest `dir_synced: false`.
//! 4. a promote failure sweeps the staging file and rethrows
//!
//! # Authority continuity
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
//! # Dedup integrity
//!
//! Dedup must not short-circuit on mere ADDRESS presence: corrupt bytes at
//! the target address would yield a successful deduped receipt pointing at
//! bad data. This publisher verifies BEFORE deduping, under the
//! ROLE-DERIVED protocol:
//!
//! 1. **stat** the existing object through authority
//!    ([`RootedDir::metadata`], no-follow);
//! 2. **size gate**: its length != `bytes.len()` — the expected size, which
//!    this call itself knows because it holds the payload — refuses typed
//!    `cas/corrupt-object` with detail `{hash, actual: "size-mismatch",
//!    quarantined: null}` (the reader's verdict shape);
//! 3. **bounded content comparison**: equal size compares EXACTLY `bytes.len()`
//!    bytes with the immutable input whose address was just computed (the
//!    budget IS the expected size — bounded by construction, constant scratch
//!    memory). Equality requires EOF too; a mismatch
//!    refuses typed `cas/corrupt-object` as today.
//!
//! A match returns `deduped = true`; the success surfaces (`deduped` receipt
//! shape, hash, size) are the contract's.
//!
//! # Corrupt-object repair (availability)
//!
//! Refusing `cas/corrupt-object` FOREVER meant one damaged blob permanently
//! blocked saving that content again, although the caller holds the very
//! bytes that hash to the address. So when a REGULAR FILE at the address
//! fails the size gate or the rehash above, [`Publisher::publish_bytes`]
//! now REPAIRS it, in this order:
//!
//! 1. witness the damaged inode (no-follow, handle HELD) and hash THOSE
//!    bytes — the name of the quarantine file derives from what is actually
//!    there, and a concurrent repair (bytes now correct) refuses
//!    `cas/address-unverified` rather than quarantining good bytes;
//! 2. MOVE it (never delete, never truncate) to
//!    `quarantine/<hash>.<first-8-hex-of-actual>.bin` with the same
//!    witnessed no-replace rename GC uses
//!    ([`RootedDir::stage_witnessed_removal`]): the rename re-checks that
//!    the name still denotes the inspected inode and fsyncs both
//!    directories, so the damaged bytes are durably filed BEFORE anything
//!    replaces them. A taken quarantine name gets a `.<n>` disambiguator —
//!    evidence is never overwritten;
//! 3. publish the verified bytes at the address through the NORMAL
//!    crash-safe path (stage → fsync → promote → verified visibility);
//! 4. report `repaired: Some({quarantined: "<relative path>"})` on the
//!    receipt.
//!
//! A failure before the quarantine rename leaves the damaged bytes at their
//! address. If staging fails after the rename, the filesystem restores the
//! witnessed file or reports the quarantine path for recovery.
//! If the republish fails AFTER the quarantine, the
//! damaged bytes are renamed BACK (`restore_staged_removal`) so the address
//! is never left empty by a failed call and the original refusal stands.
//! The one `quarantined: None` repair is the benign race where the damaged
//! entry vanished before we could file it (someone else quarantined or
//! removed it): nothing of value is lost by republishing into the empty
//! address. A hard kill BETWEEN steps 2 and 3 (pause seam
//! `cas:quarantined-before-republish`) leaves the address EMPTY, which is
//! the ordinary "object missing" state: readers/verify say missing (never
//! intact) and the next save republishes. Non-file occupants (directory,
//! symlink, special) and every mid-verification race
//! (`cas/address-unverified`, a rewrite caught by the fresh-witness leg)
//! still refuse — only plain wrong-content regular files are repairable.
//! READERS are unchanged: a corrupt object still refuses on read.
//!
//! # Dedup passes through the SAME receipt discipline as fresh publication
//!
//! A dedup that returned `deduped: true` from address-presence + content
//! verification alone, with NONE of the fresh-publication receipt guards,
//! would let a root renamed away and replaced mid-dedup certify hashes of a
//! DETACHED old root while the operator-visible store did not contain the
//! object, and a final-name replacement after the hash would certify stale
//! truth. Dedup is therefore guarded end to end, in this exact order:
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
//! 4. **compare THROUGH THE HELD HANDLE** with the just-hashed input, under
//!    `ByteBudget { role: "cas-object", bytes: expected_len }`; mismatch →
//!    corruption handling as before. Matching bytes are not hashed again;
//! 5. **FINAL ADDRESS WITNESS**: the name is re-derived through a FRESH
//!    authority walk (promote's directory-leg discipline) and must STILL
//!    resolve — no-follow reopen — to THE SAME inode that was just compared;
//!    any swap/replacement refuses typed `cas/address-unverified`. Its full
//!    content is compared AGAIN, including on platforms without file identity;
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
//! publication itself. The FILES 256
//! MiB per-file capture ceiling must not be imposed on every CAS object: custom lane manifests
//! may legally exceed it. The rehash bound is derived FROM THE CALL — the
//! expected size is `bytes.len()` — so any legitimately published object of
//! any size rehashes in O(size) streamed I/O with O(1) buffered memory,
//! and publication above the old cap stays IDEMPOTENT (first publish and
//! republish of identical bytes both succeed). (dedup rehash before
//! `deduped = true`) and (publish internally consistent entries:
//! size == length hashed, hash == bytes hashed) both hold at every size.
//!
//! # Fresh-publish receipt proof (`PublishOptions.expected_content`)
//!
//! checkpoint-fs's pinned `ContentExpectation
//! { sha256_hex, budget }` interface is supplied by [`Publisher::publish_bytes`]
//! on every fresh publish — `sha256_hex = sha256(bytes)` (the
//! content address) and `budget = ByteBudget { role: "cas-object", bytes:
//! bytes.len() }`, role-derived by construction (the budget is exactly the
//! payload size). The post-promote verification therefore stream-hashes the
//! published bytes through the no-follow handle before the receipt issues:
//! every object receipt certifies PROMOTED BYTES, not merely a name. The
//! record/manifest/store.json writers (`record.rs`, `manifest.rs`,
//! `init.rs`) carry their own `expected_content` — their hashes are known
//! pre-write.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use checkpoint_format::error::integrity_error;
use checkpoint_format::layout::{layout, StorePaths};
use checkpoint_format::{sha256_hex, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::{
    backend::file_identity, ByteBudget, ContentExpectation, EntryKind, HandleIdentity,
    PlatformRootedDir, PublishOptions, RootedDir, StagedRemoval,
};

use crate::rand::{default_source, try_staging_name, EntropySource};

/// The seam observer wired into every OBJECT publication: checkpoint-fs
/// announces the boundary; this side owns the policy — the crash
/// seam (`crate::seam`). Function item, so the `&dyn` coercion is `'static`.
fn seam_on_boundary(boundary: &str) {
    crate::seam::crash_point(boundary);
}

/// Test seam for the DEDUP RECEIPT GUARDS, mirroring the
/// [`crate::init::InitAuthorityProbe`]
/// convention: the hooks fire at the two points inside the dedup
/// verification window where a racing attacker could swap the store root or
/// the final address, and no boundary observer covers. Production passes
/// `()` — the no-op default.
pub trait DedupProbe: Send + Sync {
    /// Called after the existing object has been OPENED through the root
    /// authority, fstat-witnessed and its identity recorded, BEFORE the
    /// content leg compares the held handle. Fires with the hex address.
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
/// BYTES, not merely a name (checkpoint-fs interface:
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
/// `{hash, size, deduped}` plus the repair report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedReceipt {
    pub hash: ContentHash,
    pub size: u64,
    pub deduped: bool,
    /// `Some` only when a corrupt object at the address was moved aside and
    /// republished by THIS call (see the module doc); `None` for ordinary
    /// writes and dedups.
    pub repaired: Option<RepairedObject>,
}

/// The receipt's repair report: `{quarantined: "<relative path>" | null}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairedObject {
    /// Store-relative path of the damaged bytes under `quarantine/`, or
    /// `None` when the damaged entry had already vanished before it could be
    /// filed (nothing was lost by republishing).
    pub quarantined: Option<String>,
}

/// The outcome of filing a damaged object: where it went, and the token
/// that can put it back if the republish then fails.
#[derive(Default)]
struct Quarantined {
    path: Option<String>,
    undo: Option<(String, StagedRemoval)>,
}

/// What lives at an object address, as far as verification can tell.
enum AddressVerdict {
    /// Nothing there (ENOENT is an answer).
    Absent,
    /// A regular file whose bytes hash to the address, fully guarded.
    Verified,
    /// A regular file that fails the size gate (`actual` =
    /// `"size-mismatch"`) or the rehash (`actual` = what it hashes to).
    /// Repairable; every other bad occupant is an `Err`.
    Corrupt,
}

/// The write authority over one store layout: a rooted handle on the store
/// root plus the pinned paths. All publication flows through this type.
pub struct Publisher {
    paths: StorePaths,
    root: PlatformRootedDir,
    /// The entropy source minting staging-name suffixes.
    /// Production carries [`crate::rand::GetrandomSource`];
    /// tests inject a failing source to kill-test the typed refusal.
    entropy: Arc<dyn EntropySource>,
    /// The dedup-receipt-guard probe. Production carries the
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
    /// The store's write capabilities, read once from `store.json`.
    config: OnceLock<Result<checkpoint_format::StoreConfig, CheckpointError>>,
    /// The authority-bound reader (and with it the loaded pack set).
    reader: OnceLock<checkpoint_cas::BlobReader>,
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
    /// inode). On macOS the held root must be on APFS.
    pub fn open(root: &Path) -> Result<Publisher, CheckpointError> {
        Publisher::open_with_entropy_and_probe(root, default_source(), Arc::new(()))
    }

    /// Keep the same store authority as an already-held restore guard.
    pub fn from_authority(
        root: &Path,
        authority: &PlatformRootedDir,
    ) -> Result<Self, CheckpointError> {
        authority.assert_path_binding(root)?;
        #[cfg(target_os = "macos")]
        crate::init::require_apfs_store(authority)?;
        Ok(Self::from_rooted(
            root,
            authority.try_clone()?,
            default_source(),
            Arc::new(()),
            Arc::new(PlatformIdentity),
        ))
    }

    /// [`Publisher::open`] with an INJECTED ENTROPY SOURCE for staging-name
    /// minting — the test seam of the fail-closed entropy law. The public
    /// contract is identical; production uses [`Publisher::open`], which
    /// supplies the OS-entropy `GetrandomSource`.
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
        let rooted = RootedDir::open(root)?;
        #[cfg(target_os = "macos")]
        crate::init::require_apfs_store(&rooted)?;
        Ok(Self::from_rooted(
            root,
            rooted,
            entropy,
            dedup_probe,
            identity,
        ))
    }

    /// Bootstrap already admitted the held root or the parent it created it in.
    /// The caller verifies the reopened root's identity before publication.
    pub(crate) fn open_after_init_admission(root: &Path) -> Result<Self, CheckpointError> {
        Ok(Self::from_rooted(
            root,
            RootedDir::open(root)?,
            default_source(),
            Arc::new(()),
            Arc::new(PlatformIdentity),
        ))
    }

    fn from_rooted(
        root: &Path,
        rooted: PlatformRootedDir,
        entropy: Arc<dyn EntropySource>,
        dedup_probe: Arc<dyn DedupProbe>,
        identity: Arc<dyn IdentityPolicy>,
    ) -> Self {
        Publisher {
            paths: layout(root),
            root: rooted,
            entropy,
            dedup_probe,
            identity,
            config: OnceLock::new(),
            reader: OnceLock::new(),
        }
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

    /// A publisher without a readable config can only write loose objects
    /// and inline file lists. Higher-level callers check the config on open.
    fn store_config(&self) -> Result<&checkpoint_format::StoreConfig, &CheckpointError> {
        self.config
            .get_or_init(|| crate::upgrade::read_config(&self.paths.root, &self.root))
            .as_ref()
    }

    /// A protection run can publish files and register worktrees before it
    /// advances a head. Refuse those earlier writes on legacy stores too.
    pub fn require_protection(&self) -> Result<(), CheckpointError> {
        if self
            .store_config()
            .map_err(Clone::clone)?
            .allows_protection()
        {
            return Ok(());
        }
        Err(checkpoint_format::error::refusal(
            "protect/upgrade-required",
            "automatic saves need schema 3.0. Update all writers and run `ckpt upgrade`",
            JsonObject::new(),
        ))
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
    /// mismatch); compare THROUGH THE HELD HANDLE under the role-derived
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
    /// ROLE-DERIVED PROTOCOL (streaming, role-specific budgets): `hash` must
    /// have just been computed from `expected` (the prehashed batch entry point
    /// has that same existing contract). Compare those immutable bytes, not a
    /// cache. Their length is the budget, so idempotency holds at every size.
    fn verified_object_at_address(
        &self,
        hash: &ContentHash,
        expected: &[u8],
    ) -> Result<AddressVerdict, CheckpointError> {
        let expected_len = expected.len() as u64;
        // 1. PRE: the store path must still name the witnessed inode before
        // anything is read — a swapped root refuses typed here instead of
        // verifying a DETACHED tree.
        self.root.revalidate_binding()?;

        let rel = format!("objects/{}/{}", hash.shard(), hash.as_str());
        let Some(meta) = self.root.metadata(&rel)? else {
            return Ok(AddressVerdict::Absent);
        };
        // 2./3. NO-FOLLOW OPEN through the authority, held for the whole
        // verification. The lstat classification first keeps today's exact
        // refusal shape for a non-file occupant (`size-mismatch`, zero
        // bytes read).
        if meta.kind != EntryKind::File {
            // Directory/symlink/special occupant: never repaired.
            return Err(self.corrupt_object_error(hash, "size-mismatch"));
        }
        if meta.len != expected_len {
            return Ok(AddressVerdict::Corrupt);
        }
        let mut held = match self.root.open_regular_file(&rel)? {
            Some(file) => file,
            // Vanished between stat and open (C8/R3): treat as absent; the
            // caller proceeds to a fresh publish of the very bytes it holds.
            None => return Ok(AddressVerdict::Absent),
        };
        // fstat ON THE HELD HANDLE via file_identity: closes the
        // lstat→open window and records THE INODE whose bytes are about to
        // be compared — the identity the final-address witness compares
        // against.
        let stat = held
            .metadata()
            .map_err(|e| checkpoint_fs::error::io(e, "fstat", &rel))?;
        if !stat.is_file() {
            return Err(self.corrupt_object_error(hash, "size-mismatch"));
        }
        if stat.len() != expected_len {
            return Ok(AddressVerdict::Corrupt);
        }
        let verified_identity = self
            .identity
            .witness(&held)
            .map_err(|e| checkpoint_fs::error::io(e, "witness dedup identity", &rel))?;

        // Injection seam #1: the occupant is opened, witnessed, sized — an
        // writer may act before its bytes are compared.
        self.dedup_probe.on_object_opened(hash.as_str());

        // 4. Compare every byte THROUGH THE HELD HANDLE against the immutable
        // input whose digest the caller just computed. Exact equality proves
        // the same content without redundantly hashing matching bytes. The
        // budget remains exactly expected.len(), not a cached size or digest.
        if content::compare_held(&mut held, expected, &rel)?.is_some() {
            return Ok(AddressVerdict::Corrupt);
        }

        // Injection seam #2: content verified — an attacker may swap the
        // root or the final name before the witness legs run.
        self.dedup_probe.on_content_verified(hash.as_str());

        // 5. FINAL ADDRESS WITNESS: re-derive the name through a FRESH
        // authority walk (promote's directory-leg discipline) and confirm it
        // STILL resolves — no-follow reopen — to THE SAME inode just compared.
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
            verified_identity,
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
        // freshly reopened handle is compared AGAIN under the same exact-length
        // role budget and must equal the expected content bytes — on EVERY
        // platform, unconditionally. The identity comparison above remains
        // as an additional guard where available.
        let mut fresh = fresh;
        if let Some(witness_digest) = content::compare_held(&mut fresh, expected, &rel)? {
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
        Ok(AddressVerdict::Verified)
    }

    /// Move the damaged regular file at `rel` aside into `quarantine/` and
    /// hand back the undo token (see the module doc's repair protocol).
    /// `Quarantined::default()` means the damaged entry vanished first. The
    /// witnessed removal rolls back a failed quarantine or reports the staged
    /// path if rollback fails.
    fn quarantine_damaged(
        &self,
        hash: &ContentHash,
        rel: &str,
    ) -> Result<Quarantined, CheckpointError> {
        // Pin the occupant and hash ITS bytes: the quarantine name must
        // describe what is really there, and the rename below is bound to
        // this very inode.
        let Some(witness) = self.root.witness_regular_file(rel)? else {
            return Ok(Quarantined::default());
        };
        let mut reader = witness.reader()?;
        let actual = Self::stream_hash_held(
            &mut reader,
            ByteBudget {
                role: "cas-damaged-object",
                bytes: witness.len(),
            },
            rel,
        )?;
        drop(reader);
        if actual == hash.as_str() {
            // The address healed between verification and now (a concurrent
            // repair): these bytes are GOOD — never quarantine them.
            return Err(self.address_unverified_error(hash, "healed-concurrently"));
        }
        self.root.ensure_dir_all("quarantine")?;
        let stem = format!("{}.{}", hash.as_str(), &actual[..8]);
        let mut target = format!("quarantine/{stem}.bin");
        for n in 1..=64 {
            if self.root.metadata(&target)?.is_none() {
                break;
            }
            // The name is taken (the same damage filed before, or a
            // prefix collision): evidence is never overwritten.
            target = format!("quarantine/{stem}.{n}.bin");
        }
        match self.root.stage_witnessed_removal(rel, &target, &witness) {
            Ok(Some(staged)) => Ok(Quarantined {
                path: Some(target.clone()),
                undo: Some((target, staged)),
            }),
            Ok(None) => Ok(Quarantined::default()),
            Err(error) if error.code == "fs/file-identity-changed" => {
                Err(self.address_unverified_error(hash, "identity"))
            }
            Err(error) => Err(error),
        }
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
        use checkpoint_format::Sha256;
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
        let mut hasher = Sha256::new();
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
    /// free — after the stored bytes are
    /// verified against their address (see the module doc).
    pub fn publish_bytes(
        &self,
        label: &str,
        bytes: &[u8],
    ) -> Result<PublishedReceipt, CheckpointError> {
        // pathFor's regex gate over the address we just computed — always
        // true for sha256_hex output, kept because the gate owns the code.
        let hash = ContentHash::new(sha256_hex(bytes))?;
        self.publish_object(
            label,
            bytes,
            hash,
            #[cfg(target_os = "linux")]
            None,
        )
    }

    fn publish_object(
        &self,
        label: &str,
        bytes: &[u8],
        hash: ContentHash,
        #[cfg(target_os = "linux")] batch_staging: Option<
            &checkpoint_fs::rooted::PublicationStaging<'_, checkpoint_fs::PlatformDir>,
        >,
    ) -> Result<PublishedReceipt, CheckpointError> {
        let size = bytes.len() as u64;
        let shard_rel = format!("objects/{}", hash.shard());
        // Dedup verification is ROLE-DERIVED: the expected size is exactly
        // this call's payload length (see `verified_object_at_address`).
        let mut repaired = None;
        let mut undo: Option<(String, StagedRemoval)> = None;
        match self.verified_object_at_address(&hash, bytes)? {
            AddressVerdict::Verified => {
                // The occupant is not ours: whoever wrote it may have died
                // between its rename and the shard directory fsync, and the
                // caller is about to name it in something durable.
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                self.root.sync_directory(&shard_rel)?;
                #[cfg(target_os = "macos")]
                self.sync_reused_publication(&shard_rel)?;
                #[cfg(target_os = "linux")]
                if batch_staging.is_some() {
                    self.root.sync_directory(&shard_rel)?;
                } else {
                    self.sync_reused_publication(&shard_rel)?;
                }
                crate::seam::crash_point("save:dest-synced");
                #[cfg(target_os = "macos")]
                self.root.revalidate_binding()?;
                return Ok(PublishedReceipt {
                    hash,
                    size,
                    deduped: true,
                    repaired: None,
                });
            }
            AddressVerdict::Absent => {}
            AddressVerdict::Corrupt => {
                // REPAIR (module doc): we hold bytes that hash to this
                // address; file the damaged bytes, then republish below.
                let rel = format!("{shard_rel}/{}", hash.as_str());
                let moved = self.quarantine_damaged(&hash, &rel)?;
                repaired = Some(RepairedObject {
                    quarantined: moved.path,
                });
                undo = moved.undo;
                // Quarantined, not yet republished: a kill HERE leaves the
                // address empty ("object missing"), which the next save
                // simply republishes.
                crate::seam::pause_point("cas:quarantined-before-republish");
            }
        }

        // Stage in tmp/ THROUGH AUTHORITY, then promote into the shard with
        // a handle-relative rename + post-promote visibility verification.
        // Any failure sweeps the staging file through the pinned tmp handle
        // (StagedPublication's Drop) and propagates.
        let options = object_publish_options(hash.as_str(), size);
        let published = try_staging_name(self.entropy.as_ref(), label).and_then(|staging| {
            #[cfg(target_os = "linux")]
            if let Some(parent) = batch_staging {
                return parent
                    .stage_named(&staging, bytes, options)?
                    .promote_defer_source_sync(&shard_rel, hash.as_str(), options);
            }
            self.root
                .stage_named_publication("tmp", &staging, bytes, options)
                .and_then(|staged| staged.promote(&shard_rel, hash.as_str(), options))
        });
        if let Err(error) = published {
            // A failed republish must not leave the address emptied by us:
            // put the damaged bytes back (no-replace; if something now
            // occupies the address this refuses and changes nothing) and
            // let the original failure stand.
            if let Some((target, staged_removal)) = &undo {
                let rel = format!("{shard_rel}/{}", hash.as_str());
                let _ = self
                    .root
                    .restore_staged_removal(&rel, target, staged_removal);
            }
            return Err(error);
        }
        Ok(PublishedReceipt {
            hash,
            size,
            deduped: false,
            repaired,
        })
    }

    /// An earlier rename may be visible even though a directory barrier
    /// failed. Sync both rename parents and, on macOS, the destination
    /// ancestry before issuing a receipt for an existing publication.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn sync_reused_publication(&self, parent: &str) -> Result<(), CheckpointError> {
        self.root.sync_directory(parent)?;
        self.root.sync_directory_if_present("tmp")?;
        #[cfg(target_os = "macos")]
        {
            self.root.sync_ancestor_directories(parent)?;
            self.root.revalidate_binding()?;
        }
        Ok(())
    }
}

mod batch;
mod content;
mod packs;
mod repack;
mod revalidate;
pub use batch::PublishBatch;
#[cfg(test)]
pub(crate) use packs::{
    assert_unsynced_carries_cause, test_flush_failure, with_test_flush_outcome, FlushOutcome,
};
pub use packs::{
    plan_merge, plan_merge_within, MergeReport, PACK_MERGE_BYTES_PER_SAVE, PACK_MERGE_HARD_LIMIT,
};
pub(crate) use packs::{verify_existing_pack_file, Rewrite};
pub(crate) use repack::repack_inventory;
pub use repack::RepackReport;

#[cfg(test)]
#[path = "publish/tests.rs"]
mod tests;

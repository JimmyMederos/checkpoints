//! THE ONE CONSTRUCTIVE EFFECT-APPLICATION CORE (Gate 4, conductor
//! instruction): prove's scratch rehearsal and the live restore's write pass
//! publish bytes, links, and modes through THIS module — one implementation,
//! not a shared trait over two independent executors.
//!
//! # What lives here (and nowhere else)
//!
//! - the typed desired-effect model both paths speak:
//!   [`MaterializeEffect`] (`PublishFile` / `PublishLink` / `SetMode`);
//! - the validation pipeline in its binding order: hash-shape check →
//!   bounded blob read → size-cap check → **digest revalidation BEFORE
//!   publication** → staged atomic publication (mode fchmod'd onto the
//!   staging fd BEFORE the rename where modes are observable);
//! - the application primitives: `durable_write(_with_mode)` rename-over
//!   that never follows a final-component link, `create_symlink`
//!   (unlink-as-the-thing-it-is inside the fs layer), `chmod` (no-follow);
//! - typed per-effect outcomes ([`EngineOutcome`]) that each consumer maps
//!   onto its own reporting shapes;
//! - a process-global application counter ([`engine_effect_applications`])
//!   used ONLY as mechanical evidence that both consumers enter this exact
//!   symbol (integration-test proof, Gate 4 receipt).
//!
//! # What deliberately does NOT live here
//!
//! Deletion authority of any kind. [`CoreTarget`] wraps the rooted handle
//! privately and exposes only constructive primitives; there is no unlink,
//! remove, or traversal method reachable from this module, so neither the
//! scratch authority nor any future caller can hand the core a delete
//! capability. Sequencing (the scratch three-pass order vs the live
//! manifest-order contract) stays with the drivers: order IS per-path
//! contract ("preserve effect ordering"), determinism comes from the
//! planner's sorted plans on the scratch side and the frozen manifest order
//! on the live side, and stop-on-first-failure semantics differ by consumer
//! law. The engine guarantees ONE effect applies identically wherever it is
//! asked to.
//!
//! # Bounded reads and digest revalidation across trust levels
//!
//! The [`EffectSource::READS_CERTIFIED`] flag states whether the port itself
//! refuses oversized objects and never serves bytes failing re-hash. The
//! production CAS port sets it (`cas.read_bytes` enforces the 256 MiB read
//! cap and re-hashes before serving, `crates/checkpoint-cas/src/lib.rs`),
//! so no second hash pass runs in production and every refusal spelling is
//! byte-exact with today's behavior. For ports that do not certify (the
//! in-memory test maps), THE ENGINE performs the identical cap check and
//! re-hash itself before staging — one implementation, applied per trust
//! level, never a second executor.

use checkpoint_format::{error, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{PublishOptions, RootedDir, SymlinkOutcome, MODE_MASK};

/// Whether this platform observes POSIX modes (`files-lane.mjs:366`
/// `MODE_OBSERVABLE`). Consolidated here as THE single constant: the scratch
/// `MaterializeOptions::default()` and the restore write pass derive from
/// this instead of carrying two spellings.
pub const MODE_OBSERVABLE: bool = !cfg!(windows);

/// Default per-blob read cap, equal to `checkpoint_cas::MAX_READ_BYTES`
/// (256 MiB). Applied by the engine against NON-certifying sources; a
/// certified CAS source enforces the same cap itself.
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 256 * 1024 * 1024;

/// Read access to the bytes a content address names.
///
/// This is the ONE blob port both consumers share. Implementations are raw
/// maps (tests) or the CAS reader (`certified`, below).
pub trait BlobSource {
    fn read_blob(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError>;
    /// TRUE when this port refuses oversized objects and re-hashes before
    /// serving bytes (`cas.read_bytes` law). Certified sources let the
    /// engine skip duplicate cap/re-hash work without weakening either law.
    const READS_CERTIFIED: bool = false;
}

impl BlobSource for &checkpoint_cas::BlobReader {
    const READS_CERTIFIED: bool = true;
    fn read_blob(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        checkpoint_cas::BlobReader::read_bytes(self, hash)
    }
}

/// One constructive desired effect. The single description of what the
/// materializer should publish — conversions from BOTH planner vocabularies
/// ([`crate::plan::Effect`] and the restore manifest entries) target these
/// variants and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaterializeEffect {
    /// Write a file whose bytes live at `hash`. A missing/malformed claim is
    /// refused typed at application time (`cas/bad-hash`), never guessed at.
    PublishFile {
        path: String,
        hash: Option<String>,
        claimed_size: Option<u64>,
        claimed_mode: Option<u32>,
    },
    /// Create or replace a symlink storing `target` verbatim (A5: never
    /// resolved).
    PublishLink { path: String, target: String },
    /// Apply a masked mode to an existing path (mode repair / planned chmod).
    SetMode { path: String, mode: u32 },
}

impl MaterializeEffect {
    pub fn path(&self) -> &str {
        match self {
            Self::PublishFile { path, .. }
            | Self::PublishLink { path, .. }
            | Self::SetMode { path, .. } => path,
        }
    }

    /// Which fs primitive this effect drives, carried on failures so the
    /// LIVE driver can wrap its frozen refusal codes while the SCRATCH
    /// driver passes errors through verbatim — exactly as each does today.
    pub fn origin(&self) -> Origin {
        match self {
            Self::PublishFile { .. } => Origin::ContentWrite,
            Self::PublishLink { .. } => Origin::LinkCreate,
            Self::SetMode { .. } => Origin::ModeSet,
        }
    }
}

/// Which primitive a failure came from (error-code routing aid, see above).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Reading/validating bytes, or staging/publishing the file.
    BlobRead,
    ContentWrite,
    LinkCreate,
    ModeSet,
}

/// Knobs shared by both consumers.
#[derive(Debug, Clone, Copy)]
pub struct CoreOptions {
    pub max_blob_bytes: u64,
    pub mode_observable: bool,
}

impl Default for CoreOptions {
    fn default() -> Self {
        Self {
            max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
            mode_observable: MODE_OBSERVABLE,
        }
    }
}

/// The constructive-only capability the engine needs. Wraps the rooted
/// handle PRIVATELY: no caller can extract it, and the type exposes no
/// delete/removal primitive at all — deletion authority cannot reach the
/// core from either side (sealed capability, not a policy flag).
///
/// An optional `prefix` scopes every fs call beneath one subdirectory of the
/// handle WITHOUT re-opening anything by name (the scratch materializer's
/// single-handle containment law: effects land under `{scratch}/rel` through
/// the SAME witnessed parent handle). The live restore uses the unprefixed
/// form over its own project-root handle. The prefix never leaks into
/// outcomes or failures — those carry the plan's own relative paths.
pub struct CoreTarget<'a, D: DirHandle> {
    root: &'a RootedDir<D>,
    prefix: String,
}

impl<'a, D: DirHandle> CoreTarget<'a, D> {
    /// Effects apply against `root` itself (live tree).
    pub fn new(root: &'a RootedDir<D>) -> Self {
        Self {
            root,
            prefix: String::new(),
        }
    }

    /// Effects apply against `{prefix}/{path}` beneath the SAME handle
    /// (scratch discipline).
    pub fn scoped(root: &'a RootedDir<D>, prefix: &str) -> Self {
        Self {
            root,
            prefix: prefix.to_string(),
        }
    }

    fn full(&self, rel: &str) -> String {
        if self.prefix.is_empty() {
            rel.to_string()
        } else {
            format!("{}/{}", self.prefix, rel)
        }
    }
}

/// Typed outcome of one successful effect application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineOutcome {
    /// File published rename-over. `mode_applied` records the masked mode
    /// actually fchmod'd onto the staging file BEFORE the rename, or that no
    /// mode ran (no claim / modes unobservable) — what happened, not what
    /// was requested.
    PublishedFile {
        bytes: u64,
        sha256: String,
        expected_size: Option<u64>,
        expected_mode: Option<u32>,
        mode_applied: Option<u32>,
    },
    /// Link created/replaced; `outcome` is the fs layer's own account.
    LinkApplied {
        target: String,
        outcome: SymlinkOutcome,
    },
    /// Mode set (masked value actually applied).
    ModeApplied { masked_mode: u32 },
    /// Mode target absent at apply time (C8): reported, not failed — the
    /// question was asked after the file vanished; nothing was mutated.
    ModeAbsent { reason: &'static str },
}

/// A failed effect application. `origin` routes driver-side refusal wrapping
/// (`restore/write-failed` etc.) without the engine guessing codes.
#[derive(Debug)]
pub struct EngineFailure {
    pub path: String,
    pub origin: Origin,
    pub error: CheckpointError,
}

fn fail(path: &str, origin: Origin, error: CheckpointError) -> EngineFailure {
    EngineFailure {
        path: path.to_string(),
        origin,
        error,
    }
}

// ---------------------------------------------------------------------------
// Mechanical proof counter — same-symbol evidence, not behavior
// ---------------------------------------------------------------------------

use std::sync::atomic::{AtomicU64, Ordering};
static ENGINE_APPLICATIONS: AtomicU64 = AtomicU64::new(0);

/// Successful effect applications through [`apply_effect`] in this process.
/// Test-only mechanical evidence: a proof test asserts BOTH the prove
/// rehearsal and a live destructive restore advance THIS counter, i.e. both
/// enter the same compiled engine — a shared helper name could not do that.
#[doc(hidden)]
pub fn engine_effect_applications() -> u64 {
    ENGINE_APPLICATIONS.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// The engine
// ---------------------------------------------------------------------------

/// Apply one constructive effect through THE shared pipeline.
///
/// Validation order (binding): hash shape → bounded read → size cap →
/// digest revalidation BEFORE publication → stage (+fchmod where modes are
/// observable) → atomic rename-over. Every later effect sees none of this
/// if any step refuses.
pub fn apply_effect<D: DirHandle, S: BlobSource>(
    target: &CoreTarget<'_, D>,
    source: &S,
    options: &CoreOptions,
    effect: &MaterializeEffect,
) -> Result<EngineOutcome, EngineFailure> {
    let root = target.root;
    let full = |rel: &str| target.full(rel);
    match effect {
        MaterializeEffect::SetMode { path, mode } => {
            // PAUSE WINDOW: inputs validated/observed, no fs mutation yet.
            checkpoint_format::seam::pause_point("materialize:pre-mode-set");
            // No-follow end to end; the fs layer masks with MODE_MASK.
            // Ok(None) = absent at apply time (C8): reported, not failed.
            match root.chmod(&full(path), *mode) {
                Ok(Some(())) => {
                    ENGINE_APPLICATIONS.fetch_add(1, Ordering::SeqCst);
                    Ok(EngineOutcome::ModeApplied {
                        masked_mode: mode & MODE_MASK,
                    })
                }
                Ok(None) => {
                    ENGINE_APPLICATIONS.fetch_add(1, Ordering::SeqCst);
                    Ok(EngineOutcome::ModeAbsent {
                        reason: "absent at materialize time",
                    })
                }
                Err(error) => Err(fail(path, Origin::ModeSet, error)),
            }
        }
        MaterializeEffect::PublishLink {
            path,
            target: link_target,
        } => {
            // PAUSE WINDOW: observed, unmutated — hostile state planted
            // here meets create_symlink's own guard rails on release.
            checkpoint_format::seam::pause_point("materialize:pre-link-publish");
            // rm force + symlink(target, resolved) as ONE typed fs call: the
            // layer unlinks an existing file/link/special AS THE THING IT
            // IS, refuses a directory typed, stores the target verbatim,
            // never creates parents. An absent parent is a typed refusal —
            // the driver sequencing decides whether a parent effect creates
            // it first (scratch three-pass) or post-consent creation already
            // ran (live).
            match root.create_symlink(&full(path), link_target) {
                Ok(outcome) => {
                    ENGINE_APPLICATIONS.fetch_add(1, Ordering::SeqCst);
                    Ok(EngineOutcome::LinkApplied {
                        target: link_target.clone(),
                        outcome,
                    })
                }
                Err(error) => Err(fail(path, Origin::LinkCreate, error)),
            }
        }
        MaterializeEffect::PublishFile {
            path,
            hash,
            claimed_size,
            claimed_mode,
        } => {
            // A file effect without a well-formed hash can never be written;
            // the JS executor discovers the same when `cas.read` is handed
            // `undefined` (files-restore.mjs write pass). Exact spelling.
            let Some(hash) = hash else {
                return Err(fail(
                    path,
                    Origin::BlobRead,
                    error::refusal(
                        "cas/bad-hash",
                        "not a sha256 hex address: undefined",
                        JsonObject::from([("path", JsonValue::Str(path.clone()))]),
                    ),
                ));
            };
            let hash = ContentHash::new(hash).map_err(|mut e| {
                e.detail.set("path", JsonValue::Str(path.clone()));
                fail(path, Origin::BlobRead, e)
            })?;

            let bytes = source
                .read_blob(&hash)
                .map_err(|e| fail(path, Origin::BlobRead, e))?;
            // Bound check for non-certifying ports (certified CAS sources
            // enforce the same ceiling inside their own read; see module
            // docs — one law, applied at the trust boundary of the port).
            if !S::READS_CERTIFIED && bytes.len() as u64 > options.max_blob_bytes {
                return Err(fail(
                    path,
                    Origin::BlobRead,
                    error::refusal(
                        "reconcile/blob-too-large",
                        "blob exceeds the materialization read cap",
                        JsonObject::from([
                            ("hash", JsonValue::Str(hash.as_str().to_string())),
                            ("size", JsonValue::Int(bytes.len() as i64)),
                            ("limit", JsonValue::Int(options.max_blob_bytes as i64)),
                        ]),
                    ),
                ));
            }
            // Never-serve-corrupt, applied AT THE ENGINE BOUNDARY for
            // non-certifying ports: re-hash the bytes and refuse before a
            // single byte is staged.
            if !S::READS_CERTIFIED {
                let actual = checkpoint_format::sha256_hex(&bytes);
                if actual != hash.as_str() {
                    return Err(fail(
                        path,
                        Origin::BlobRead,
                        error::integrity_error(
                            "cas/corrupt-object",
                            "object bytes do not hash to their content address",
                            JsonObject::from([
                                ("hash", JsonValue::Str(hash.as_str().to_string())),
                                ("actual", JsonValue::Str(actual)),
                                ("quarantined", JsonValue::Null),
                            ]),
                        ),
                    ));
                }
            }

            // A FRESH FILE IS BORN WITH THE UMASK'S MODE, NOT THE
            // CHECKPOINT'S: when the manifest claims a mode and this platform
            // observes modes, the write is not finished until the file carries
            // the claim — fchmod'd onto the STAGING fd BEFORE the publish
            // rename (no post-rename chmod window), skipped entirely where
            // modes are unobservable. Outcomes report what happened.
            // PAUSE WINDOW: bytes bounded-validated AND re-hashed against
            // their address, destination untouched — the classic
            // observation-to-effect window a hostile actor gets.
            checkpoint_format::seam::pause_point("materialize:before-file-publish");
            let published = match (claimed_mode, options.mode_observable) {
                (Some(mode), true) => {
                    root.durable_write_with_mode(
                        &full(path),
                        &bytes,
                        *mode,
                        PublishOptions::ATOMIC_ONLY,
                    )
                    .map_err(|e| fail(path, Origin::ContentWrite, e))?;
                    Some(mode & MODE_MASK)
                }
                _ => {
                    root.durable_write(&full(path), &bytes, PublishOptions::ATOMIC_ONLY)
                        .map_err(|e| fail(path, Origin::ContentWrite, e))?;
                    None
                }
            };
            ENGINE_APPLICATIONS.fetch_add(1, Ordering::SeqCst);
            Ok(EngineOutcome::PublishedFile {
                bytes: bytes.len() as u64,
                sha256: hash.as_str().to_string(),
                expected_size: *claimed_size,
                expected_mode: *claimed_mode,
                mode_applied: published,
            })
        }
    }
}

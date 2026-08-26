//! THE ONE CONSTRUCTIVE EFFECT-APPLICATION CORE (Gate 4, conductor
//! instruction): prove's scratch rehearsal and the live restore's write pass
//! publish bytes, links, and modes through THIS module — one implementation,
//! not a shared trait over two independent executors.
//!
//! # Authority wall (Gate-4 review round 5, F1): sealed effect sites
//!
//! This engine is NOT publicly callable against an arbitrary rooted handle —
//! private fields do not seal public constructors, so there are none. The
//! ONLY way to apply an effect is [`apply_site_effect`], and it accepts only
//! types implementing [`EffectSite`] — a trait sealed by
//! `__conductor_seal::EffectHostSeal`, implemented for exactly two owners:
//!
//! - [`crate::ScratchMaterializeAuthority`] (this crate): the
//!   witnessed-empty scratch adapter, minted by acquisition itself;
//! - checkpoint-restore's `LiveTreeAuthority::effects()` view: the live
//!   adapter exists ONLY as a borrow of an owned write-authority token, and
//!   that token mints itself solely through `from_rooted`'s device/inode
//!   (Windows: volume/file-index) identity proof. Read-only APIs can never
//!   construct one (GATE4-INTERFACES pin 7).
//!
//! No caller can therefore publish a file, link, or mode without holding an
//! authority whose acquisition law (witnessed emptiness / identity proof)
//! already ran. Consent, rescue, and intent remain the live CALLER's duty —
//! the wall this module enforces is that the ENGINE side has no unattested
//! door at all.
//!
//! # What lives here (and nowhere else)
//!
//! - the typed desired-effect model both paths speak: [`MaterializeEffect`];
//! - the validation pipeline in its binding order: hash-shape check →
//!   bounded blob read → size-cap check → **digest revalidation BEFORE
//!   publication** → staged atomic publication (mode fchmod'd onto the
//!   staging fd BEFORE the rename where modes are observable);
//! - the application primitives via the site's rooted handle:
//!   `durable_write(_with_mode)` rename-over that never follows a final-
//!   component link, `create_symlink` (unlink-as-the-thing-it-is), `chmod`;
//! - typed per-effect outcomes ([`EngineOutcome`]) each consumer maps onto
//!   its own reporting shapes;
//! - the process-global application counter ([`engine_effect_applications`])
//!   used ONLY as mechanical same-symbol evidence in the shared-core proof.
//!
//! # Bounded reads and digest revalidation — UNCONDITIONAL (review F2)
//!
//! EVERY byte publication is capped AND re-hashed HERE, before staging — no
//! implementor of [`BlobSource`] can vouch its way past validation (a
//! former certification constant was forgeable by any trait impl and is
//! GONE). A port may additionally verify internally (the CAS read does),
//! which costs a second hash pass on the live path; correctness outranks
//! that micro-cost, and refusals stay byte-exact from whichever layer sees
//! the fault first.

use checkpoint_format::{error, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{PublishOptions, RootedDir, SymlinkOutcome, MODE_MASK};

/// Whether this platform observes POSIX modes (`files-lane.mjs:366`
/// `MODE_OBSERVABLE`). THE single consolidated constant: scratch defaults
/// and the live write pass derive from this definition.
pub const MODE_OBSERVABLE: bool = !cfg!(windows);

/// Default per-blob read cap, equal to `checkpoint_cas::MAX_READ_BYTES`
/// (256 MiB). Enforced by the engine unconditionally.
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 256 * 1024 * 1024;

/// Read access to the bytes a content address names. Deliberately a PLAIN
/// data port (review F2): implementations carry NO trust flags — every
/// consumer of their bytes goes through the engine's own cap + re-hash.
pub trait BlobSource {
    fn read_blob(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError>;
}

impl BlobSource for &checkpoint_cas::BlobReader {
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

    /// Which primitive a failure came from (error-code routing aid): the
    /// LIVE driver wraps `restore/*` codes by origin while the SCRATCH
    /// driver passes errors through verbatim — exactly as each does today.
    pub fn origin(&self) -> Origin {
        match self {
            Self::PublishFile { .. } => Origin::ContentWrite,
            Self::PublishLink { .. } => Origin::LinkCreate,
            Self::SetMode { .. } => Origin::ModeSet,
        }
    }
}

/// Which stage produced a failure (driver-side wrapping aid).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Reading/validating bytes.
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

// ---------------------------------------------------------------------------
// The sealed effect-site wall (review F1)
// ---------------------------------------------------------------------------

/// CONDUCTOR-OWNED SEAL. Doc-hidden BY DESIGN but left nameable so the two
/// sanctioned crates compile against it; implementing this outside the
/// conductor-owned pair is treated as a conductor-level API breakage, not a
/// supported extension point. Nothing else implements it anywhere in the
/// workspace (enforced by review).
#[doc(hidden)]
pub mod __conductor_seal {
    pub trait EffectHostSeal {}
}

/// A place effects may land. Implemented ONLY by the two authorities named
/// in the module docs; the engine reads the rooted handle and prefix FROM
/// the site, so no public constructor of any raw handle-view exists.
///
/// ENFORCEMENT MODEL, stated honestly (verification round 5): Rust cannot
/// express exclusive cross-crate implementorship of a public trait; the seal
/// here is review-enforced — grep law says exactly two implementors exist,
/// and adding a third is conductor-level API breakage requiring an owner
/// decision. The engine side carries no unattested door regardless.
pub trait EffectSite<D: DirHandle>: __conductor_seal::EffectHostSeal {
    /// The handle effects execute through. ENGINE-INTERNAL DOOR: exists so
    /// the engine can reach the primitives; hosts and their callers must
    /// never route observation or DELETION through this view — deletion
    /// authority stays exclusively behind checkpoint-restore's own modules.
    fn site_root(&self) -> &RootedDir<D>;
    /// Subdirectory prefix inside that handle (scratch discipline scopes
    /// beneath its own name through the SAME witnessed parent handle; the
    /// live site uses the unprefixed root).
    fn site_prefix(&self) -> String;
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

/// Successful effect applications through [`apply_site_effect`] in this
/// process. Test-only mechanical evidence: a proof test asserts BOTH the
/// prove rehearsal and a live destructive restore advance THIS counter, i.e.
/// both enter the same compiled engine.
#[doc(hidden)]
pub fn engine_effect_applications() -> u64 {
    ENGINE_APPLICATIONS.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// The engine — ONE door, validated sites only
// ---------------------------------------------------------------------------

/// Apply one constructive effect through THE shared pipeline at the given
/// SEALED site. See module docs: this is the only application entry.
///
/// Validation order (binding): hash shape → bounded read → size cap →
/// digest revalidation BEFORE publication → stage (+fchmod where modes are
/// observable) → atomic rename-over. Every later step sees nothing if any
/// earlier one refuses.
pub fn apply_site_effect<D: DirHandle, S: ?Sized + BlobSource>(
    site: &impl EffectSite<D>,
    source: &S,
    options: &CoreOptions,
    effect: &MaterializeEffect,
) -> Result<EngineOutcome, EngineFailure> {
    let root = site.site_root();
    let full = |rel: &str| -> String {
        let prefix = site.site_prefix();
        if prefix.is_empty() {
            rel.to_string()
        } else {
            format!("{prefix}/{rel}")
        }
    };
    match effect {
        MaterializeEffect::SetMode { path, mode } => {
            // PAUSE WINDOW (Finding 3): inputs observed, no fs mutation yet.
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
            // PAUSE WINDOW: observed, unmutated — hostile state planted here
            // meets create_symlink's own guard rails on release.
            checkpoint_format::seam::pause_point("materialize:pre-link-publish");
            // rm force + symlink(target, resolved) as ONE typed fs call: the
            // layer unlinks an existing file/link/special AS THE THING IT IS,
            // refuses a directory typed, stores the target verbatim, never
            // creates parents. Driver sequencing decides whether a parent
            // effect creates it first (scratch three-pass) or post-consent
            // creation already ran (live).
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
            // `undefined`. Exact frozen spelling.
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
            // SIZE CAP — UNCONDITIONAL (review F2): no source can vouch past
            // the materialization read ceiling.
            if bytes.len() as u64 > options.max_blob_bytes {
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
            // DIGEST REVALIDATION BEFORE PUBLICATION — UNCONDITIONAL (review
            // F2): re-hash the bytes against their content address and refuse
            // before a single byte is staged, no matter how trustworthy the
            // port claims to be.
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

            // PAUSE WINDOW: bytes bounded-validated AND re-hashed, destination
            // untouched — the classic observation-to-effect window.
            checkpoint_format::seam::pause_point("materialize:before-file-publish");
            // A FRESH FILE IS BORN WITH THE UMASK'S MODE, NOT THE CHECKPOINT'S:
            // when the manifest claims a mode and this platform observes
            // modes, the mode is fchmod'd onto the STAGING fd BEFORE the
            // publish rename (no post-rename chmod window), skipped entirely
            // where modes are unobservable. Outcomes report what happened.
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

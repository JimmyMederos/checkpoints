//! Phase 5 — the WRITE PASS: resolve-before-touch, links written as links,
//! content through staged-write + rename, modes never silently collapsed.
//!
//! THE ONE EFFECT ENGINE (Gate 4): the constructive applications below —
//! link creation/replacement, content publication (bounded read → digest
//! revalidation → staged atomic rename-over with pre-rename fchmod), and
//! mode repairs — go through `checkpoint_reconcile::engine::apply_effect`,
//! live site minted by this run's authority — the EXACT implementation
//! prove's scratch rehearsal runs. Everything else
//! here is live-only policy per the shared-core responsibility map
//! (rust-campaign/G4-SHARED-CORE-RESPONSIBILITY-MAP.md): containment
//! resolution before each write, verify-first measurement, mode-verdict
//! classification, refusal-code wrapping by failure origin, and the crash
//! seam at its frozen position after each publishing effect.

use checkpoint_cas::BlobReader;
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, ContentHash, JsonObject};
use checkpoint_reconcile::{
    apply_site_effect, BlobSource as EngineBlobSource, CoreOptions, MaterializeEffect,
};

use super::{crash_point, refuse, Site};
use crate::announce::ManifestEntry;
use crate::describe::{measure_content, RestoreIntent, RestorePhase};

// THE ONE CONSOLIDATED CONSTANT (engine.rs:53-56): the live pass derives
// its mode observability from the same definition prove's engine uses — no
// second cfg spelling left anywhere on the constructive path.
use checkpoint_reconcile::MODE_OBSERVABLE;

/// The blob port for effects that provably never read bytes (link
/// publishes, mode sets). A file effect can NEVER reach this port: the
/// `restore/no-blobs` refusal fires first on the file path, preserving the
/// frozen position of that check. If a future bug routed a file here, the
/// typed refusal below fails loudly instead of inventing bytes.
struct NoBlobsAtThisSite;

impl EngineBlobSource for &NoBlobsAtThisSite {
    fn read_blob(&self, _hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        Err(refusal(
            "restore/no-blobs",
            "restoring content needs a blob store",
            JsonObject::new(),
        ))
    }
}

/// THE CAS PORT (review F2: no certification flags exist — the engine
/// validates EVERY publication unconditionally; this port's own internal
/// re-hash simply makes the engine's second pass a cheap no-op in practice
/// while keeping cas/* refusal spellings byte-exact on its failures).
struct CasBlobs<'a>(&'a BlobReader);

impl EngineBlobSource for &CasBlobs<'_> {
    fn read_blob(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        self.0.read_bytes(hash)
    }
}

/// The write pass's five outcome buckets.
pub(crate) struct WritePassOutcome {
    pub(crate) written: Vec<String>,
    pub(crate) verified: Vec<String>,
    pub(crate) mode_repaired: Vec<String>,
    /// THREE MODE NUMBERS, NOT ONE (frozen executor): a path the platform
    /// could not ask about is NEVER reported as verified.
    pub(crate) mode_unclaimed: Vec<String>,
    pub(crate) mode_unenforceable: Vec<String>,
}

pub(crate) fn phase_write_pass(
    site: &Site<'_>,
    intent: &mut RestoreIntent,
    blobs: Option<&BlobReader>,
) -> Result<WritePassOutcome, CheckpointError> {
    // ---- 3. WRITE PASS
    site.authority.revalidate_binding().map_err(|e| {
        refuse(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    intent.phase = RestorePhase::Writing;
    crate::describe::record_intent(site.control_dir, intent)?;
    crash_point("restore:deletes-done-writes-pending");

    let mut written = Vec::new();
    let mut verified = Vec::new();
    let mut mode_repaired = Vec::new();
    let mut mode_unclaimed = Vec::new();
    let mut mode_unenforceable = Vec::new();

    // THE SEALED LIVE SITE: minted by the authority itself — the effects
    // adapter exists only as a view of the token whose acquisition already
    // proved root identity. No bare handle can reach the engine.
    let live_effects = site.authority.effects();
    let engine_options = CoreOptions {
        max_blob_bytes: checkpoint_reconcile::DEFAULT_MAX_BLOB_BYTES,
        mode_observable: MODE_OBSERVABLE,
    };
    for entry in &site.plan.entries {
        let rel = entry.path();
        if site.plan.inert_by_boundary.iter().any(|(p, _)| p == rel)
            || site
                .plan
                .protected_by_boundary
                .iter()
                .any(|(p, _)| p == rel)
        {
            continue;
        }
        // The FILESYSTEM'S OWN ANSWER, one write away from the syscall.
        match crate::write::resolve_for_write(
            site.authority,
            rel,
            site.plan.store_root_real.as_deref(),
            &site.plan.floor_paths,
        )
        .map_err(|e| {
            refusal(
                "restore/write-resolve-failed",
                e.to_string(),
                JsonObject::new(),
            )
        })? {
            crate::write::WriteResolution::Escaped { .. } => {
                return Err(refuse(
                    "restore/write-link-escape",
                    format!("refusing to write {rel}: it resolves outside the restore root"),
                    JsonObject::new(),
                ))
            }
            crate::write::WriteResolution::Protected { boundary, .. } => {
                return Err(refuse(
                    "restore/write-boundary-escape",
                    format!(
                    "refusing to write {rel}: it resolves inside a protected boundary ({boundary})"
                ),
                    JsonObject::new(),
                ))
            }
            crate::write::WriteResolution::Refused { error } => return Err(error),
            other => {
                let _ = other; // Ok / NeedsCreate (post-consent creation already ran)
            }
        }

        if let ManifestEntry::Link { target, .. } = entry {
            // THE ENGINE: create_symlink unlinks-for-replace AS THE THING IT
            // IS; a DIRECTORY in the way is a typed refusal, never a removal.
            match apply_site_effect(
                &live_effects,
                &&NoBlobsAtThisSite,
                &engine_options,
                &MaterializeEffect::PublishLink {
                    path: rel.to_string(),
                    target: target.clone(),
                },
            ) {
                Ok(_) => {}
                Err(failure) => {
                    return Err(match failure.origin {
                        checkpoint_reconcile::EffectOrigin::LinkCreate => refusal(
                            "restore/link-unwritable",
                            failure.error.to_string(),
                            JsonObject::new(),
                        ),
                        _ => failure.error,
                    })
                }
            }
            written.push(rel.to_string());
            crash_point("restore:mid-write");
            continue;
        }

        let ManifestEntry::File {
            digest, size, mode, ..
        } = entry
        else {
            // A manifest LINK was rewritten as a link above and never
            // reaches here (typed, not unreachable!).
            continue;
        };
        let digest_size_mode = (digest, *size, *mode);

        // INDEPENDENT of any plan: verify by digest at this site too.
        if let Ok(matches) = measure_content(site.rooted, rel, digest_size_mode.0) {
            if matches {
                // THE BYTES AGREE AND THE FILE MAY STILL BE WRONG (mode).
                let meta = site.rooted.metadata(rel).map_err(|e| {
                    refusal(
                        "restore/mode-observe-failed",
                        e.to_string(),
                        JsonObject::new(),
                    )
                })?;
                // THREE MODE NUMBERS, NOT ONE: repaired / never-recorded /
                // platform-cannot-ask. Unenforceable must NEVER read as
                // verified — the question was not answered either way.
                match mode_verdict(digest_size_mode.2, meta) {
                    ModeVerdict::Differs => {
                        // THE ENGINE carries the repair too (same chmod law
                        // scratch uses); an absent target lands in the same
                        // repaired bucket as today's silent Ok(None).
                        match apply_site_effect(
                            &live_effects,
                            &&NoBlobsAtThisSite,
                            &engine_options,
                            &MaterializeEffect::SetMode {
                                path: rel.to_string(),
                                mode: digest_size_mode.2.unwrap_or(0o644),
                            },
                        ) {
                            Ok(_) => mode_repaired.push(rel.to_string()),
                            Err(failure) => {
                                return Err(refuse(
                                    "restore/chmod-failed",
                                    failure.error.to_string(),
                                    JsonObject::new(),
                                ))
                            }
                        }
                    }
                    ModeVerdict::NoClaim => mode_unclaimed.push(rel.to_string()),
                    ModeVerdict::Unenforceable => mode_unenforceable.push(rel.to_string()),
                    ModeVerdict::Match => {}
                }
                verified.push(rel.to_string());
                continue;
            }
        }

        let Some(blob_reader) = blobs else {
            return Err(refuse(
                "restore/no-blobs",
                "restoring content needs a blob store",
                JsonObject::new(),
            ));
        };
        // THE ENGINE publishes: bounded validated read (CAS-certified port),
        // staged-write + rename THROUGH AUTHORITY that never follows a final-
        // component link; a directory in the way is a typed refusal.
        let effect = MaterializeEffect::PublishFile {
            path: rel.to_string(),
            hash: Some(digest_size_mode.0.clone()),
            claimed_size: Some(digest_size_mode.1),
            claimed_mode: digest_size_mode.2,
        };
        match apply_site_effect(
            &live_effects,
            &&CasBlobs(blob_reader),
            &engine_options,
            &effect,
        ) {
            Ok(_) => {}
            Err(failure) => {
                return Err(match failure.origin {
                    // Blob-read refusals propagate verbatim (cas/* codes).
                    checkpoint_reconcile::EffectOrigin::BlobRead => failure.error,
                    _ => refusal(
                        "restore/write-failed",
                        failure.error.to_string(),
                        JsonObject::new(),
                    ),
                });
            }
        }
        written.push(rel.to_string());
        crash_point("restore:mid-write");
    }
    Ok(WritePassOutcome {
        written,
        verified,
        mode_repaired,
        mode_unclaimed,
        mode_unenforceable,
    })
}

enum ModeVerdict {
    Match,
    Differs,
    NoClaim,
    Unenforceable,
}

/// `modeVerdict` (files-lane.mjs:388): three meanings, never collapsed —
/// repaired / never-recorded / platform-cannot-ask.
fn mode_verdict(
    entry_mode: Option<u32>,
    meta: Option<checkpoint_fs::backend::EntryMeta>,
) -> ModeVerdict {
    if !MODE_OBSERVABLE {
        return ModeVerdict::Unenforceable;
    }
    if entry_mode.is_none() {
        return ModeVerdict::NoClaim;
    }
    match meta {
        Some(meta) => {
            // EntryMeta carries mode as Option<u32> (None on platforms or
            // filesystems that cannot observe it).
            let observed = meta.mode.unwrap_or(0);
            let claimed = entry_mode.unwrap_or(0);
            if (observed & 0o7777) == (claimed & 0o7777) {
                ModeVerdict::Match
            } else {
                ModeVerdict::Differs
            }
        }
        // Cannot observe the mode here: the question was not answered
        // either way — never folded into Match or Differs.
        None => ModeVerdict::Unenforceable,
    }
}

//! Phase 5 — the WRITE PASS: resolve-before-touch, links written as links,
//! content through staged-write + rename, modes never silently collapsed.

use checkpoint_cas::BlobReader;
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject};

use super::{crash_point, refuse, Site};
use crate::announce::ManifestEntry;
use crate::describe::{measure_content, RestoreIntent, RestorePhase};

#[cfg(unix)]
const MODE_OBSERVABLE: bool = true;
#[cfg(not(unix))]
const MODE_OBSERVABLE: bool = false;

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
            // create_symlink unlinks-for-replace AS THE THING IT IS; a
            // DIRECTORY in the way is a typed refusal, never a removal.
            site.rooted.create_symlink(rel, target).map_err(|e| {
                refusal("restore/link-unwritable", e.to_string(), JsonObject::new())
            })?;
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
                        site.rooted
                            .chmod(rel, digest_size_mode.2.unwrap_or(0o644))
                            .map_err(|e| {
                                refusal("restore/chmod-failed", e.to_string(), JsonObject::new())
                            })?;
                        mode_repaired.push(rel.to_string());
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
        let hash = checkpoint_format::ContentHash::new(digest_size_mode.0.clone())?;
        let bytes = blob_reader.read_bytes(&hash)?;
        // Staged-write + rename THROUGH AUTHORITY: never follows a final-
        // component link; a directory in the way is a typed refusal.
        let write = match digest_size_mode.2 {
            // A FRESH FILE IS BORN WITH THE UMASK'S MODE, NOT THE
            // CHECKPOINT'S — fchmod on the STAGING fd before the rename.
            Some(mode) if MODE_OBSERVABLE => site.rooted.durable_write_with_mode(
                rel,
                &bytes,
                mode,
                checkpoint_fs::PublishOptions::ATOMIC_ONLY,
            ),
            _ => site
                .rooted
                .durable_write(rel, &bytes, checkpoint_fs::PublishOptions::ATOMIC_ONLY),
        };
        write.map_err(|e| refusal("restore/write-failed", e.to_string(), JsonObject::new()))?;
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

//! ADMISSION (phases 1, 1d): who may run a destructive restore, and on
//! what authority. Every run is FRESH: it measures, is judged against its own
//! confirmation receipt, and takes its own rescue. An interrupted record is
//! never resumed: the old resume carried the old rescue forward and deleted
//! or replaced files edited since the crash with nothing holding them
//! (docs/HAZARDS.md H133). `--continue` / `--abort` supersede the record
//! with a fresh run instead.

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use super::refuse;
use super::{ConsentToken, RestorePlan};
use crate::describe::{RestoreInspection, RestoreIntent};
use crate::LiveTreeAuthority;
use std::path::Path;

impl RestorePlan {
    /// [`Self::consequence_digest`] that also binds the byte-identical files
    /// whose mode the write pass repairs, so a mode changed between consent
    /// and execution stales the token. With no repairs it is the same digest.
    pub(crate) fn consequence_digest_measured(
        announcement: &crate::announce::Announcement,
        assessment: &crate::announce::Assessment,
        mode_repairs: &[String],
    ) -> Result<String, CheckpointError> {
        let digest = Self::consequence_digest(announcement, assessment)?;
        if mode_repairs.is_empty() {
            return Ok(digest);
        }
        let mut repairs: Vec<&str> = mode_repairs.iter().map(String::as_str).collect();
        repairs.sort_unstable();
        Ok(checkpoint_format::sha256_hex(
            &checkpoint_format::canonical_bytes(&JsonValue::Object(JsonObject::from([
                ("consequence", JsonValue::from(digest)),
                (
                    "mode_repairs",
                    JsonValue::Array(repairs.into_iter().map(JsonValue::from).collect()),
                ),
            ])))?,
        ))
    }
}

/// A fresh run whose confirmation receipt has been judged against THIS
/// announcement and assessment. `token` is present by construction —
/// verification refuses a receipt-less fresh run itself — so no phase
/// below ever re-checks for it (and no `Option` survives).
pub(crate) struct VerifiedFresh<'a> {
    pub(crate) token: &'a ConsentToken,
}

/// The rescue identity a successful phase-2 capture hands to the durable
/// intent: the reference, plus its discoverable head.
pub(crate) struct WitnessedRescue {
    pub(crate) ref_: String,
    pub(crate) head: Option<String>,
    pub(crate) id: Option<String>,
    /// What the rescue holds. Always known: every run takes its own rescue,
    /// so every delete and replace is checked against it (H74, H133).
    pub(crate) digests: crate::RescueDigests,
    /// On-disk leaves off APFS that the rescue was asked to capture on a
    /// case-insensitive destination (on APFS, `site.apfs` holds them; H179).
    pub(crate) extra_required_paths: Vec<String>,
    /// Off APFS, each writable entry reached through a folding directory
    /// paired with the on-disk spelling it met before the rescue, asked
    /// again before the intent is recorded.
    pub(crate) rescue_bindings: Vec<(String, String)>,
    /// Pre-existing files and symlinks off APFS that this run will delete or
    /// replace. Verified against the rescue before writing `restore-intent.json`.
    pub(crate) coverage_paths: Vec<String>,
}

/// The receipt refusal, shared by the two typed doors that can observe a
/// receipt-less fresh run (verification and minting) — never `expect!` in
/// a safety path.
pub(crate) fn no_confirmation_error() -> CheckpointError {
    refuse(
        "restore/no-confirmation",
        "a destructive restore needs a ConsentToken minted by confirm_plan against this exact observed consequence",
        JsonObject::new(),
    )
}

/// The refusal a fresh restore (or a dry run of one) meets when the control
/// directory holds a record that blocks it, or `None` when nothing blocks.
/// The same text is what `ckpt save` refuses with.
pub(crate) fn blocked_by_record(
    existing: &RestoreInspection,
    control_dir: &Path,
) -> Option<CheckpointError> {
    match existing {
        RestoreInspection::Incomplete(prior) => {
            let advice = crate::describe::interrupted_restore_advice(prior, control_dir);
            Some(refuse(
                "restore/incomplete-restore-present",
                advice.what,
                JsonObject::from([
                    ("recover", JsonValue::from(advice.recover)),
                    (
                        "root",
                        crate::restore_command::recorded_root_for_advice(&prior.root)
                            .map_or(JsonValue::Null, JsonValue::from),
                    ),
                    ("phase", JsonValue::from(prior.phase.as_str())),
                    ("rescue_ref", JsonValue::from(prior.rescue_ref.as_str())),
                    (
                        "rescue_head",
                        prior
                            .rescue_head
                            .as_deref()
                            .map_or(JsonValue::Null, JsonValue::from),
                    ),
                ]),
            ))
        }
        RestoreInspection::Unreadable { reason } => {
            let advice = crate::describe::unreadable_intent_advice(reason, control_dir);
            Some(refuse(
                "restore/intent-unreadable",
                advice.what,
                JsonObject::from([("recover", JsonValue::from(advice.recover))]),
            ))
        }
        RestoreInspection::None | RestoreInspection::Complete(_) => None,
    }
}

/// The record on disk must be, byte for byte in meaning, the one the caller
/// read and showed the person. Compared whole (`RestoreIntent: PartialEq`), so
/// a record another process rewrote in between is not "the same restore".
pub(crate) fn check_supersede(
    existing: &RestoreInspection,
    expected: &RestoreIntent,
) -> Result<(), CheckpointError> {
    match existing {
        RestoreInspection::Incomplete(now) if **now == *expected => Ok(()),
        _ => Err(refuse(
            "restore/record-changed",
            "the interrupted-restore record is no longer the one this command read (another \
             ckpt process finished, replaced or removed it); nothing was changed. Run the \
             command again to read the record as it is now",
            JsonObject::new(),
        )),
    }
}

/// Phase 1 — classification. A clean (or absent, or complete) record admits
/// a fresh run, whose consent is judged after measurement by
/// [`verify_consent`]; an interrupted or unreadable one blocks it, unless
/// the run supersedes that exact record (`--continue` / `--abort`).
pub(crate) fn admit(
    existing: &RestoreInspection,
    supersede: Option<&RestoreIntent>,
    control_dir: &Path,
) -> Result<(), CheckpointError> {
    // SUPERSEDING AN INTERRUPTED RESTORE (`--continue` / `--abort`) is a FRESH
    // run: it measures, asks for consent, probes the files and takes its own
    // rescue like any other. The only thing it is given is permission to
    // stand where the record is, and only for the exact record the caller
    // read: anything else (a different record, none, a finished one, an
    // unreadable one) means the world moved since, and nothing runs.
    if let Some(expected) = supersede {
        return check_supersede(existing, expected);
    }
    // A fresh run over an incomplete or unreadable record refuses, and says
    // what is half done and what to do by hand (see `interrupted_restore_advice`).
    match blocked_by_record(existing, control_dir) {
        Some(blocked) => Err(blocked),
        None => Ok(()),
    }
}

/// Phase 1d — THE CONFIRMATION RECEIPT IS LOAD-BEARING and binds the
/// exact plan, root, AND measured consequence. A file changed after
/// consent stales the token even when inode and static plan did not.
/// Returns the VERIFIED receipt — the only constructor of
/// [`VerifiedFresh`] — or refuses; a receipt-less fresh run keeps its
/// verbatim refusal right here.
pub(crate) fn verify_consent<'a>(
    authority: &LiveTreeAuthority,
    plan: &RestorePlan,
    confirmation: Option<&'a ConsentToken>,
    announcement: &crate::announce::Announcement,
    assessment: &crate::announce::Assessment,
    mode_repairs: &[String],
) -> Result<VerifiedFresh<'a>, CheckpointError> {
    // THE CONFIRMATION RECEIPT IS LOAD-BEARING and binds the exact plan,
    // root, AND measured consequence. A file changed after consent
    // stales the token even when inode and static plan did not.
    let Some(token) = confirmation else {
        return Err(no_confirmation_error());
    };
    {
        let root_id = authority.identity_summary();
        let fresh_consequence =
            RestorePlan::consequence_digest_measured(announcement, assessment, mode_repairs)?;
        // THE SOURCE WITNESS IS RE-READ HERE: a
        // moved source head stales the receipt even when the caller keeps
        // presenting the original string.
        if let Some(tip) = &plan.source_tip {
            let Some(store) = plan.store_root_real.as_deref() else {
                return Err(refuse(
                    "restore/source-unwitnessable",
                    "the plan names a source tip but no source store root to verify it against",
                    JsonObject::new(),
                ));
            };
            // WITNESSED SHAPE: <head-name>@<immutable-record-id>. The HEAD
            // FILE IS RE-READ NOW; a moved tip refuses even though the
            // caller kept presenting the original string.
            let Some((head_name, recorded_id)) = tip.rsplit_once('@') else {
                return Err(refuse(
                    "restore/source-witness-shape",
                    format!(
                        "source tip {tip:?} is not a witnessed <head-name>@<record-id> value; build it through rescue::witness_source"
                    ),
                    JsonObject::new(),
                ));
            };
            let live = resolve_head_record_id(store, head_name)?;
            if live != recorded_id {
                return Err(refuse(
                    "restore/source-tip-moved",
                    format!(
                        "the source checkpoint moved since confirmation (head {head_name:?} recorded {recorded_id}, now {live}); re-plan against the new tip"
                    ),
                    JsonObject::from([("recorded", JsonValue::from(tip.as_str()))]),
                ));
            }
        }
        if token.plan_digest != plan.digest(&root_id)?
            || token.root_identity != root_id
            || token.consequence_digest != fresh_consequence
        {
            return Err(refuse(
                "restore/stale-confirmation",
                "the plan, root, or measured consequence changed since confirmation; re-plan and confirm again",
                JsonObject::new(),
            ));
        }
        if (assessment.unusual || assessment.cannot_tell) && !token.confirmed_unusual {
            return Err(refuse(
                if assessment.cannot_tell {
                    "restore/cannot-assess-delete-set"
                } else {
                    "restore/unusual-delete-set"
                },
                "refusing without a second confirmation: this delete set is unusual or cannot be assessed",
                JsonObject::new(),
            ));
        }
    }
    Ok(VerifiedFresh { token })
}

/// Re-read the CURRENT record id of `head_name` through THE established
/// history reader (byte-identical to the pre-move
/// `rescue::resolve_head_record_id` — same types, same refusal family:
/// source-head-read-failed / source-head-shape; no second parser, no drift).
fn resolve_head_record_id(store_root: &Path, head_name: &str) -> Result<String, CheckpointError> {
    let layout = checkpoint_format::layout(store_root);
    let heads_reader =
        checkpoint_history::heads::HeadStoreReader::new(&layout.heads_dir, &layout.current_file);
    let value = heads_reader.read(head_name).map_err(|e| {
        super::refuse(
            "restore/source-head-read-failed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    value
        .as_object()
        .and_then(|o| o.get("checkpoint_id"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            super::refuse(
                "restore/source-head-shape",
                format!("head {head_name:?} carries no checkpoint_id"),
                JsonObject::new(),
            )
        })
}

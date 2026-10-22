//! ADMISSION (phases 1, 1b, 1d): who may run a destructive restore, and on
//! what authority. One typed constructor classifies the durable record,
//! validates resume binding, and carries the verdict forward so NO phase
//! below ever re-derives it (and no `unreachable!` is needed anywhere).

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use super::refuse;
use super::{ConsentToken, RestorePlan};
use crate::describe::{RestoreInspection, RestoreIntent};
use crate::LiveTreeAuthority;
use std::path::Path;

/// THE TYPED VERDICT of admission, AFTER measurement and (for fresh runs)
/// consent verification: a fresh destructive run rides its VERIFIED
/// confirmation receipt; a resumed run carries the recorded intent
/// verbatim, admitted ONLY after the root witness and plan digest
/// validated.
pub(crate) enum Admission<'a> {
    /// Fresh destructive run whose receipt was verified against this exact
    /// measured consequence.
    Fresh(VerifiedFresh<'a>),
    /// Resumed run: binding (root witness + plan digest) ALREADY validated;
    /// carries the recorded intent verbatim.
    Resumed { prior: Box<RestoreIntent> },
}

/// A fresh run whose confirmation receipt has been judged against THIS
/// announcement and assessment. `token` is present by construction —
/// verification refuses a receipt-less fresh run itself — so no phase
/// below ever re-checks for it (and no `Option` survives).
pub(crate) struct VerifiedFresh<'a> {
    pub(crate) token: &'a ConsentToken,
}

/// The INTERMEDIATE verdict of [`admit`]: classification only. A fresh
/// run is not yet admitted — its receipt is judged AFTER measurement,
/// exactly where the ceremony always fired; a resumed run already carries
/// its validated prior intent.
///
/// (No lifetime parameter: it carries no borrowed data — the resumed
/// prior intent is owned.)
pub(crate) enum PendingAdmission {
    Fresh,
    Resumed { prior: Box<RestoreIntent> },
}

/// The rescue identity a successful phase-2 capture — or a carried resume —
/// hands to the durable intent: the reference, plus its discoverable head.
pub(crate) struct WitnessedRescue {
    pub(crate) ref_: String,
    pub(crate) head: Option<String>,
    pub(crate) id: Option<String>,
    /// What the rescue holds (`None` for a carried resume, whose rescue an
    /// earlier process took).
    pub(crate) digests: Option<crate::RescueDigests>,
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
                    ("root", JsonValue::from(prior.root.as_str())),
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

/// Phase 1 + 1b — classification AND binding, the ONLY constructor of
/// [`PendingAdmission::Resumed`]. RESUME IS NOT A CONSENT BYPASS: only a
/// RESUMABLE (incomplete) intent admits resume, and only after the
/// RECORDED root and plan validated against this run. A fresh run stays
/// PENDING here — its consent is judged after measurement, by
/// [`verify_consent`].
pub(crate) fn admit(
    authority: &LiveTreeAuthority,
    existing: &RestoreInspection,
    resume: bool,
    supersede: Option<&RestoreIntent>,
    plan: &RestorePlan,
    control_dir: &Path,
) -> Result<PendingAdmission, CheckpointError> {
    // SUPERSEDING AN INTERRUPTED RESTORE (`--continue` / `--abort`) is a FRESH
    // run: it measures, asks for consent, probes the files and takes its own
    // rescue like any other. The only thing it is given is permission to
    // stand where the record is, and only for the exact record the caller
    // read: anything else (a different record, none, a finished one, an
    // unreadable one) means the world moved since, and nothing runs.
    if let Some(expected) = supersede {
        if resume {
            return Err(refuse(
                "restore/supersede-with-resume",
                "a run cannot both resume a recorded plan and supersede the record with a fresh one",
                JsonObject::new(),
            ));
        }
        check_supersede(existing, expected)?;
        return Ok(PendingAdmission::Fresh);
    }
    // RESUME IS NOT A CONSENT BYPASS: only a
    // RESUMABLE (incomplete) intent admits resume. None / Complete /
    // Unreadable get typed refusals — resume over corrupt evidence would
    // capture a new rescue on top of it.
    match (&existing, resume) {
        // A fresh run over an incomplete restore refuses (the original law).
        // RESUME BINDING: a resumed execution must
        // be bound to the RECORDED root and plan before anything is
        // derived — checked right here, inside the ONLY constructor of
        // Admission::Resumed.
        (RestoreInspection::Incomplete(prior), true) => {
            let root_id = authority.identity_summary();
            // LEGACY CLASSIFICATION: an intent written by the original
            // JavaScript engine
            // carries no plan_digest. It is INSPECTABLE but NOT
            // resumable here — this engine cannot prove the supplied plan is
            // the one that run recorded. Recovery path: recover from the
            // recorded rescue ref, or let the original engine drive its own
            // resume.
            let Some(recorded_digest) = &prior.plan_digest else {
                return Err(refuse(
                    "restore/resume-legacy-intent",
                    "this interrupted restore was recorded by an older tool that did not bind it to a plan, so ckpt cannot prove that a supplied plan matches it. Recover from the recorded rescue ref",
                    JsonObject::new(),
                ));
            };
            if prior.root_id != root_id || *recorded_digest != plan.digest(&root_id)? {
                return Err(refuse(
                    "restore/resume-plan-mismatch",
                    "the supplied plan or live root does not match the recorded intent; recover from the rescue instead of resuming a different plan",
                    JsonObject::new(),
                ));
            }
            Ok(PendingAdmission::Resumed {
                prior: prior.clone(),
            })
        }
        (RestoreInspection::None, true) => Err(refuse(
            "restore/resume-nothing-to-resume",
            "resume was requested but no restore intent exists for this control directory",
            JsonObject::new(),
        )),
        (RestoreInspection::Complete(_), true) => Err(refuse(
            "restore/resume-already-complete",
            "the recorded restore already completed; run a fresh restore instead",
            JsonObject::new(),
        )),
        (RestoreInspection::Unreadable { reason }, true) => Err(refuse(
            "restore/resume-intent-unreadable",
            format!(
                "the recorded intent is unreadable ({reason}); recover from the rescue explicitly instead of resuming over corrupt evidence"
            ),
            JsonObject::new(),
        )),
        // A fresh run over an incomplete or unreadable record refuses, and says
        // what is half done and what to do by hand (see `interrupted_restore_advice`).
        (RestoreInspection::Incomplete(_) | RestoreInspection::Unreadable { .. }, false) => {
            Err(blocked_by_record(existing, control_dir)
                .expect("an incomplete or unreadable record always blocks"))
        }
        // A fresh run with a clean (or absent) record: consent required —
        // judged AFTER measurement, by verify_consent.
        _ => Ok(PendingAdmission::Fresh),
    }
}

/// Phase 1d — THE CONFIRMATION RECEIPT IS LOAD-BEARING and binds the
/// exact plan, root, AND measured consequence. A file changed after
/// consent stales the token even when inode and static plan did not.
/// Reachable only for FRESH runs: the orchestrator matches on
/// [`PendingAdmission`], so a resume can never re-judge consent here.
/// Returns the VERIFIED receipt — the only constructor of
/// [`VerifiedFresh`] — or refuses; a receipt-less fresh run keeps its
/// verbatim refusal right here.
pub(crate) fn verify_consent<'a>(
    authority: &LiveTreeAuthority,
    plan: &RestorePlan,
    confirmation: Option<&'a ConsentToken>,
    announcement: &crate::announce::Announcement,
    assessment: &crate::announce::Assessment,
) -> Result<VerifiedFresh<'a>, CheckpointError> {
    // AUTHORITY ON A RESUME COMES FROM THE READABLE INTENT: binding was
    // validated inside admit; this function runs on FRESH runs only.
    // THE CONFIRMATION RECEIPT IS LOAD-BEARING and binds the exact plan,
    // root, AND measured consequence. A file changed after consent
    // stales the token even when inode and static plan did not.
    let Some(token) = confirmation else {
        return Err(no_confirmation_error());
    };
    {
        let root_id = authority.identity_summary();
        let fresh_consequence = RestorePlan::consequence_digest(announcement, assessment)?;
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

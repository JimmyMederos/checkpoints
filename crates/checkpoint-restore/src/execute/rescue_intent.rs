//! Phases 2 and 3 — the RESCUE and the DURABLE INTENT. Nothing below this
//! line may run before the rescue exists, and the intent is written BEFORE
//! anything is unlinked.

use checkpoint_format::{CheckpointError, JsonObject};

use super::admission::{no_confirmation_error, Admission, WitnessedRescue};
use super::{now_iso, refuse, Site};
use crate::announce::Announcement;
use crate::describe::{RestoreIntent, RestorePhase};
use crate::rescue::RescueSink;

/// Phase 2 — RESCUE FIRST. Nothing below this line may run before it. On
/// a resume the ORIGINAL ref AND head are carried forward.
pub(crate) fn phase_rescue<S: RescueSink>(
    site: &Site<'_>,
    rescue: Option<&S>,
    admission: &Admission<'_>,
) -> Result<WitnessedRescue, CheckpointError> {
    // Preflight already refused a rescue-less destructive run; restated
    // for the type system (never unreachable! in a safety path).
    let Some(rescue) = rescue else {
        return Err(refuse(
            "restore/no-rescue",
            "a destructive restore requires a rescue sink; the pre-restore tree is captured before anything is unlinked and that is not optional",
            JsonObject::new(),
        ));
    };
    // ---- 1. RESCUE FIRST. Nothing below this line may run before it. On a
    // resume the rescue already happened; re-capturing now would overwrite
    // a good rescue with a damaged one.
    let carried = match admission {
        // The ORIGINAL ref AND head are carried forward: re-capturing now
        // would overwrite a good rescue with a damaged one.
        Admission::Resumed { prior } => (prior.rescue_ref.clone(), prior.rescue_head.clone()),
        Admission::Fresh { .. } => (String::new(), None),
    };
    let (rescue_ref, rescue_head) = if !carried.0.is_empty() {
        carried
    } else {
        // RE-WITNESS THE ROOT before handing its NAME to the rescue: the
        // safety net must capture the SAME directory the handle pins.
        site.authority.revalidate_binding().map_err(|e| {
            refuse(
                "restore/root-identity-changed",
                e.to_string(),
                JsonObject::new(),
            )
        })?;
        let r = rescue.capture(&site.root_real)?;
        (r.ref_, r.head)
    };
    if rescue_ref.is_empty() {
        return Err(refuse(
            "restore/rescue-failed",
            "the rescue capture produced no reference; refusing to delete anything without one",
            JsonObject::new(),
        ));
    }
    Ok(WitnessedRescue {
        ref_: rescue_ref,
        head: rescue_head,
    })
}

/// Phase 3 — durable evidence: on a resume the ORIGINAL evidence is
/// PRESERVED verbatim — consent decision, announced totals, unusual
/// reasons, start time, rescue identity — and only the phase advances. A
/// fresh run mints new evidence bound to its own confirmation receipt.
pub(crate) fn mint_or_carry_intent(
    admission: &Admission<'_>,
    site: &Site<'_>,
    witnessed: &WitnessedRescue,
    announcement: &Announcement,
    assessment: &crate::announce::Assessment,
) -> Result<RestoreIntent, CheckpointError> {
    // On a resume the ORIGINAL durable evidence is PRESERVED verbatim —
    // consent decision, announced totals, unusual reasons, start time,
    // rescue identity — and only the phase advances. A fresh run mints new
    // evidence bound to its own confirmation receipt. (Recording the
    // intent and firing rescued-nothing-deleted stay in the orchestrator.)
    let root_id = site.authority.identity_summary();
    let intent = match admission {
        Admission::Resumed { prior } => (**prior).clone(),
        Admission::Fresh { token } => {
            // Verification already refused a receipt-less fresh run; the
            // typed restatement shares its exact refusal (never expect! in
            // a safety path).
            let token = token.ok_or_else(no_confirmation_error)?;
            RestoreIntent {
                phase: RestorePhase::Rescued,
                root: site.root_real.to_string_lossy().to_string(),
                root_id: root_id.clone(),
                rescue_ref: witnessed.ref_.to_string(),
                rescue_head: witnessed.head.clone(),
                announced: crate::describe::AnnouncedTotals {
                    count: announcement.count(),
                    total_bytes: announcement.total_bytes(),
                    overwrite_count: announcement.overwrite_count(),
                    overwrite_bytes: announcement.overwrite_bytes(),
                },
                confirmed_unusual: token.confirmed_unusual,
                unusual_reasons: assessment.reasons.iter().map(|(c, _)| c.clone()).collect(),
                planned_deletes: site.plan.delete_paths.clone(),
                planned_writes: site
                    .plan
                    .entries
                    .iter()
                    .map(|e| e.path().to_string())
                    .collect(),
                plan_digest: Some(token.plan_digest.clone()),
                started_at: now_iso(),
                finished_at: None,
            }
        }
    };
    Ok(intent)
}

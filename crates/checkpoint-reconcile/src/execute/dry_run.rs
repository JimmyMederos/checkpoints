//! Phase 0 — the rehearsal (`--dry-run`): the same announcement and the
//! same refusals as the real run, and nothing touched.

use checkpoint_format::CheckpointError;

use super::{build_announcement, preflight, ExecuteOutcome, RestorePlan};
use crate::announce::{assess_delete_set, render_announcement, CapturedPaths, DeleteThresholds};

/// Phase 0 — the rehearsal. Touches nothing; returns before any
/// requirement only a destructive run has (no rescue, no control dir).
pub(super) fn phase_dry_run(
    authority: &crate::LiveTreeAuthority,
    plan: &RestorePlan,
    captured_paths: Option<&CapturedPaths>,
    thresholds: DeleteThresholds,
    clear_blocking_dirs: bool,
    prune_dirs: bool,
    rewrite_files: bool,
) -> Result<ExecuteOutcome, CheckpointError> {
    // ---- 0. DRY RUN: what is about to happen, WITHOUT it happening.
    // Returns before any requirement only a destructive run has — no
    // rescue, no control dir. It touches nothing. (The caller checked
    // args.dry_run.)
    let skipped_writes = plan.skipped_writes();
    let (announcement, _, blocking_dirs, mode_repairs) = build_announcement(
        authority,
        plan,
        &skipped_writes,
        clear_blocking_dirs,
        prune_dirs,
    )?;
    // The rehearsal refuses what the real run would: a plan nobody can run is
    // not printed as if it could be.
    preflight::refuse_if_blocked_for(authority, &announcement, clear_blocking_dirs)?;
    crate::casefold_exec::refuse_for_execution(
        authority,
        &crate::casefold_exec::PlannedChanges::of(plan, &announcement, &skipped_writes).with(
            &mode_repairs,
            &blocking_dirs.dirs_to_remove,
            rewrite_files,
        ),
        None,
    )?;
    let assessment = assess_delete_set(&announcement, captured_paths, thresholds);
    Ok(ExecuteOutcome {
        rescue_head: None,
        lines: render_announcement(&announcement, &assessment),
        announcement,
        deleted: vec![],
        skipped: vec![],
        written: vec![],
        verified: vec![],
        mode_repaired: vec![],
        mode_unclaimed: vec![],
        mode_unenforceable: vec![],
        removed_dirs: vec![],
        kept_dirs: vec![],
        rescue_ref: None,
    })
}

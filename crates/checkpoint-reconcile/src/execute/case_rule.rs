//! THE CASE RULE against what this run changes (W24, issue #136): one
//! builder and one check ([`crate::casefold_exec::refuse_for_execution`]),
//! run on the measurement made before consent (the dry run's too) and again
//! on a fresh one after the rescue, before the intent is recorded.

use std::collections::HashSet;

use checkpoint_format::CheckpointError;

use super::{build_announcement, RestorePlan};
use crate::announce::Announcement;
use crate::casefold_exec::{checked_live, refuse_for_execution, PlannedChanges};

/// One measurement of `plan`: the announcement, the directories a whole-tree
/// `--abort` clears, and the mode repairs.
pub(super) type Measured<'a> = (&'a Announcement, &'a [String], &'a [String]);

/// The check on one measurement. `by_hand` is the way out of the interrupted
/// restore this run supersedes, if any.
pub(super) fn refuse_measured(
    authority: &crate::LiveTreeAuthority,
    plan: &RestorePlan,
    skipped_writes: &HashSet<&str>,
    (announcement, blocking_dirs, mode_repairs): Measured<'_>,
    rewrite_files: bool,
    by_hand: Option<&str>,
) -> Result<(), CheckpointError> {
    refuse_for_execution(
        authority,
        &PlannedChanges::of(plan, announcement, skipped_writes).with(
            mode_repairs,
            blocking_dirs,
            rewrite_files,
        ),
        by_hand,
    )
}

/// After the rescue: measured anew, so a file edited, removed or chmodded, a
/// directory flipped to `+F` or another spelling made while the rescue ran
/// refuses while no intent exists. Nothing is measured on a uniform volume.
pub(super) fn refuse_remeasured(
    authority: &crate::LiveTreeAuthority,
    plan: &RestorePlan,
    skipped_writes: &HashSet<&str>,
    (clear_blocking_dirs, prune_dirs): (bool, bool),
    rewrite_files: bool,
    by_hand: Option<&str>,
) -> Result<(), CheckpointError> {
    if !checked_live(authority) {
        return Ok(());
    }
    let (now, _, blocking, repairs) = build_announcement(
        authority,
        plan,
        skipped_writes,
        clear_blocking_dirs,
        prune_dirs,
    )?;
    refuse_measured(
        authority,
        plan,
        skipped_writes,
        (&now, &blocking.dirs_to_remove, &repairs),
        rewrite_files,
        by_hand,
    )
}

//! Public entry points for restore execution.

use super::{ConsentToken, ExecuteArgs, ExecuteOutcome, RestoreContext, RestorePlan};
use crate::announce::{CapturedPaths, DeleteThresholds};
use crate::{LiveTreeAuthority, RescueSink};
use checkpoint_cas::BlobReader;
use checkpoint_format::CheckpointError;

impl ConsentToken {
    /// Require the confirmation to cover exactly the consequences measured
    /// by a preceding dry run, including the delete assessment.
    pub fn matches_consequence(&self, digest: &str) -> bool {
        self.consequence_digest == digest
    }
}

/// Perform the destructive restore (an ordinary run: see [`RestoreContext`]).
///
/// The eight-parameter signature is the PUBLIC API (pinned by every
/// caller); the allow applies to this
/// entry point only — every INTERNAL phase function takes a Site or a
/// typed outcome struct.
#[allow(clippy::too_many_arguments)]
pub fn execute_restore<S: RescueSink>(
    authority: &LiveTreeAuthority,
    plan: &RestorePlan,
    args: &ExecuteArgs<'_>,
    confirmation: Option<&ConsentToken>,
    rescue: Option<&S>,
    blobs: Option<&BlobReader>,
    captured_paths: Option<&CapturedPaths>,
    thresholds: DeleteThresholds,
) -> Result<ExecuteOutcome, CheckpointError> {
    execute_restore_with(
        authority,
        plan,
        args,
        confirmation,
        rescue,
        blobs,
        captured_paths,
        thresholds,
        &RestoreContext::default(),
    )
}

/// [`execute_restore`] with a [`RestoreContext`].
#[allow(clippy::too_many_arguments)]
pub fn execute_restore_with<S: RescueSink>(
    authority: &LiveTreeAuthority,
    plan: &RestorePlan,
    args: &ExecuteArgs<'_>,
    confirmation: Option<&ConsentToken>,
    rescue: Option<&S>,
    blobs: Option<&BlobReader>,
    captured_paths: Option<&CapturedPaths>,
    thresholds: DeleteThresholds,
    ctx: &RestoreContext,
) -> Result<ExecuteOutcome, CheckpointError> {
    super::execute_restore_impl(
        authority,
        plan,
        args,
        confirmation,
        rescue,
        blobs,
        captured_paths,
        thresholds,
        ctx,
        false,
    )
}

/// Restore the original rescue of the interrupted attempt in `ctx`.
/// A recorded directory can now be a verified file or symlink from
/// the original tree.
#[allow(clippy::too_many_arguments)]
pub fn execute_restore_abort<S: RescueSink>(
    authority: &LiveTreeAuthority,
    plan: &RestorePlan,
    args: &ExecuteArgs<'_>,
    confirmation: Option<&ConsentToken>,
    rescue: Option<&S>,
    blobs: Option<&BlobReader>,
    captured_paths: Option<&CapturedPaths>,
    thresholds: DeleteThresholds,
    ctx: &RestoreContext,
) -> Result<ExecuteOutcome, CheckpointError> {
    super::execute_restore_impl(
        authority,
        plan,
        args,
        confirmation,
        rescue,
        blobs,
        captured_paths,
        thresholds,
        ctx,
        true,
    )
}

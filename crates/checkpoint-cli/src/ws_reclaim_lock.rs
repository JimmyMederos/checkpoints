//! The per-workspace reclaim lock as `ws reclaim --stale --yes` and
//! `--move-back` take it (HAZARDS H170).

use checkpoint_format::error::{refusal, CheckpointError};
use checkpoint_format::JsonObject;
use checkpoint_workspace::registry::{Record, Registry};

/// Take `workspace_id`'s reclaim lock (`ws/busy` while any reclaim of it
/// runs) and read its record again under the lock. Hold the file until the
/// run ends.
pub(crate) fn hold(
    registry: &Registry,
    workspace_id: &str,
) -> Result<(std::fs::File, Record), CheckpointError> {
    let lock = registry.reclaim_lock(workspace_id)?;
    let record = registry.resolve(workspace_id)?;
    Ok((lock, record))
}

/// Take the reclaim lock of a workspace a stale run judged, before anything
/// is written to it; under it the record must still be the one judged.
pub(crate) fn hold_judged(
    registry: &Registry,
    judged: &Record,
) -> Result<std::fs::File, CheckpointError> {
    registry
        .reclaim_lock(&judged.workspace_id)
        .and_then(|lock| unchanged_since_judged(registry, judged).map(|()| lock))
}

/// Refuse `ws/stale-changed` when the record of `judged` is no longer the one
/// that was judged (another run acted on it between the report and the lock).
/// Everything the action reads from the judged record is compared: its
/// state and incarnation, its path, its session and release (a candidate whose
/// session began or whose release was taken back is not planned or rescued), when
/// it was last seen and saved (somebody worked in it since), and the
/// whole reclaim operation (a `finish` never gates on a history snapshot
/// another run renewed meanwhile).
fn unchanged_since_judged(registry: &Registry, judged: &Record) -> Result<(), CheckpointError> {
    let now = registry.resolve(&judged.workspace_id)?;
    let key = |r: &Record| {
        (
            r.state.clone(),
            r.marker_nonce.clone(),
            r.path.clone(),
            (r.last_seen_at.clone(), r.rescue_head.clone()),
            r.session.clone(),
            r.released_at.clone(),
            r.reclaim.clone(),
        )
    };
    if key(&now) == key(judged) {
        return Ok(());
    }
    Err(refusal(
        "ws/stale-changed",
        format!(
            "{} changed after it was judged (it is {} now: another run acted on it, or saved it); nothing \
             was written",
            judged.name, now.state
        ),
        JsonObject::new(),
    ))
}

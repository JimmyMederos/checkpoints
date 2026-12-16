use std::path::Path;

use checkpoint_format::{error::refusal, CheckpointError, JsonObject, JsonValue};

use super::advice;
use super::engine::{purge_not_begun, PHASE_PURGING};
use crate::registry::{Record, PHASE_INTENT};

/// A quarantined (or quarantining) workspace that an ordinary reclaim was
/// asked to finish: it waits for its purge.
pub(crate) fn quarantine_pending(store: &Path, record: &Record) -> CheckpointError {
    let info = record.reclaim.as_ref();
    let due = info.and_then(|i| i.due_at.clone()).unwrap_or_default();
    let in_trash = info.is_some_and(|i| !crate::staging::gone(Path::new(&i.trash_path)));
    let phase = match info {
        Some(i) if purge_not_begun(i) => Some(PHASE_PURGING),
        Some(i) => Some(i.phase.as_str()),
        None => None,
    };
    let sweep = advice::sweep_command(store);
    let back = advice::move_back_command(store, advice::selector(record));
    let message = match phase {
        Some(PHASE_PURGING) => format!(
            "a purge of {} stopped part way; {sweep} purges it again (every check repeated), \
             {back} returns it",
            record.name
        ),
        Some(PHASE_INTENT) if !in_trash => format!(
            "a stale reclaim of {} stopped before moving it into quarantine; {sweep} continues \
             it (every check repeated), {back} returns it to ready",
            record.name
        ),
        _ => format!(
            "{} is in quarantine until {due}; {sweep} deletes it after that (if it still \
             matches its rescue), and {back} returns it now",
            record.name
        ),
    };
    refusal(
        "ws/quarantined",
        message,
        JsonObject::from([
            (
                "workspace_id",
                JsonValue::from(record.workspace_id.as_str()),
            ),
            ("due_at", JsonValue::from(due.as_str())),
        ]),
    )
}

use std::path::Path;

use checkpoint_format::{error::refusal, CheckpointError, JsonObject, JsonValue};

use super::engine::{purge_not_begun, PHASE_PURGING};
use crate::registry::{Record, PHASE_INTENT};

/// A quarantined (or quarantining) workspace that an ordinary reclaim was
/// asked to finish: it waits for its purge.
pub(crate) fn quarantine_pending(record: &Record) -> CheckpointError {
    let info = record.reclaim.as_ref();
    let due = info.and_then(|i| i.due_at.clone()).unwrap_or_default();
    let in_trash = info.is_some_and(|i| Path::new(&i.trash_path).exists());
    let phase = match info {
        Some(i) if purge_not_begun(i) => Some(PHASE_PURGING),
        Some(i) => Some(i.phase.as_str()),
        None => None,
    };
    let message = match phase {
        Some(PHASE_PURGING) => format!(
            "a purge of {} stopped part way; `ckpt ws reclaim --stale --yes` purges it again \
             (every check repeated), `ckpt ws reclaim {} --move-back` returns it",
            record.name, record.name
        ),
        Some(PHASE_INTENT) if !in_trash => format!(
            "a stale reclaim of {} stopped before moving it into quarantine; `ckpt ws reclaim \
             --stale --yes` continues it (every check repeated), `ckpt ws reclaim {} \
             --move-back` returns it to ready",
            record.name, record.name
        ),
        _ => format!(
            "{} is in quarantine until {due}; `ckpt ws reclaim --stale --yes` deletes it after \
             that (if it still matches its rescue), and `ckpt ws reclaim {} --move-back` \
             returns it now",
            record.name, record.name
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

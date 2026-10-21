//! Live restore description, durable intent, and stable measurement.

mod husks;
mod intent;
mod measurement;
mod observation;

pub use husks::{apply_emptied_report, derive_emptied_directories, EmptiedReport};
pub use intent::{
    inspect_intent, interrupted_restore_advice, record_intent, unreadable_intent_advice,
    AnnouncedTotals, BlockedAdvice, RestoreInspection, RestoreIntent, RestorePhase, RECORD_TYPE,
    RESTORE_INTENT_FILE,
};
pub use measurement::{measure_content, MeasurementFailure};
pub use observation::{describe_delete_set, describe_write_set, WriteDescription};

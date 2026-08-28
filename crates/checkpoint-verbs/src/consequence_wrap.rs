//! Compatibility names for reconcile-owned consequence serialization.

use checkpoint_format::{CheckpointError, JsonValue};
use checkpoint_reconcile::Announcement;

pub use checkpoint_reconcile::consequence_json::{
    announcement_json as announcement, assessment_json as assessment,
};

pub fn frozen_announcement(
    announcement: &Announcement,
    root_override: Option<&JsonValue>,
) -> Result<JsonValue, CheckpointError> {
    checkpoint_reconcile::frozen_announcement_json(announcement, root_override)
}

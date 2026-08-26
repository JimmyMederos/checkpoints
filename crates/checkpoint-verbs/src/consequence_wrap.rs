//! Thin wrappers over checkpoint-restore's ONE fallible serializer
//! (`consequence_json`) — the ceremony carries the canonical objects
//! plus `capture_notices` (empty until provenance is wired; declared
//! pin). No second projection may live here.

use checkpoint_format::JsonValue;
use checkpoint_restore::announce::{Announcement, Assessment, CapturedPaths};

pub fn announcement(a: &Announcement) -> Result<JsonValue, CheckpointError> {
    checkpoint_restore::consequence_json::announcement_json(a)
}

pub fn assessment(
    a: &Assessment,
    captured: Option<&CapturedPaths>,
) -> Result<JsonValue, CheckpointError> {
    checkpoint_restore::consequence_json::assessment_json(a, captured)
}

use checkpoint_format::CheckpointError;

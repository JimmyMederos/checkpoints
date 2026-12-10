use std::path::Path;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_reconcile::announce::{Announcement, Assessment};

/// The FULL machine contract: the refusal detail
/// carries the sentence, both identity fields, and the complete measured
/// announcement + assessment — never a reduced summary of itself.
#[allow(clippy::too_many_arguments)]
pub(super) fn ceremony_detail(
    verb: &str,
    sentence: &str,
    head_name: &str,
    previous: Option<&str>,
    root: &Path,
    announcement: &Announcement,
    assessment: &Assessment,
    preview_hint: &str,
) -> Result<JsonObject, checkpoint_format::CheckpointError> {
    let announcement_obj = crate::consequence_wrap::announcement(announcement)?;
    let assessment_obj = crate::consequence_wrap::assessment(assessment)?;
    let str = |v: &str| JsonValue::Str(v.to_string());
    Ok(JsonObject::from([
        ("verb", str(verb)),
        (
            "consequence",
            JsonValue::Object(JsonObject::from([
                ("verb", str(verb)),
                ("sentence", str(sentence)),
                ("head", str(head_name)),
                (
                    "from",
                    match previous {
                        Some(p) => str(p),
                        None => JsonValue::Null,
                    },
                ),
                ("destructive", JsonValue::Bool(true)),
                ("root", str(&root.display().to_string())),
                ("announcement", announcement_obj),
                ("assessment", assessment_obj),
                // Capture provenance is unwired this wave (declared pin).
                ("capture_notices", JsonValue::Array(vec![])),
            ])),
        ),
        ("confirm_with", str("confirm: true (CLI: --yes)")),
        ("recover", str(preview_hint)),
    ]))
}

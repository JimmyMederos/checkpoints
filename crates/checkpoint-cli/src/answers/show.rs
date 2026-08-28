//! Show, restore-plan, and capture-provenance answer composition.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;
use checkpoint_history::error::Error;
use checkpoint_history::lanes::PlanRestore;
use checkpoint_history::store::StoreReader;
use checkpoint_history::{capture_provenance, plan_restore};

/// `planRestore`'s wire shape; serialization belongs to the show answer.
fn plan_restore_json(plan: &PlanRestore) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        (
            "apply",
            JsonValue::Array(
                plan.apply
                    .iter()
                    .map(|apply| {
                        JsonValue::Object(JsonObject::from([
                            ("lane", JsonValue::from(apply.lane.as_str())),
                            ("entry", apply.entry.clone()),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "excluded",
            JsonValue::Array(
                plan.excluded
                    .iter()
                    .map(|excluded| {
                        JsonValue::Object(JsonObject::from([
                            ("lane", JsonValue::from(excluded.lane.as_str())),
                            ("reason", JsonValue::from(excluded.reason.as_str())),
                            ("entry", excluded.entry.clone()),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "notices",
            JsonValue::Array(
                plan.notices
                    .iter()
                    .map(|notice| {
                        JsonValue::Object(JsonObject::from([
                            ("level", JsonValue::from(notice.level.as_str())),
                            ("code", JsonValue::from(notice.code)),
                            ("lane", JsonValue::from(notice.lane.as_str())),
                            ("message", JsonValue::from(notice.message.as_str())),
                        ]))
                    })
                    .collect(),
            ),
        ),
    ]))
}

/// `store.mjs:captureProvenance`, ported verbatim over the read-side

/// `store.mjs:show`: resolve + record + `planRestore` + `captureProvenance`.
pub fn show_answer(store: &StoreReader, reference: Option<&str>) -> Result<JsonValue, Error> {
    let from = store.resolve(reference)?;
    let record = store.records.read(&RecordId::new(from.id.clone())?)?;
    let restore_plan = plan_restore(&record, &store.registry, None)?;
    let capture = capture_provenance(store, &record)?;
    Ok(JsonValue::Object(JsonObject::from([
        ("from", from.to_json()),
        ("record", JsonValue::Object(record.value().clone())),
        ("restore_plan", plan_restore_json(&restore_plan)),
        ("capture", capture),
    ])))
}

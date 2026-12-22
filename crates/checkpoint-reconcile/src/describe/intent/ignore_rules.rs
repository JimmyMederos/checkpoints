//! Which record type an intent has, and `lineage.current_ignore`.
//!
//! ckpt 0.1.1 and older do not know the field and skip it. They would finish
//! the restore by the checkpoint's rules alone, and delete what the field is
//! there to protect. An open record that has it is therefore of a type they
//! refuse. A completed one is not: nothing is left to resume, and it stays in
//! the store, where it would lock them out for good.

use checkpoint_format::{JsonObject, JsonValue};

use super::{RestoreIntent, RestorePhase, RECORD_TYPE};

/// The type of an open record with a `lineage.current_ignore`.
pub const RECORD_TYPE_V2: &str = "checkpoint-restore-intent-v2";

/// The patterns to write for `intent`, in the phase it is in.
pub(super) fn to_record(intent: &RestoreIntent) -> &[String] {
    match &intent.lineage {
        Some(lineage) if intent.phase != RestorePhase::Complete => &lineage.current_ignore,
        _ => &[],
    }
}

pub(super) fn record_type(patterns: &[String]) -> &'static str {
    if patterns.is_empty() {
        RECORD_TYPE
    } else {
        RECORD_TYPE_V2
    }
}

pub(super) fn write(lineage: &mut JsonValue, patterns: &[String]) {
    if let (JsonValue::Object(lineage), false) = (lineage, patterns.is_empty()) {
        let rows = patterns.iter().map(|p| JsonValue::from(p.as_str()));
        lineage.set("current_ignore", JsonValue::Array(rows.collect()));
    }
}

/// The patterns a record holds: none in the first type, at least one in the
/// second. Any other type is a record this version cannot judge.
pub(super) fn read(record: &JsonObject) -> Result<Vec<String>, String> {
    let rows = record
        .get("lineage")
        .and_then(JsonValue::as_object)
        .and_then(|lineage| lineage.get("current_ignore"));
    match (record.get("record_type").and_then(JsonValue::as_str), rows) {
        (Some(RECORD_TYPE), None) => Ok(Vec::new()),
        (Some(RECORD_TYPE_V2), Some(JsonValue::Array(rows))) if !rows.is_empty() => rows
            .iter()
            .map(|row| row.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or_else(|| "intent.lineage.current_ignore holds a non-string".to_string()),
        (Some(RECORD_TYPE | RECORD_TYPE_V2), _) => {
            Err("intent.lineage.current_ignore does not fit the record_type".to_string())
        }
        (other, _) => Err(format!(
            "record_type is {other:?}, not {RECORD_TYPE:?} or {RECORD_TYPE_V2:?}; \
             a newer ckpt may have written it"
        )),
    }
}

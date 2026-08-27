//! Reachability answer projection.

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::error::Error;
use checkpoint_history::store::StoreReader;
use checkpoint_history::{ReachableSet, WalkOutcome};

use super::semantics::{field, utf16_cmp};

/// The generator's `serializeMarked`: key-sorted objects whose root labels
/// are also sorted in JavaScript UTF-16 code-unit order.
fn serialize_marked(set: &ReachableSet) -> JsonValue {
    let mut objects: Vec<JsonValue> = set
        .objects
        .iter()
        .map(|object| {
            let key = format!("{}:{}", object.kind.as_str(), object.id);
            let mut roots = object.roots.clone();
            roots.sort_by(|a, b| utf16_cmp(a, b));
            JsonValue::Object(JsonObject::from([
                ("key", JsonValue::from(key.clone())),
                ("kind", JsonValue::from(object.kind.as_str())),
                ("id", JsonValue::from(object.id.as_str())),
                ("bytes", JsonValue::Int(object.bytes as i64)),
                (
                    "roots",
                    JsonValue::Array(roots.iter().map(|r| JsonValue::from(r.as_str())).collect()),
                ),
            ]))
        })
        .collect();
    objects.sort_by(|a, b| {
        utf16_cmp(
            field(a, "key").and_then(JsonValue::as_str).unwrap_or(""),
            field(b, "key").and_then(JsonValue::as_str).unwrap_or(""),
        )
    });
    JsonValue::Object(JsonObject::from([
        ("complete", JsonValue::Bool(true)),
        ("records", JsonValue::Int(set.records)),
        (
            "roots",
            JsonValue::Array(set.roots.iter().map(|r| r.to_json()).collect()),
        ),
        ("objects", JsonValue::Array(objects)),
    ]))
}

fn cannot_tell_json(reason: &str, detail: &JsonObject) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("complete", JsonValue::Bool(false)),
        ("reason", JsonValue::from(reason)),
        ("detail", JsonValue::Object(detail.clone())),
    ]))
}

/// `{roots, reachable}` — roots with the RULED horizon wired in; an
/// incomplete root set skips the walk exactly as the generator does
/// (`{skipped: "root set incomplete"}`).
pub fn reachability_answer(store: &StoreReader, now: f64) -> Result<JsonValue, Error> {
    let roots_outcome = store.roots(now)?;
    let (roots_json, roots_for_walk) = match &roots_outcome {
        WalkOutcome::Complete(collected) => (
            JsonValue::Object(JsonObject::from([
                ("complete", JsonValue::Bool(true)),
                (
                    "roots",
                    JsonValue::Array(collected.roots.iter().map(|r| r.to_json()).collect()),
                ),
                ("journal", JsonValue::Object(collected.journal.clone())),
            ])),
            Some(collected.roots.clone()),
        ),
        WalkOutcome::CannotTell { reason, detail } => (cannot_tell_json(reason, detail), None),
    };
    let reachable_json = match roots_for_walk {
        None => JsonValue::Object(JsonObject::from([(
            "skipped",
            JsonValue::from("root set incomplete"),
        )])),
        Some(roots) => match store.reachable(&roots)? {
            WalkOutcome::Complete(set) => serialize_marked(&set),
            WalkOutcome::CannotTell { reason, detail } => cannot_tell_json(&reason, &detail),
        },
    };
    Ok(JsonValue::Object(JsonObject::from([
        ("roots", roots_json),
        ("reachable", reachable_json),
    ])))
}

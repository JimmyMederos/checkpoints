//! A BYTE RECEIPT THE CALLER CAN CHECK — port of the frozen JS `budget.mjs`
//! (tree `9005218a7c0f6a4964bfa07389c97477eaab1f42`), which was lifted out of
//! `graph.mjs` so that a second bounded view cannot grow a second idea of what
//! "it fits" means. The graph tier keeps its own private copy of the same
//! algorithm (`crates/checkpoint-history/src/graph.rs`); this crate mirrors the
//! JS sharing structure one layer down.
//!
//! THE SELF-REFERENCE IS THE WHOLE PROBLEM AND IT IS RESOLVED BY FIXED POINT.
//! Stamping the size onto the payload changes the payload's size by the width
//! of the number just written, so the honest answer is: measure, write, measure
//! again, until it stops moving. It converges upward and settles in at most two
//! steps; four rounds is a backstop, not the mechanism.
//!
//! `met` is then a claim about the bytes a caller will actually receive
//! (`actual_bytes === byte length of the serialized answer`), checkable with
//! one stringify.

use checkpoint_format::stringify_json;
use checkpoint_format::value::{JsonObject, JsonValue};

/// The fixed point of "how many bytes is the thing that contains this number"
/// (`exactBytes`, budget.mjs:37-45). The serializer's own refusals
/// (`canonical/unsafe-integer` — reachable only on hand-built values)
/// propagate; every value this crate builds is in range by construction.
pub fn exact_bytes(
    build: impl Fn(i64) -> JsonValue,
) -> Result<i64, checkpoint_format::CheckpointError> {
    let mut guess: i64 = 0;
    for _ in 0..4 {
        let size = stringify_json(&build(guess))?.len() as i64;
        if size == guess {
            return Ok(guess);
        }
        guess = size;
    }
    Ok(guess)
}

/// Stamp the exact byte length of the payload onto the payload
/// (`sealBudget`, budget.mjs:25-28). `result.budget` must already exist with
/// `actual_bytes` and `met` present — their WIDTH is part of what is measured,
/// so a payload that grows those fields at the last moment would be measured
/// before it was whole. The stamped values replace IN PLACE (JS object
/// semantics), keeping key order stable across rounds.
pub fn seal_budget(
    mut result: JsonObject,
    budget_bytes: i64,
) -> Result<JsonObject, checkpoint_format::CheckpointError> {
    let budget = result
        .get("budget")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();
    let actual = exact_bytes(|size| {
        let mut stamped = budget.clone();
        stamped.set("actual_bytes", JsonValue::Int(size));
        stamped.set("met", JsonValue::Bool(size <= budget_bytes));
        let mut rebuilt = result.clone();
        rebuilt.set("budget", JsonValue::Object(stamped));
        JsonValue::Object(rebuilt)
    })?;
    let mut stamped = budget;
    stamped.set("actual_bytes", JsonValue::Int(actual));
    stamped.set("met", JsonValue::Bool(actual <= budget_bytes));
    result.set("budget", JsonValue::Object(stamped));
    // MUTANT:graph-budget-claims-it-fits
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload() -> JsonObject {
        let mut object = JsonObject::new();
        object.set("schema", JsonValue::Int(1));
        object.set("form", JsonValue::from("checkpoint"));
        let mut budget = JsonObject::new();
        budget.set("requested_bytes", JsonValue::Int(1024));
        budget.set("actual_bytes", JsonValue::Int(0));
        budget.set("met", JsonValue::Bool(false));
        object.set("budget", JsonValue::Object(budget));
        object
    }

    #[test]
    fn receipt_matches_the_serialized_answer_exactly() {
        // THE CHECKABLE CLAIM: actual_bytes === byte length of what a caller
        // stringifies, and met <=> actual <= requested.
        for requested in [10_000i64, 500, 100] {
            let sealed = seal_budget(sample_payload(), requested).expect("seals");
            let len = stringify_json(&JsonValue::Object(sealed.clone()))
                .expect("stringifies")
                .len() as i64;
            let budget = sealed.get("budget").and_then(JsonValue::as_object).unwrap();
            let actual = budget
                .get("actual_bytes")
                .and_then(JsonValue::as_int)
                .unwrap();
            let met = budget.get("met").and_then(JsonValue::as_bool).unwrap();
            assert_eq!(actual, len);
            assert_eq!(met, actual <= requested);
            // Key order preserved: requested first, stamped values replaced
            // IN PLACE.
            let keys: Vec<&str> = budget.keys().collect();
            assert_eq!(keys, vec!["requested_bytes", "actual_bytes", "met"]);
        }
    }

    #[test]
    fn exact_bytes_finds_a_true_fixed_point() {
        // The width of the number just written changes the size; the loop must
        // settle on a value that measures as itself (the receipt case: the
        // stamped number is the ONLY size-dependent part).
        let build = |size: i64| {
            let mut inner = JsonObject::new();
            inner.set("form", JsonValue::from("checkpoint"));
            inner.set("body", JsonValue::from("x".repeat(40)));
            inner.set("budget.actual_bytes", JsonValue::Int(size));
            JsonValue::Object(inner)
        };
        let value = exact_bytes(build).expect("measures");
        let rebuilt = {
            let mut inner = JsonObject::new();
            inner.set("form", JsonValue::from("checkpoint"));
            inner.set("body", JsonValue::from("x".repeat(40)));
            inner.set("budget.actual_bytes", JsonValue::Int(value));
            JsonValue::Object(inner)
        };
        assert_eq!(
            stringify_json(&rebuilt).expect("stringifies").len() as i64,
            value
        );
    }

    #[test]
    fn seal_is_idempotent() {
        let once = seal_budget(sample_payload(), 4096).expect("seals");
        let twice = seal_budget(once.clone(), 4096).expect("seals");
        assert_eq!(once.get("budget"), twice.get("budget"));
    }
}

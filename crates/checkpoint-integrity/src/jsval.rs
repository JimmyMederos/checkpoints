//! The small ECMAScript-value shims this crate needs.
//!
//! `checkpoint-history` carries the full set crate-private; this crate
//! re-implements exactly the three coercions it consumes
//! rather than growing a shared internal crate. These are display/label
//! coercions only — all identity bytes flow through `checkpoint-format`'s
//! canonical writer, so the "one escaping table" rule is untouched: wherever
//! a string must be JSON-rendered this crate calls
//! `checkpoint_format::stringify_json` on the leaf.

use checkpoint_format::JsonValue;

pub use checkpoint_format::js::js_field as field;

/// `obj[key]` for the plain-object case: `None` when absent or not an
/// object (the ECMAScript `undefined`).
/// ECMAScript `String(x)` for the values that can reach this crate's coercions:
/// envelope labels (`${captureId}|${scope}|${name}`) and `String(at)` in
/// receipt sentences. `undefined` (absent) is spelled by
/// [`js_string_undefined`].
pub fn js_string(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => "null".to_string(),
        JsonValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        // String(n) for a safe integer is plain decimal; i64 matches inside
        // that range (see "Canonical JSON" in the format docs).
        JsonValue::Int(n) => checkpoint_format::parse::js_number_to_string(*n as f64),
        JsonValue::ApiNumber(n) => checkpoint_format::parse::js_number_to_string(n.get()),
        JsonValue::Str(s) => s.clone(),
        // Array join / "[object Object]" — unreachable through the envelope
        // paths (names, scopes and capture ids are strings); kept so the
        // coercion is total rather than panicking on a hostile manifest.
        JsonValue::Array(items) => items.iter().map(js_string).collect::<Vec<_>>().join(","),
        JsonValue::Object(_) => "[object Object]".to_string(),
    }
}

/// `String(x)` where the value may be ECMAScript `undefined` (absent key).
pub fn js_string_undefined(value: Option<&JsonValue>) -> String {
    value
        .map(js_string)
        .unwrap_or_else(|| "undefined".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coercions_match_js_string() {
        assert_eq!(js_string(&JsonValue::Null), "null");
        assert_eq!(js_string(&JsonValue::Bool(true)), "true");
        assert_eq!(js_string(&JsonValue::Int(42)), "42");
        assert_eq!(js_string(&JsonValue::Int(-7)), "-7");
        assert_eq!(js_string(&JsonValue::from("abc")), "abc");
        assert_eq!(js_string_undefined(None), "undefined");
    }
}

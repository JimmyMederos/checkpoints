//! The small ECMAScript-value shims this crate needs.
//!
//! `checkpoint-history` carries the full set crate-private; this crate
//! re-implements only the coercions it consumes
//! rather than growing a shared internal crate. These are display/label
//! coercions only — all identity bytes flow through `checkpoint-format`'s
//! canonical writer, so the "one escaping table" rule is untouched: wherever
//! a string must be JSON-rendered this crate calls
//! `checkpoint_format::stringify_json` on the leaf.

use checkpoint_format::JsonValue;

pub use checkpoint_format::js::js_field as field;

/// ECMAScript `String(x)`, for `String(at)` in receipt sentences.
pub fn js_string(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => "null".to_string(),
        JsonValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        // String(n) for a safe integer is plain decimal; i64 matches inside
        // that range (see "Canonical JSON" in the format docs).
        JsonValue::Int(n) => checkpoint_format::parse::js_number_to_string(*n as f64),
        JsonValue::ApiNumber(n) => checkpoint_format::parse::js_number_to_string(n.get()),
        JsonValue::Str(s) => s.clone(),
        // Array join / "[object Object]": kept so the coercion is total rather
        // than panicking on a hostile receipt.
        JsonValue::Array(items) => items.iter().map(js_string).collect::<Vec<_>>().join(","),
        JsonValue::Object(_) => "[object Object]".to_string(),
    }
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
    }
}

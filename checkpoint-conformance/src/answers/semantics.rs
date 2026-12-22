//! ECMAScript scalar and calendar semantics.

use checkpoint_format::value::JsonValue;

pub(super) fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// ECMAScript truthiness (`Boolean(x)`).
pub(super) fn truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::Int(n) => *n != 0,
        JsonValue::ApiNumber(n) => n.get() != 0.0,
        JsonValue::Str(s) => !s.is_empty(),
        JsonValue::Array(_) | JsonValue::Object(_) => true,
    }
}

/// UTF-16 code-unit order (the ECMAScript default string comparator).
pub(super) fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

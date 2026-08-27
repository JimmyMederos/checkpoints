//! JavaScript scalar semantics over the persisted [`JsonValue`] model.
//!
//! These functions name the precise ECMA-262 operation they reproduce. They
//! are deliberately not a general runtime shim: containers have only the
//! behavior needed by the frozen checkpoint engine, and identity-sensitive
//! object operations remain with their domain owner.

use crate::parse::js_number_to_string;
use crate::JsonValue;

/// JavaScript `String(value)` and template interpolation for a present value.
pub fn js_string(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => "null".to_string(),
        JsonValue::Bool(value) => value.to_string(),
        JsonValue::Int(value) => js_number_to_string(*value as f64),
        JsonValue::Str(value) => value.clone(),
        JsonValue::Array(entries) => entries
            .iter()
            .map(|entry| match entry {
                JsonValue::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        JsonValue::Object(_) => "[object Object]".to_string(),
    }
}

/// JavaScript `String(value)` where `None` represents `undefined`.
pub fn js_string_or_undefined(value: Option<&JsonValue>) -> String {
    value
        .map(js_string)
        .unwrap_or_else(|| "undefined".to_string())
}

/// JavaScript `Boolean(value)` for a present persisted value.
pub fn js_truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(value) => *value,
        JsonValue::Int(value) => *value != 0,
        JsonValue::Str(value) => !value.is_empty(),
        JsonValue::Array(_) | JsonValue::Object(_) => true,
    }
}

/// JavaScript `Boolean(value)` where `None` represents `undefined`.
pub fn js_truthy_or_undefined(value: Option<&JsonValue>) -> bool {
    value.is_some_and(js_truthy)
}

/// JavaScript strict equality for the persisted scalar model.
///
/// Containers are reference values in JavaScript. Separately parsed
/// containers therefore never compare equal through this value-only seam.
pub fn js_strict_eq(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Null, JsonValue::Null) => true,
        (JsonValue::Bool(left), JsonValue::Bool(right)) => left == right,
        (JsonValue::Int(left), JsonValue::Int(right)) => left == right,
        (JsonValue::Str(left), JsonValue::Str(right)) => left == right,
        _ => false,
    }
}

/// JavaScript optional chaining on a plain JSON object.
pub fn js_field<'value>(value: &'value JsonValue, key: &str) -> Option<&'value JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsonObject;

    #[test]
    fn string_coercion_pins_scalars_containers_and_undefined() {
        assert_eq!(js_string(&JsonValue::Null), "null");
        assert_eq!(js_string(&JsonValue::Bool(true)), "true");
        assert_eq!(js_string(&JsonValue::Int(42)), "42");
        assert_eq!(js_string(&JsonValue::from("x")), "x");
        assert_eq!(
            js_string(&JsonValue::Array(vec![
                JsonValue::Int(1),
                JsonValue::Null,
                JsonValue::from("x"),
            ])),
            "1,,x"
        );
        assert_eq!(
            js_string(&JsonValue::Object(JsonObject::new())),
            "[object Object]"
        );
        assert_eq!(js_string_or_undefined(None), "undefined");
    }

    #[test]
    fn boolean_and_strict_equality_pin_container_behavior() {
        assert!(!js_truthy(&JsonValue::Null));
        assert!(!js_truthy(&JsonValue::Int(0)));
        assert!(js_truthy(&JsonValue::Array(Vec::new())));
        assert!(!js_truthy_or_undefined(None));
        assert!(js_strict_eq(&JsonValue::Int(1), &JsonValue::Int(1)));
        assert!(!js_strict_eq(&JsonValue::Int(1), &JsonValue::from("1")));
        assert!(!js_strict_eq(
            &JsonValue::Array(Vec::new()),
            &JsonValue::Array(Vec::new())
        ));
    }
}

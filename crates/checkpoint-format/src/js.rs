//! ECMAScript scalar semantics over the persisted [`JsonValue`] model.
//!
//! Some persisted facts (ids derived from `schema_version`, diagnostic
//! spellings in refusal messages) are defined in terms of ECMAScript
//! conversions, so the format reproduces them. These functions name the
//! precise ECMA-262 operation they reproduce. They
//! are deliberately not a general runtime shim: containers have only the
//! behavior needed by the format, and identity-sensitive
//! object operations remain with their domain owner.

use crate::parse::js_number_to_string;
use crate::JsonValue;

/// JavaScript `String(value)` and template interpolation for a present value.
pub fn js_string(value: &JsonValue) -> String {
    js_string_with(value, false)
}

/// ECMAScript `String(value)` after an integer has passed through the
/// Number-valued JSON boundary.
///
/// This differs from [`js_string`] only for directly constructed integers
/// outside ECMAScript's safe range. History and CLI model that
/// boundary through `f64`; public format/CAS APIs preserved exact Rust `i64`
/// diagnostic text. Both observable contracts remain explicit.
pub fn js_string_via_number(value: &JsonValue) -> String {
    js_string_with(value, true)
}

fn js_string_with(value: &JsonValue, via_number: bool) -> String {
    match value {
        JsonValue::Null => "null".to_string(),
        JsonValue::Bool(value) => value.to_string(),
        JsonValue::Int(value) if via_number => js_number_to_string(*value as f64),
        JsonValue::Int(value) => value.to_string(),
        JsonValue::ApiNumber(value) => js_number_to_string(value.get()),
        JsonValue::Str(value) => value.clone(),
        JsonValue::Array(entries) => entries
            .iter()
            .map(|entry| match entry {
                JsonValue::Null => String::new(),
                other => js_string_with(other, via_number),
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
        JsonValue::ApiNumber(value) => value.get() != 0.0,
        JsonValue::Str(value) => !value.is_empty(),
        JsonValue::Array(_) | JsonValue::Object(_) => true,
    }
}

/// JavaScript `Boolean(value)` where `None` represents `undefined`.
pub fn js_truthy_or_undefined(value: Option<&JsonValue>) -> bool {
    value.is_some_and(js_truthy)
}

/// JavaScript strict equality for the persisted value model.
///
/// Containers compare by reference identity: the same borrowed value equals
/// itself, while separately parsed or constructed containers do not.
pub fn js_strict_eq(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Null, JsonValue::Null) => true,
        (JsonValue::Bool(left), JsonValue::Bool(right)) => left == right,
        (JsonValue::Int(left), JsonValue::Int(right)) => left == right,
        (JsonValue::Int(left), JsonValue::ApiNumber(right)) => (*left as f64) == right.get(),
        (JsonValue::ApiNumber(left), JsonValue::Int(right)) => left.get() == (*right as f64),
        (JsonValue::ApiNumber(left), JsonValue::ApiNumber(right)) => left == right,
        (JsonValue::Str(left), JsonValue::Str(right)) => left == right,
        (JsonValue::Array(_), JsonValue::Array(_))
        | (JsonValue::Object(_), JsonValue::Object(_)) => std::ptr::eq(left, right),
        _ => false,
    }
}

/// The pre-motion parsed-value comparison used by history and CLI.
///
/// Scalars follow `===`; containers are always treated as separately parsed
/// values and therefore unequal, even when a caller aliases one Rust value.
pub fn js_scalar_strict_eq(left: &JsonValue, right: &JsonValue) -> bool {
    !matches!(left, JsonValue::Array(_) | JsonValue::Object(_)) && js_strict_eq(left, right)
}

/// JavaScript optional chaining on a plain JSON object.
pub fn js_field<'value>(value: &'value JsonValue, key: &str) -> Option<&'value JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ApiNumber, JsonObject};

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
        assert_eq!(
            js_string(&JsonValue::Int(9_007_199_254_740_993)),
            "9007199254740993"
        );
        assert_eq!(
            js_string_via_number(&JsonValue::Int(9_007_199_254_740_993)),
            "9007199254740992"
        );
    }

    #[test]
    fn boolean_and_strict_equality_pin_container_behavior() {
        assert!(!js_truthy(&JsonValue::Null));
        assert!(!js_truthy(&JsonValue::Int(0)));
        assert!(js_truthy(&JsonValue::Array(Vec::new())));
        assert!(!js_truthy_or_undefined(None));
        assert!(js_strict_eq(&JsonValue::Int(1), &JsonValue::Int(1)));
        let one = JsonValue::ApiNumber(ApiNumber::finite(1.0).unwrap());
        assert!(js_strict_eq(&JsonValue::Int(1), &one));
        assert!(js_strict_eq(&one, &JsonValue::Int(1)));
        let rounded = JsonValue::ApiNumber(ApiNumber::from_u64(9_007_199_254_740_993));
        assert!(js_strict_eq(
            &JsonValue::Int(9_007_199_254_740_993),
            &rounded
        ));
        assert!(js_strict_eq(
            &rounded,
            &JsonValue::Int(9_007_199_254_740_993)
        ));
        assert!(!js_strict_eq(
            &JsonValue::Int(1),
            &JsonValue::ApiNumber(ApiNumber::finite(1.5).unwrap())
        ));
        assert!(!js_strict_eq(&JsonValue::Int(1), &JsonValue::from("1")));
        let same = JsonValue::Array(Vec::new());
        assert!(js_strict_eq(&same, &same));
        assert!(!js_strict_eq(
            &JsonValue::Array(Vec::new()),
            &JsonValue::Array(Vec::new())
        ));
        assert!(!js_scalar_strict_eq(&same, &same));
    }
}

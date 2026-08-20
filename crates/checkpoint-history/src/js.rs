//! JS value coercions — the exact ECMA-262 behaviors the ported algorithms
//! rely on when they handle UNVALIDATED stored data: `String()` coercion,
//! truthiness, strict equality, `Object.keys`, `?.` field access,
//! SameValueZero map keys, `Math.round`/`Math.max`, and `slice(-limit)`.
//! Crate-private: a JS runtime shim is not public API. Each helper names the
//! JS construct it ports.
//!
//! Number rendering is `checkpoint_format::parse::js_number_to_string`
//! directly (its `n == k` plain-integer case is fixed; lane D owns it).

use checkpoint_format::error::refusal;
use checkpoint_format::parse::js_number_to_string;
use checkpoint_format::{JsonObject, JsonValue};

use crate::error::Error;
use crate::text::utf16_cmp;

/// JS `String(v)` / template-literal `${v}` for the persisted value model.
pub(crate) fn js_string(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => "null".to_string(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Int(n) => js_number_to_string(*n as f64),
        JsonValue::Str(s) => s.clone(),
        // String([a, b]) === "a,b"; null/undefined elements render "".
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

/// Sort exactly like JS default `.sort()`: every element is first converted
/// with `String(v)`, then compared by UTF-16 code unit.
pub(crate) fn js_default_sort(values: &mut [JsonValue]) {
    values.sort_by(|a, b| utf16_cmp(&js_string(a), &js_string(b)));
}

/// JS truthiness (`Boolean(v)`).
pub(crate) fn js_truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::Int(n) => *n != 0,
        JsonValue::Str(s) => !s.is_empty(),
        JsonValue::Array(_) | JsonValue::Object(_) => true,
    }
}

/// JS strict equality `===` for the persisted value model. Arrays/objects
/// compare by identity in JS; two separately-parsed equal documents are NOT
/// `===`, and none of the ported algorithms compare containers, so containers
/// are always unequal here.
pub(crate) fn js_strict_eq(a: &JsonValue, b: &JsonValue) -> bool {
    match (a, b) {
        (JsonValue::Null, JsonValue::Null) => true,
        (JsonValue::Bool(x), JsonValue::Bool(y)) => x == y,
        (JsonValue::Int(x), JsonValue::Int(y)) => x == y,
        (JsonValue::Str(x), JsonValue::Str(y)) => x == y,
        _ => false,
    }
}

/// JS `Object.keys(v)`: own enumerable keys of an object; a STRING's indices
/// (as decimal strings, by UTF-16 code unit); anything else `[]`.
/// (`record.lanes ?? {}` then `Object.keys(...)` in `graph.mjs`/`store.mjs`.)
pub(crate) fn js_object_keys(value: &JsonValue) -> Vec<String> {
    match value {
        JsonValue::Object(object) => object.keys().map(str::to_string).collect(),
        JsonValue::Str(s) => (0..s.encode_utf16().count())
            .map(|index| index.to_string())
            .collect(),
        _ => Vec::new(),
    }
}

/// `value?.field` with JS semantics: field access on a non-object primitive
/// yields `undefined` (here `None`), never throws.
pub(crate) fn js_field<'v>(value: &'v JsonValue, key: &str) -> Option<&'v JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// The key under which a JS `Map`/`Set` would store this value
/// (SameValueZero), encoded so distinct JS values never collide. Uses the
/// canonical encoding, which is injective over the persisted value model —
/// with one recorded divergence: JS keys objects by IDENTITY (two equal
/// objects are distinct keys), and this keys them by value. Only observable
/// for hand-crafted stores whose record `parents` carry arrays/objects.
pub(crate) fn js_map_key(value: &JsonValue) -> Result<String, Error> {
    Ok(checkpoint_format::canonicalize(value)?)
}

/// JS `Math.round`: `floor(x + 0.5)` — half toward +Infinity, NaN stays NaN.
/// (Rust `f64::round` halves AWAY from zero; they differ on negative halves.)
pub(crate) fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// JS `Math.max(a, b)`: NaN in, NaN out (Rust `f64::max` discards NaN).
pub(crate) fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

/// JS `arr.slice(-limit)`: the last `limit` elements, with JS's exact edge
/// behavior — `slice(-0)`/`slice(0)` keep everything, and a NEGATIVE limit
/// (so a positive argument to slice) drops that many from the front.
pub(crate) fn js_slice_neg_limit_start(len: usize, limit: i64) -> usize {
    if limit >= 0 {
        len.saturating_sub(limit as usize)
    } else {
        len.min(limit.unsigned_abs() as usize)
    }
}

/// The record `parents[0] ?? null` expression with full JS value semantics:
/// an array yields its first element (or null), a STRING indexes its first
/// UTF-16 code unit (`"abc"[0] === "a"` — reachable only on hand-crafted
/// records), anything else is null. Verified records constrain nothing about
/// `parents`, so the walks must not assume an array.
pub(crate) fn first_parent_js(record: &JsonObject) -> Option<JsonValue> {
    match record.get("parents") {
        Some(JsonValue::Array(parents)) => parents.first().cloned(),
        Some(JsonValue::Str(s)) => s
            .encode_utf16()
            .next()
            .and_then(|unit| char::from_u32(u32::from(unit)))
            .map(|c| JsonValue::Str(c.to_string())),
        _ => None,
    }
}

/// `refuse("record/bad-id", ...)` — the `#pathFor` id gate from
/// `records.mjs`, shared by every record read path. The JS regex test coerces
/// non-strings (`/…/.test(5)` tests `"5"`), so any non-64-lowercase-hex value
/// lands here.
pub(crate) fn bad_id(id: &JsonValue) -> Error {
    refusal(
        "record/bad-id",
        format!("not a checkpoint id: {}", js_string(id)),
        JsonObject::from([("id", id.clone())]),
    )
    .into()
}

/// Validate the pinned record-id shape, returning the string.
pub(crate) fn checked_record_id(id: &JsonValue) -> Result<&str, Error> {
    match id {
        JsonValue::Str(s)
            if s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
        {
            Ok(s)
        }
        other => Err(bad_id(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> JsonValue {
        JsonValue::from(v)
    }

    #[test]
    fn default_sort_uses_utf16() {
        let mut values = vec![s("b"), s("\u{e000}"), s("\u{1f600}"), s("a")];
        js_default_sort(&mut values);
        let got: Vec<&str> = values.iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(got, vec!["a", "b", "\u{1f600}", "\u{e000}"]);
    }

    #[test]
    fn js_string_renders_like_js() {
        assert_eq!(js_string(&JsonValue::Null), "null");
        assert_eq!(js_string(&JsonValue::Bool(true)), "true");
        assert_eq!(js_string(&JsonValue::Int(42)), "42");
        assert_eq!(js_string(&s("x")), "x");
        assert_eq!(
            js_string(&JsonValue::Array(vec![JsonValue::Int(1), JsonValue::Null])),
            "1,"
        );
        assert_eq!(
            js_string(&JsonValue::Object(JsonObject::new())),
            "[object Object]"
        );
    }

    #[test]
    fn number_rendering_matches_js() {
        // Pins `checkpoint_format::parse::js_number_to_string` at the use
        // site (lane D owns it; the n == k plain-integer case once rendered
        // "42." — fixed at eada6371, kept pinned here).
        assert_eq!(js_number_to_string(42.0), "42");
        assert_eq!(js_number_to_string(5.0), "5");
        assert_eq!(js_number_to_string(0.0), "0");
        assert_eq!(js_number_to_string(-7.0), "-7");
        assert_eq!(
            js_number_to_string(9_007_199_254_740_991.0),
            "9007199254740991"
        );
        assert_eq!(js_number_to_string(0.1), "0.1");
        assert_eq!(js_number_to_string(1e21), "1e+21");
        assert_eq!(js_number_to_string(f64::NAN), "NaN");
        assert_eq!(js_number_to_string(f64::INFINITY), "Infinity");
    }

    #[test]
    fn js_truthy_matches_js() {
        assert!(!js_truthy(&JsonValue::Null));
        assert!(!js_truthy(&JsonValue::Bool(false)));
        assert!(!js_truthy(&JsonValue::Int(0)));
        assert!(!js_truthy(&s("")));
        assert!(js_truthy(&JsonValue::Int(-1)));
        assert!(js_truthy(&s("false")));
        assert!(js_truthy(&JsonValue::Array(vec![])));
        assert!(js_truthy(&JsonValue::Object(JsonObject::new())));
    }

    #[test]
    fn js_strict_eq_has_no_coercion() {
        assert!(js_strict_eq(&JsonValue::Int(1), &JsonValue::Int(1)));
        assert!(!js_strict_eq(&JsonValue::Int(1), &s("1")));
        assert!(!js_strict_eq(&JsonValue::Null, &JsonValue::Bool(false)));
        assert!(!js_strict_eq(
            &JsonValue::Array(vec![]),
            &JsonValue::Array(vec![])
        )); // reference equality
    }

    #[test]
    fn map_key_is_canonical_text_identity() {
        // SameValueZero for the reachable key types: strings by value,
        // numbers by value (no -0 in the integer-only model). The key IS the
        // canonical encoding, which is injective over the value model.
        assert_eq!(js_map_key(&s("a")).unwrap(), "\"a\"");
        assert_eq!(js_map_key(&JsonValue::Int(5)).unwrap(), "5");
        assert_ne!(
            js_map_key(&s("5")).unwrap(),
            js_map_key(&JsonValue::Int(5)).unwrap()
        );
    }

    #[test]
    fn js_round_is_half_toward_positive_infinity() {
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(js_round(-2.5), -2.0); // NOT away-from-zero
        assert_eq!(js_round(0.4), 0.0);
        assert!(js_round(f64::NAN).is_nan());
    }

    #[test]
    fn js_max_keeps_nan() {
        assert!(js_max(0.0, f64::NAN).is_nan());
        assert_eq!(js_max(0.0, 5.0), 5.0);
    }

    #[test]
    fn slice_neg_limit_start_matches_js() {
        // entries.slice(-limit): the start index JS computes.
        assert_eq!(js_slice_neg_limit_start(3, 10), 0);
        assert_eq!(js_slice_neg_limit_start(10, 3), 7);
        assert_eq!(js_slice_neg_limit_start(0, 3), 0);
    }

    #[test]
    fn first_parent_has_js_value_semantics() {
        let record = JsonObject::from([("parents", JsonValue::Array(vec![s("aaa"), s("bbb")]))]);
        assert_eq!(first_parent_js(&record), Some(s("aaa")));
        let empty = JsonObject::from([("parents", JsonValue::Array(vec![]))]);
        assert_eq!(first_parent_js(&empty), None); // JS: undefined ?? null
        let absent = JsonObject::new();
        assert_eq!(first_parent_js(&absent), None);
        // A string parents indexes its first UTF-16 unit.
        let weird = JsonObject::from([("parents", s("xyz"))]);
        assert_eq!(first_parent_js(&weird), Some(s("x")));
        let null = JsonObject::from([("parents", JsonValue::Null)]);
        assert_eq!(first_parent_js(&null), None);
    }

    #[test]
    fn checked_record_id_gates_shape() {
        let good = s(&"a".repeat(64));
        assert!(checked_record_id(&good).is_ok());
        for bad in [
            s(&"a".repeat(63)),
            s(&"g".repeat(64)),
            s(&"A".repeat(64)),
            JsonValue::Int(5),
        ] {
            let err = checked_record_id(&bad).unwrap_err();
            assert_eq!(err.code_string(), "record/bad-id");
        }
    }
}

//! Canonical JSON — byte-exact port of `canonical.mjs`.
//!
//! One encoding, no choices: UTF-8 JSON, no insignificant whitespace, object
//! keys sorted by UTF-16 code unit (JS `Array.prototype.sort` default), JS
//! `JSON.stringify`-exact string escaping, integers only in the safe range.
//!
//! The JS raises four refusal codes from `encodeValue`. Here:
//! - `canonical/non-integer` — unreachable through this module (the value
//!   model has no float); the *parser* raises it instead, at the same point
//!   in the read pipeline and with the same code, message, and detail.
//! - `canonical/unsafe-integer` — raised here for a directly-constructed
//!   `Int` outside |n| ≤ 2^53−1, and by the parser for literals that land
//!   outside the range.
//! - `canonical/undefined` / `canonical/unsupported-type` — unrepresentable
//!   in the Rust value model.
//! - `canonical/api-number` — Rust-only boundary refusal for the finite
//!   machine-output number that is deliberately non-persistable.

use sha2::{Digest, Sha256};

use crate::error::{refusal, CheckpointError};
use crate::parse::MAX_DEPTH;
use crate::value::{JsonObject, JsonValue};

/// `Number.MAX_SAFE_INTEGER`: the inclusive bound for canonical integers.
pub const SAFE_INTEGER_ABS_MAX_I64: i64 = 9_007_199_254_740_991; // 2^53 − 1

/// Canonical JSON text for `value` (`canonicalize` in `canonical.mjs`).
pub fn canonicalize(value: &JsonValue) -> Result<String, CheckpointError> {
    let mut out = String::new();
    encode_value(value, true, false, &mut out)?;
    Ok(out)
}

/// Byte-exact JS `JSON.stringify(value)` — INSERTION ORDER PRESERVED, no
/// key sort. This is the serializer for measurements, not addresses:
/// `budget.mjs` `exactBytes`/`sealBudget` measure `Buffer.byteLength(JSON.stringify(...))`,
/// and a sorted rendering would measure different bytes whenever insertion
/// order differs from sorted order.
///
/// Shares the string-escaping table and integer discipline with
/// [`canonicalize`] (one implementation, one owner — lanes must not grow a
/// second copy).
///
/// Observable-behavior notes:
/// - **undefined is unrepresentable.** JS `JSON.stringify` DROPS an
///   undefined object value and emits `null` for an undefined array entry —
///   but the inputs the engine actually stringifies (budget payloads, log
///   records) are plain parsed-JSON values, where undefined cannot occur.
///   `JsonValue` has no undefined variant, so that JS behavior is
///   unreachable here and needs no code.
/// - **Persisted non-integer numbers are unrepresentable.** The parser refuses
///   them with `canonical/non-integer`. A hand-built API-only number is also
///   refused here, with `canonical/api-number`.
/// - A hand-built `Int` outside the safe range is refused with
///   `canonical/unsafe-integer`, same as canonicalize. (Strictly, JS
///   `JSON.stringify` would render it; no value that reaches the engine's
///   stringify call sites can be out of range, so the disciplines agree on
///   every observable input.)
pub fn stringify_json(value: &JsonValue) -> Result<String, CheckpointError> {
    let mut out = String::new();
    encode_value(value, false, false, &mut out)?;
    Ok(out)
}

/// Compact insertion-ordered JSON for an API response.
///
/// Unlike [`stringify_json`], this admits finite [`crate::ApiNumber`] leaves
/// and renders them with JavaScript `Number` spelling. It is never used for
/// canonical entity bytes; those paths continue to reject API numbers. The
/// named [`stringify_plain_json`] alias is the only persisted plain-receipt
/// door.
pub fn stringify_api_json(value: &JsonValue) -> Result<String, CheckpointError> {
    let mut out = String::new();
    encode_value(value, false, true, &mut out)?;
    Ok(out)
}

/// Compact insertion-ordered JSON for the format-owned plain-JSON boundary.
///
/// This is the writer paired with [`crate::parse_plain_json`]. It admits
/// finite [`crate::ApiNumber`] leaves only for GC receipt and API contexts;
/// canonical entity writers remain unchanged and reject them.
pub fn stringify_plain_json(value: &JsonValue) -> Result<String, CheckpointError> {
    stringify_api_json(value)
}

/// Canonical UTF-8 bytes for `value` (`canonicalBytes`).
pub fn canonical_bytes(value: &JsonValue) -> Result<Vec<u8>, CheckpointError> {
    Ok(canonicalize(value)?.into_bytes())
}

/// Lowercase hex sha256 of `bytes` (`sha256Hex`).
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Lowercase hex sha256 over the canonical encoding of `value`
/// (`hashCanonical`).
pub fn hash_canonical(value: &JsonValue) -> Result<String, CheckpointError> {
    Ok(sha256_hex(&canonical_bytes(value)?))
}

/// A shallow copy of `object` without the listed keys (`omit` in
/// `canonical.mjs`).
pub fn omit(object: &JsonObject, keys: &[&str]) -> JsonObject {
    let mut out = JsonObject::new();
    for (key, value) in object.iter() {
        if !keys.contains(&key) {
            out.set(key, value.clone());
        }
    }
    out
}

/// Encode `value` onto `out`.
///
/// Iterative, with an explicit heap stack (ruling R-8): the parser refuses
/// past `MAX_DEPTH`, but a hand-built value can be arbitrarily deep, and
/// native recursion would overflow a small thread stack before the
/// `canonical/too-deep` refusal could fire. Refusal codes, messages, and
/// `path` details are byte-identical to the recursive version.
fn encode_value(
    value: &JsonValue,
    sort_keys: bool,
    allow_api_numbers: bool,
    out: &mut String,
) -> Result<(), CheckpointError> {
    /// One open container: its remaining children plus the `path.len()` it
    /// opened at. A child's path suffix is appended after the mark and
    /// truncated back to it when the child completes — the same path
    /// discipline the recursive encoder's `{path}[{index}]` / `{path}.{key}`
    /// formatting produced.
    struct Open<'a> {
        mark: usize,
        frame: Frame<'a>,
    }

    enum Frame<'a> {
        Array {
            rest: std::slice::Iter<'a, JsonValue>,
            next_index: usize,
        },
        Object {
            /// Entries in emit order (UTF-16 sorted iff `sort_keys`).
            entries: Vec<(&'a str, &'a JsonValue)>,
            next: usize,
        },
    }

    let mut stack: Vec<Open> = Vec::new();
    let mut path = String::from("$");
    let mut current = value;

    'descend: loop {
        // The depth of `current` is the number of open containers above it.
        if stack.len() > MAX_DEPTH {
            // A value this deep can only be built by hand (the parser
            // refuses first); refuse rather than recurse without bound.
            return Err(refusal(
                "canonical/too-deep",
                format!("canonical encoding refuses nesting deeper than {MAX_DEPTH} at {path}"),
                JsonObject::from([
                    ("path", JsonValue::from(path.as_str())),
                    ("max_depth", JsonValue::Int(MAX_DEPTH as i64)),
                ]),
            ));
        }
        match current {
            JsonValue::Null => out.push_str("null"),
            JsonValue::Bool(true) => out.push_str("true"),
            JsonValue::Bool(false) => out.push_str("false"),
            JsonValue::Int(n) => {
                if n.unsigned_abs() > SAFE_INTEGER_ABS_MAX_I64 as u64 {
                    return Err(refusal(
                        "canonical/unsafe-integer",
                        format!("canonical encoding refuses an unsafe integer at {path}"),
                        JsonObject::from([
                            ("path", JsonValue::from(path.as_str())),
                            ("value", JsonValue::from(n.to_string())),
                        ]),
                    ));
                }
                out.push_str(&n.to_string());
            }
            JsonValue::ApiNumber(number) => {
                if allow_api_numbers {
                    out.push_str(&crate::parse::js_number_to_string(number.get()));
                } else {
                    return Err(refusal(
                        "canonical/api-number",
                        format!("canonical encoding refuses an API-only number at {path}"),
                        JsonObject::from([
                            ("path", JsonValue::from(path.as_str())),
                            (
                                "value",
                                JsonValue::from(crate::parse::js_number_to_string(number.get())),
                            ),
                        ]),
                    ));
                }
            }
            JsonValue::Str(s) => write_json_string(s, out),
            JsonValue::Array(entries) => {
                out.push('[');
                let mut rest = entries.iter();
                // The first element is descended into directly; `rest` is
                // advanced past it so the climb continues at element 1.
                if let Some(first) = rest.next() {
                    let mark = path.len();
                    path.push_str("[0]");
                    stack.push(Open {
                        mark,
                        frame: Frame::Array {
                            rest,
                            next_index: 1,
                        },
                    });
                    current = first;
                    continue 'descend;
                }
                out.push(']');
            }
            JsonValue::Object(object) => {
                // sort_keys = canonicalize: the sort IS the canon, UTF-16 code
                // unit order, NOT byte order. They differ whenever an astral key
                // (UTF-16 lead surrogate in D800–DBFF) competes with a BMP key
                // at or above U+E000 — and only then; UTF-8 byte order equals
                // code-point order, which agrees with UTF-16 order everywhere
                // else.
                // sort_keys = stringify_json: JS JSON.stringify emits keys in
                // insertion order, so the entries are used as-is.
                let entries: Vec<(&str, &JsonValue)> = if sort_keys {
                    let mut entries: Vec<(&str, &JsonValue)> = object.iter().collect();
                    entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
                    entries
                } else {
                    object.iter().collect()
                };
                out.push('{');
                if let Some(&(key, entry)) = entries.first() {
                    write_json_string(key, out);
                    out.push(':');
                    let mark = path.len();
                    path.push('.');
                    path.push_str(key);
                    stack.push(Open {
                        mark,
                        frame: Frame::Object { entries, next: 1 },
                    });
                    current = entry;
                    continue 'descend;
                }
                out.push('}');
            }
        }

        // The value at `current` is complete: climb. Truncate the path to
        // the parent's mark, then either descend into the next sibling or
        // close the parent container and climb again.
        loop {
            let Some(open) = stack.last_mut() else {
                return Ok(());
            };
            path.truncate(open.mark);
            match &mut open.frame {
                Frame::Array { rest, next_index } => match rest.next() {
                    Some(child) => {
                        out.push(',');
                        path.push('[');
                        path.push_str(&next_index.to_string());
                        path.push(']');
                        *next_index += 1;
                        current = child;
                        continue 'descend;
                    }
                    None => {
                        out.push(']');
                        stack.pop();
                    }
                },
                Frame::Object { entries, next } => {
                    if let Some(&(key, entry)) = entries.get(*next) {
                        out.push(',');
                        write_json_string(key, out);
                        out.push(':');
                        path.push('.');
                        path.push_str(key);
                        *next += 1;
                        current = entry;
                        continue 'descend;
                    }
                    out.push('}');
                    stack.pop();
                }
            }
        }
    }
}

/// Append the JS `JSON.stringify` escaping of `s`: `"` and `\` escaped;
/// control chars below U+0020 as `\b \f \n \r \t` or `\u00XX` (lowercase
/// hex); EVERYTHING else raw UTF-8, including U+2028 and U+2029 (which JS
/// emits unescaped in string literals since ES2019).
pub(crate) fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse_json;

    fn canon(text: &str) -> String {
        canonicalize(&parse_json(text).unwrap()).unwrap()
    }

    fn obj(entries: &[(&str, JsonValue)]) -> JsonValue {
        let mut object = JsonObject::new();
        for (key, value) in entries {
            object.set(*key, value.clone());
        }
        JsonValue::Object(object)
    }

    #[test]
    fn scalars_render() {
        assert_eq!(canon("null"), "null");
        assert_eq!(canon("true"), "true");
        assert_eq!(canon("42"), "42");
        assert_eq!(canon("-9007199254740991"), "-9007199254740991");
        assert_eq!(canon(r#""hi""#), r#""hi""#);
    }

    #[test]
    fn containers_render_compactly() {
        assert_eq!(canon("[1, null, [true]]"), "[1,null,[true]]");
        assert_eq!(canon("{}"), "{}");
        assert_eq!(canon("[]"), "[]");
        assert_eq!(
            canon(r#"{"b":1,"a":{"d":4,"c":3}}"#),
            r#"{"a":{"c":3,"d":4},"b":1}"#
        );
    }

    #[test]
    fn keys_sort_by_utf16_not_bytes() {
        // THE distinguishing case: an astral key (UTF-16 lead surrogate
        // D83D) sorts BEFORE a BMP key at U+E000, while UTF-8 byte order
        // (== code-point order) puts U+1F600 AFTER U+E000.
        let value = obj(&[
            ("\u{E000}", JsonValue::Int(1)),
            ("\u{1F600}", JsonValue::Int(2)),
            ("z", JsonValue::Int(3)),
        ]);
        assert_eq!(
            canonicalize(&value).unwrap(),
            "{\"z\":3,\"\u{1F600}\":2,\"\u{E000}\":1}"
        );
        // Sanity: plain ASCII and é/z (both orders agree here — byte order
        // is NOT distinguished by "é" vs "z", the oracle pins the rest).
        assert_eq!(canon(r#"{"é":1,"z":2,"a":3}"#), "{\"a\":3,\"z\":2,\"é\":1}");
        assert_eq!(
            canon("{\"中\":4,\"😀\":5,\"é\":6}"),
            "{\"é\":6,\"中\":4,\"😀\":5}"
        );
    }

    #[test]
    fn string_escaping_is_json_stringify_exact() {
        assert_eq!(canon(r#""a\"b\\c""#), r#""a\"b\\c""#);
        // Named control escapes.
        assert_eq!(
            canonicalize(&JsonValue::from("\u{8}\u{9}\u{a}\u{c}\u{d}")).unwrap(),
            r#""\b\t\n\f\r""#
        );
        // Other control chars: \u00XX lowercase.
        assert_eq!(
            canonicalize(&JsonValue::from("\u{0}\u{1}\u{1f}")).unwrap(),
            "\"\\u0000\\u0001\\u001f\""
        );
        // U+2028 / U+2029 raw, and non-ASCII raw UTF-8.
        assert_eq!(
            canonicalize(&JsonValue::from("a\u{2028}b\u{2029}c")).unwrap(),
            "\"a\u{2028}b\u{2029}c\""
        );
        assert_eq!(
            canonicalize(&JsonValue::from("é中😀")).unwrap(),
            "\"é中😀\""
        );
        // DEL and C1 controls are NOT escaped by JSON.stringify.
        assert_eq!(
            canonicalize(&JsonValue::from("\u{7f}\u{85}")).unwrap(),
            "\"\u{7f}\u{85}\""
        );
    }

    #[test]
    fn unsafe_integers_refuse_at_canonicalize() {
        let err = canonicalize(&JsonValue::Int(SAFE_INTEGER_ABS_MAX_I64 + 1)).unwrap_err();
        assert_eq!(err.code, "canonical/unsafe-integer");
        assert_eq!(
            err.detail.get("value"),
            Some(&JsonValue::from("9007199254740992"))
        );
        let err = canonicalize(&JsonValue::Int(i64::MIN)).unwrap_err();
        assert_eq!(err.code, "canonical/unsafe-integer");
        assert!(canonicalize(&JsonValue::Int(SAFE_INTEGER_ABS_MAX_I64)).is_ok());
        assert!(canonicalize(&JsonValue::Int(-SAFE_INTEGER_ABS_MAX_I64)).is_ok());
    }

    #[test]
    fn depth_bound_applies_to_hand_built_values() {
        let mut value = JsonValue::Int(1);
        for _ in 0..MAX_DEPTH {
            value = JsonValue::Array(vec![value]);
        }
        assert!(canonicalize(&value).is_ok());
        value = JsonValue::Array(vec![value]);
        assert_eq!(canonicalize(&value).unwrap_err().code, "canonical/too-deep");
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        // sha256("") and sha256("abc"), well-known vectors.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn omit_drops_listed_keys() {
        let object = JsonObject::from([
            ("a", JsonValue::Int(1)),
            ("id", JsonValue::from("x")),
            ("b", JsonValue::Int(2)),
        ]);
        let omitted = omit(&object, &["id"]);
        assert_eq!(omitted.len(), 2);
        assert!(!omitted.contains_key("id"));
    }

    #[test]
    fn stringify_preserves_insertion_order() {
        // THE distinction from canonicalize: no key sort.
        assert_eq!(canon(r#"{"b":1,"a":2}"#), r#"{"a":2,"b":1}"#);
        let value = parse_json(r#"{"b":1,"a":2}"#).unwrap();
        assert_eq!(stringify_json(&value).unwrap(), r#"{"b":1,"a":2}"#);
        // Nested: order preserved at every level.
        let value = parse_json(r#"{"z":{"b":[1,{"y":null,"x":true}],"a":{}},"a":[]}"#).unwrap();
        assert_eq!(
            stringify_json(&value).unwrap(),
            r#"{"z":{"b":[1,{"y":null,"x":true}],"a":{}},"a":[]}"#
        );
    }

    #[test]
    fn stringify_shares_the_escaping_and_integer_discipline() {
        // Same JSON.stringify escaping table as canonicalize.
        let value = JsonValue::from("a\"b\\c\u{1}\u{1f}\u{2028}é😀");
        assert_eq!(
            stringify_json(&value).unwrap(),
            canonicalize(&value).unwrap()
        );
        assert_eq!(
            stringify_json(&value).unwrap(),
            "\"a\\\"b\\\\c\\u0001\\u001f\u{2028}é😀\""
        );
        // Scalars and empty containers render identically.
        for text in ["null", "true", "42", "-9007199254740991", "[]", "{}"] {
            let value = parse_json(text).unwrap();
            assert_eq!(stringify_json(&value).unwrap(), text);
        }
        // Hand-built unsafe integer: refused, same code as canonicalize.
        let err = stringify_json(&JsonValue::Int(SAFE_INTEGER_ABS_MAX_I64 + 1)).unwrap_err();
        assert_eq!(err.code, "canonical/unsafe-integer");
    }

    #[test]
    fn api_stringify_is_nonpersisted_and_preserves_number_spelling() {
        let value = JsonValue::Object(JsonObject::from([
            (
                "fraction",
                JsonValue::ApiNumber(crate::ApiNumber::finite(1.5).unwrap()),
            ),
            (
                "large",
                JsonValue::ApiNumber(crate::ApiNumber::finite(1e100).unwrap()),
            ),
        ]));
        assert_eq!(
            stringify_api_json(&value).unwrap(),
            r#"{"fraction":1.5,"large":1e+100}"#
        );
        assert_eq!(
            stringify_json(&value).unwrap_err().code,
            "canonical/api-number"
        );
        assert_eq!(
            canonicalize(&value).unwrap_err().code,
            "canonical/api-number"
        );
    }
}

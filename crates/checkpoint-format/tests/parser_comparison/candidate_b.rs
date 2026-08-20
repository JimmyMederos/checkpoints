//! Candidate B: serde_json front-end + explicit policy guards + conversion
//! into the restricted `JsonValue` model. EVALUATION-ONLY code for the
//! parser comparison (GOVERNING-DIRECTION.md §"Parser comparison",
//! DEPENDENCY_POLICY.md "Under evaluation"); nothing in src/ uses it.
//!
//! Layers, each closing a measured serde_json default gap:
//!
//! 1. **Lexical guard** (size, UTF-8, depth) runs BEFORE serde_json sees a
//!    byte. serde_json's recursion limit is compile-fixed at 128 and can
//!    only be disabled (`unbounded_depth` + `disable_recursion_limit()`),
//!    never raised — so depth MUST be guarded outside it, or candidate B
//!    either refuses valid input at 128+ or stack-overflows on hostile
//!    input. With the guard capping depth at MAX_DEPTH, the built
//!    `serde_json::Value` is also bounded, so its (recursive) Drop is safe.
//! 2. **serde_json parse** (unbounded_depth so the 1024 law (ruling R-8),
//!    not 128, is what binds).
//! 3. **Iterative conversion** into `JsonValue` with JS number semantics:
//!    serde_json parses integer literals EXACTLY (i64/u64), JSON.parse
//!    rounds to f64 — the CL-3 trap. Mapping: any exact integer inside the
//!    safe range stays; any exact integer outside it maps to
//!    `canonical/unsafe-integer` (an f64 rounding of such a literal is an
//!    integer ≥ 2^53 in magnitude, so JS refuses identically); f64 values
//!    go through the shared `classify_number`.

use serde::Deserialize;

use checkpoint_format::canonical::SAFE_INTEGER_ABS_MAX_I64;
use checkpoint_format::error::refusal;
use checkpoint_format::parse::{classify_number, MAX_DEPTH};
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::CheckpointError;

/// Candidate input-size bound. NOTE: neither candidate A nor the JS engine
/// has one today (VALID-V1-STORE.md Q1 leaves per-role byte budgets
/// unpinned); this is a candidate-B policy proposal, not an existing law.
pub const B_MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;

/// Parse `bytes` into the restricted model, candidate-B style.
/// Same signature as candidate A (`parse_json_bytes`) — one fuzz target
/// shape fits both.
pub fn parse_b(bytes: &[u8]) -> Result<JsonValue, CheckpointError> {
    let text = lexical_guard(bytes)?;
    let mut de = serde_json::Deserializer::from_str(text);
    de.disable_recursion_limit();
    let value = serde_json::Value::deserialize(&mut de)
        .map_err(|error| classify_serde_error(text, &error))?;
    de.end()
        .map_err(|error| classify_serde_error(text, &error))?;
    convert(value)
}

/// The lexical guard: size, UTF-8, and nesting depth, enforced before
/// serde_json runs.
fn lexical_guard(bytes: &[u8]) -> Result<&str, CheckpointError> {
    if bytes.len() > B_MAX_INPUT_BYTES {
        return Err(refusal(
            "json/too-large",
            format!(
                "input of {} bytes exceeds the candidate bound of {B_MAX_INPUT_BYTES}",
                bytes.len()
            ),
            JsonObject::from([
                ("bytes", JsonValue::Int(bytes.len() as i64)),
                ("max_bytes", JsonValue::Int(B_MAX_INPUT_BYTES as i64)),
            ]),
        ));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| {
        refusal(
            "json/invalid-utf8",
            "input is not valid UTF-8",
            JsonObject::new(),
        )
    })?;
    // Depth scan: bracket depth outside strings, escapes skipped.
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(refusal(
                        "json/too-deep",
                        format!("JSON nesting exceeds the depth bound of {MAX_DEPTH}"),
                        JsonObject::from([("max_depth", JsonValue::Int(MAX_DEPTH as i64))]),
                    ));
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(text)
}

/// Map a serde_json error onto the typed refusal surface. Codes are the
/// contract (VALID-V1-STORE §8.4), so the mapping is total:
/// - number overflow (`1e400`) → `canonical/non-integer` (JS: parses to
///   Infinity, `Number.isInteger` refuses);
/// - recursion-limit → `json/too-deep` (unreachable: the guard fires
///   first, but the arm keeps the mapping honest);
/// - lone-surrogate escapes → `json/lone-surrogate`, detected by a scan of
///   the input because serde_json's messages do not distinguish all cases
///   (`"\ud800"` says "unexpected end of hex escape", `\u12"` says "EOF
///   while parsing a string");
/// - everything else → `json/malformed` (the Rust spelling of the JS
///   SyntaxError, same as candidate A).
///
/// DETAIL DIVERGENCE (documented in PARSER-COMPARISON.md): serde_json
/// reports line/column, not the JS-style `$.a[1]` path, so refusal DETAILS
/// (not codes) differ from candidate A for number and syntax failures.
fn classify_serde_error(text: &str, error: &serde_json::Error) -> CheckpointError {
    let message = error.to_string();
    let detail = || {
        JsonObject::from([
            ("line", JsonValue::Int(error.line() as i64)),
            ("column", JsonValue::Int(error.column() as i64)),
            ("cause", JsonValue::from(message.clone())),
        ])
    };
    if message.contains("recursion limit") {
        return refusal(
            "json/too-deep",
            format!("JSON nesting exceeds the depth bound of {MAX_DEPTH}"),
            detail(),
        );
    }
    if message.contains("number out of range") {
        return refusal(
            "canonical/non-integer",
            "canonical encoding refuses a non-integer number (overflowed the double range)",
            detail(),
        );
    }
    if has_lone_surrogate_escape(text) {
        return refusal(
            "json/lone-surrogate",
            "JSON contains a lone surrogate escape; it has no Unicode scalar value",
            detail(),
        );
    }
    refusal(
        "json/malformed",
        format!("invalid JSON: {message}"),
        detail(),
    )
}

/// Scan for a `\uXXXX` escape that is a lone surrogate (a high surrogate
/// not followed by a low-surrogate escape, or an unpaired low surrogate).
/// String-aware so a `\\u` escaped backslash is not misread. Used only on
/// the serde_json error path to recover the `json/lone-surrogate` refusal
/// code serde_json's messages lose.
fn has_lone_surrogate_escape(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut in_string = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !in_string {
            if b == b'"' {
                in_string = true;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = false;
            i += 1;
            continue;
        }
        if b == b'\\' {
            if bytes.get(i + 1) == Some(&b'u') {
                let hex = |at: usize| -> Option<u32> {
                    let s = text.get(at..at + 4)?;
                    u32::from_str_radix(s, 16)
                        .ok()
                        .filter(|_| s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                };
                if let Some(unit) = hex(i + 2) {
                    if (0xD800..0xDC00).contains(&unit) {
                        // High surrogate: must be followed by a low escape.
                        let paired = bytes.get(i + 6) == Some(&b'\\')
                            && bytes.get(i + 7) == Some(&b'u')
                            && hex(i + 8).is_some_and(|low| (0xDC00..0xE000).contains(&low));
                        if !paired {
                            return true;
                        }
                        i += 12;
                        continue;
                    }
                    if (0xDC00..0xE000).contains(&unit) {
                        return true; // unpaired low surrogate
                    }
                }
                i += 6.min(bytes.len() - i);
                continue;
            }
            i += 2; // skip the escaped char
            continue;
        }
        i += 1;
    }
    false
}

/// Iterative conversion into the restricted model (no recursion: the guard
/// already bounded depth at MAX_DEPTH, but this also keeps the serde_json
/// `Value`'s recursive Drop from ever owning a deep tree — children are
/// moved out frame by frame).
fn convert(root: serde_json::Value) -> Result<JsonValue, CheckpointError> {
    enum Frame {
        Arr {
            rest: std::vec::IntoIter<serde_json::Value>,
            out: Vec<JsonValue>,
        },
        Obj {
            rest: serde_json::map::IntoIter,
            pending_key: Option<String>,
            out: Vec<(String, JsonValue)>,
        },
    }

    let mut stack: Vec<Frame> = Vec::new();
    let mut raw = Some(root);
    let mut done: Option<JsonValue> = None;
    loop {
        if let Some(value) = done.take() {
            match stack.last_mut() {
                None => return Ok(value),
                Some(Frame::Arr { out, .. }) => out.push(value),
                Some(Frame::Obj {
                    out, pending_key, ..
                }) => out.push((
                    pending_key.take().expect("key recorded before descending"),
                    value,
                )),
            }
            continue;
        }
        if let Some(value) = raw.take() {
            match value {
                serde_json::Value::Null => done = Some(JsonValue::Null),
                serde_json::Value::Bool(b) => done = Some(JsonValue::Bool(b)),
                serde_json::Value::String(s) => done = Some(JsonValue::Str(s)),
                serde_json::Value::Number(n) => done = Some(convert_number(&n)?),
                serde_json::Value::Array(entries) => stack.push(Frame::Arr {
                    rest: entries.into_iter(),
                    out: Vec::new(),
                }),
                serde_json::Value::Object(map) => stack.push(Frame::Obj {
                    rest: map.into_iter(),
                    pending_key: None,
                    out: Vec::new(),
                }),
            }
            continue;
        }
        match stack.last_mut() {
            None => unreachable!("root always yields a value or a frame"),
            Some(Frame::Arr { rest, .. }) => match rest.next() {
                Some(child) => raw = Some(child),
                None => {
                    let Some(Frame::Arr { out, .. }) = stack.pop() else {
                        unreachable!()
                    };
                    done = Some(JsonValue::Array(out));
                }
            },
            Some(Frame::Obj { rest, .. }) => match rest.next() {
                Some((key, child)) => {
                    let Some(Frame::Obj { pending_key, .. }) = stack.last_mut() else {
                        unreachable!()
                    };
                    *pending_key = Some(key);
                    raw = Some(child);
                }
                None => {
                    let Some(Frame::Obj { out, .. }) = stack.pop() else {
                        unreachable!()
                    };
                    done = Some(JsonValue::Object(out.into_iter().collect()));
                }
            },
        }
    }
}

/// JS number semantics over serde_json's exact-integer parsing (CL-3).
fn convert_number(n: &serde_json::Number) -> Result<JsonValue, CheckpointError> {
    if let Some(i) = n.as_i64() {
        // Exact integer (this also catches u64 values ≤ i64::MAX).
        if i.unsigned_abs() <= SAFE_INTEGER_ABS_MAX_I64 as u64 {
            return Ok(JsonValue::Int(i));
        }
        // Outside the safe range: JSON.parse would have rounded this to an
        // integer-valued double ≥ 2^53 in magnitude — refused identically.
        return Err(refusal(
            "canonical/unsafe-integer",
            "canonical encoding refuses an unsafe integer at $",
            JsonObject::from([
                ("path", JsonValue::from("$")),
                ("value", JsonValue::from(i.to_string())),
            ]),
        ));
    }
    if n.as_u64().is_some() {
        // u64 above i64::MAX: far outside the safe range.
        return Err(refusal(
            "canonical/unsafe-integer",
            "canonical encoding refuses an unsafe integer at $",
            JsonObject::from([
                ("path", JsonValue::from("$")),
                ("value", JsonValue::from(n.to_string())),
            ]),
        ));
    }
    // f64 (fraction/exponent form, or an integer literal past u64::MAX
    // which serde_json falls back to f64 for): shared JS classification.
    let f = n.as_f64().expect("serde_json Number is i64, u64, or f64");
    Ok(JsonValue::Int(classify_number(f, "$")?))
}

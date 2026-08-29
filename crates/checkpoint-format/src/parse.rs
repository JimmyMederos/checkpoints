//! Strict hand-rolled JSON parser with explicit canonical/plain number policy
//! (the dependency policy forbids serde).
//!
//! This parser is the Rust half of the JS `JSON.parse(text)` →
//! `canonicalize(value)` pipeline, and it reproduces that pipeline's
//! *observable* behavior exactly:
//!
//! - **Numbers are parsed as IEEE-754 doubles, then classified.** This is
//!   what `JSON.parse` does, and it has three consequences the oracle tests
//!   pin byte-for-byte:
//!     - an integral-valued literal with a fraction or exponent (`1e2`,
//!       `5.0`, `-0`) parses fine and canonicalizes to its plain decimal
//!       integer form (`100`, `5`, `0`);
//!     - a literal that overflows the double range (`1e400`) parses to
//!       `Infinity`, which `Number.isInteger` rejects →
//!       `canonical/non-integer`;
//!     - a literal that rounds into the unsafe range (`9007199254740993`
//!       rounds to 2^53) is refused as `canonical/unsafe-integer` — NOT
//!       silently kept at full precision.
//!       Rust's `f64` parser is correctly rounded (round-to-nearest-even),
//!       the same as V8's, so the two agree on every literal.
//! - **Duplicate keys**: last value wins, first position kept (JS `Object`
//!   semantics; see `JsonObject::set`).
//! - **`\uXXXX` escapes**, including surrogate pairs, are decoded. A LONE
//!   surrogate is a refusal (`json/lone-surrogate`), never a lossy
//!   conversion — see the crate-level docs for why this is a deliberate,
//!   pinned divergence from `JSON.parse` (which accepts them).
//! - **Depth is bounded** (`MAX_DEPTH`, ruling R-8): a hostile deeply-nested
//!   input is refused (`json/too-deep`), not stack-overflowed — the parser
//!   is iterative with an explicit heap stack, so the refusal fires before
//!   the bound is crossed on ANY thread stack size. Persisted entities are
//!   NOT shallow by construction: a manifest nested ~600 deep is
//!   demonstrably valid on the JS side (adversarial finding F-5 falsified
//!   the earlier "persisted entities are shallow" premise), so the bound
//!   sits above that with margin and below the measured V8 ceiling.
//! - **Malformed input** is a typed refusal (`json/malformed`), never a
//!   panic. In JS a `SyntaxError` escapes raw; `loadConfig` wraps it into
//!   `store/config-unreadable` and record reads let it propagate. The
//!   `json/*` codes are the Rust-side spelling of that SyntaxError.
//!
//! Whitespace is JSON's four: space, tab, LF, CR.

use crate::canonical::SAFE_INTEGER_ABS_MAX_I64;
use crate::error::{refusal, CheckpointError};
use crate::value::{ApiNumber, JsonObject, JsonValue};

/// Maximum array/object nesting the parser (and canonicalizer) accept.
///
/// Ruling R-8 (after adversarial finding F-5): the bound is 1024 — above
/// the deepest payload demonstrated valid on the JS side (a manifest at
/// depth ~600) and below the measured V8 `canonicalize` ceiling (~1812 on
/// node v24.19), so every payload this crate accepts still round-trips
/// through the JS reference implementation. Parser and canonicalizer are
/// iterative with explicit heap stacks, so a breach refuses `json/too-deep`
/// / `canonical/too-deep` on any thread stack size instead of overflowing.
pub const MAX_DEPTH: usize = 1024;

/// Parse JSON text into the integer-only value model.
pub fn parse_json(text: &str) -> Result<JsonValue, CheckpointError> {
    parse_with_number_policy(text, NumberPolicy::CanonicalInteger)
}

/// Parse compact, noncanonical JSON used only by GC receipts and API
/// measurement payloads.
///
/// The grammar, depth bound, duplicate-key law, Unicode handling and error
/// offsets are exactly [`parse_json`]'s. Only number admission differs:
/// safe integral JavaScript Numbers remain [`JsonValue::Int`], while finite
/// fractional or unsafe integral Numbers become finite-by-construction
/// [`ApiNumber`]. A literal that rounds to infinity refuses rather than
/// constructing or rendering a non-finite value.
///
/// Canonical records, manifests, config and journal rows must continue to use
/// [`parse_json`]; their serializers recursively reject `ApiNumber`.
pub fn parse_plain_json(text: &str) -> Result<JsonValue, CheckpointError> {
    parse_with_number_policy(text, NumberPolicy::FiniteNumber)
}

#[derive(Clone, Copy)]
enum NumberPolicy {
    CanonicalInteger,
    FiniteNumber,
}

fn parse_with_number_policy(
    text: &str,
    number_policy: NumberPolicy,
) -> Result<JsonValue, CheckpointError> {
    let mut parser = Parser {
        text,
        bytes: text.as_bytes(),
        pos: 0,
        path: String::from("$"),
        number_policy,
    };
    parser.skip_whitespace();
    let value = parser.parse_value()?;
    parser.skip_whitespace();
    if parser.pos != parser.bytes.len() {
        return Err(parser.malformed("unexpected trailing content after the JSON value"));
    }
    Ok(value)
}

/// Parse JSON bytes. Input must be valid UTF-8.
///
/// DIVERGENCE (pinned in the crate docs): Node's `readFile(path, "utf8")`
/// lossy-decodes invalid UTF-8 to U+FFFD before `JSON.parse` sees it. This
/// function refuses instead (`json/invalid-utf8`): a store file with invalid
/// UTF-8 is corrupt, and a lossy read could turn corruption into *valid but
/// different* JSON — a silently different content address.
pub fn parse_json_bytes(bytes: &[u8]) -> Result<JsonValue, CheckpointError> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        refusal(
            "json/invalid-utf8",
            "input is not valid UTF-8",
            JsonObject::new(),
        )
    })?;
    parse_json(text)
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    /// JS-style path (`$`, `$.key`, `$[0]`) maintained for refusal messages,
    /// matching the paths `canonical.mjs` builds.
    path: String,
    number_policy: NumberPolicy,
}

/// One open container on the parser's explicit stack (ruling R-8: the
/// parser is iterative, so a hostile deep document refuses `json/too-deep`
/// instead of overflowing the native call stack).
enum Frame {
    Array {
        entries: Vec<JsonValue>,
    },
    Object {
        object: JsonObject,
        /// Key of the member whose value is being parsed.
        pending_key: Option<String>,
    },
}

/// An open container plus the `path.len()` it opened at. A child's path
/// suffix is appended after the mark and truncated back to it when the
/// child completes — the same path discipline the recursive parser had.
struct OpenFrame {
    mark: usize,
    frame: Frame,
}

impl<'a> Parser<'a> {
    fn malformed(&self, what: &str) -> CheckpointError {
        refusal(
            "json/malformed",
            format!("invalid JSON: {what} at byte {}", self.pos),
            JsonObject::from([
                ("offset", JsonValue::Int(self.pos as i64)),
                ("cause", JsonValue::from(what)),
            ]),
        )
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn expect_literal(&mut self, literal: &str) -> Result<(), CheckpointError> {
        if self.text[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(self.malformed("unrecognized literal"))
        }
    }

    /// Parse one JSON value at the cursor.
    ///
    /// Iterative, with an explicit heap stack (ruling R-8): native recursion
    /// would let a document near `MAX_DEPTH` overflow a small thread stack
    /// before the refusal could fire. The depth check runs when a container
    /// OPENS, before its bracket is consumed, so a refusal reports the same
    /// byte offset the recursive parser did. Every refusal message, byte
    /// offset, and detail path is byte-identical to the recursive version.
    fn parse_value(&mut self) -> Result<JsonValue, CheckpointError> {
        let mut stack: Vec<OpenFrame> = Vec::new();
        let mut completed: Option<JsonValue> = None;

        // Descend: dispatch the value at the cursor. A scalar completes
        // immediately; a non-empty container pushes a frame and loops.
        'descend: loop {
            if completed.is_none() {
                self.skip_whitespace();
                completed = Some(match self.peek() {
                    None => return Err(self.malformed("unexpected end of input")),
                    Some(b'n') => {
                        self.expect_literal("null")?;
                        JsonValue::Null
                    }
                    Some(b't') => {
                        self.expect_literal("true")?;
                        JsonValue::Bool(true)
                    }
                    Some(b'f') => {
                        self.expect_literal("false")?;
                        JsonValue::Bool(false)
                    }
                    Some(b'"') => JsonValue::Str(self.parse_string()?),
                    Some(b'-' | b'0'..=b'9') => self.parse_number()?,
                    Some(open @ (b'[' | b'{')) => {
                        if stack.len() >= MAX_DEPTH {
                            return Err(self.too_deep());
                        }
                        let is_array = open == b'[';
                        self.pos += 1;
                        self.skip_whitespace();
                        let mark = self.path.len();
                        if self.peek() == Some(if is_array { b']' } else { b'}' }) {
                            // Empty container: completes immediately.
                            self.pos += 1;
                            if is_array {
                                JsonValue::Array(Vec::new())
                            } else {
                                JsonValue::Object(JsonObject::new())
                            }
                        } else {
                            let mut frame = if is_array {
                                Frame::Array {
                                    entries: Vec::new(),
                                }
                            } else {
                                Frame::Object {
                                    object: JsonObject::new(),
                                    pending_key: None,
                                }
                            };
                            if is_array {
                                self.path.push_str("[0]");
                            } else {
                                self.object_key(&mut frame, mark)?;
                            }
                            stack.push(OpenFrame { mark, frame });
                            continue 'descend;
                        }
                    }
                    Some(_) => return Err(self.malformed("unexpected character")),
                });
            }

            // Climb: attach the completed value to its parent, then either
            // descend into the next sibling or close the parent container.
            let value = completed.take().expect("dispatch completes a value");
            let is_array = {
                let Some(open) = stack.last_mut() else {
                    return Ok(value);
                };
                self.path.truncate(open.mark);
                match &mut open.frame {
                    Frame::Array { entries } => entries.push(value),
                    Frame::Object {
                        object,
                        pending_key,
                    } => {
                        let key = pending_key
                            .take()
                            .expect("pending key is set before descending");
                        // Duplicate key: last value wins (JS semantics).
                        object.set(key, value);
                    }
                }
                matches!(open.frame, Frame::Array { .. })
            };
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    let open = stack.last_mut().expect("a frame is open");
                    if is_array {
                        let Frame::Array { entries } = &mut open.frame else {
                            unreachable!("is_array was just checked");
                        };
                        self.path.push('[');
                        self.path.push_str(&entries.len().to_string());
                        self.path.push(']');
                    } else {
                        let mark = open.mark;
                        self.object_key(&mut open.frame, mark)?;
                    }
                    continue 'descend;
                }
                Some(close) if close == if is_array { b']' } else { b'}' } => {
                    self.pos += 1;
                    let open = stack.pop().expect("a frame is open");
                    self.path.truncate(open.mark);
                    completed = Some(match open.frame {
                        Frame::Array { entries } => JsonValue::Array(entries),
                        Frame::Object { object, .. } => JsonValue::Object(object),
                    });
                }
                // Covers both a wrong byte and end of input, matching the
                // recursive parser's catch-all arm.
                _ => {
                    return Err(self.malformed(if is_array {
                        "expected ',' or ']' in array"
                    } else {
                        "expected ',' or '}' in object"
                    }));
                }
            }
        }
    }

    /// Parse the `"key":` prefix of the next object member: record the key
    /// as pending and extend the refusal path with `.key`. The path is
    /// first truncated to the frame's mark so a refusal raised while
    /// parsing the key itself reports the container's path, not a stale
    /// sibling suffix (the recursive parser's loop-start truncate).
    fn object_key(&mut self, frame: &mut Frame, mark: usize) -> Result<(), CheckpointError> {
        self.path.truncate(mark);
        self.skip_whitespace();
        if self.peek() != Some(b'"') {
            return Err(self.malformed("expected a string key in object"));
        }
        let key = self.parse_string()?;
        self.skip_whitespace();
        if self.peek() != Some(b':') {
            return Err(self.malformed("expected ':' in object"));
        }
        self.pos += 1;
        self.path.push('.');
        self.path.push_str(&key);
        let Frame::Object { pending_key, .. } = frame else {
            unreachable!("object_key is only called on object frames");
        };
        *pending_key = Some(key);
        Ok(())
    }

    fn too_deep(&self) -> CheckpointError {
        refusal(
            "json/too-deep",
            format!(
                "JSON nesting exceeds the depth bound of {MAX_DEPTH} at byte {}",
                self.pos
            ),
            JsonObject::from([
                ("max_depth", JsonValue::Int(MAX_DEPTH as i64)),
                ("offset", JsonValue::Int(self.pos as i64)),
            ]),
        )
    }

    /// Parse a JSON string literal (the opening quote is at `pos`).
    ///
    /// Handles every escape `JSON.parse` accepts. A lone surrogate escape is
    /// a refusal — Rust `String` cannot hold one, and lossy conversion would
    /// change the content address.
    fn parse_string(&mut self) -> Result<String, CheckpointError> {
        debug_assert_eq!(self.peek(), Some(b'"'));
        self.pos += 1;
        let mut out = String::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err(self.malformed("unterminated string"));
            };
            match byte {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    self.parse_escape(&mut out)?;
                }
                0x00..=0x1F => {
                    return Err(self.malformed("unescaped control character in string"));
                }
                // Multi-byte UTF-8 is copied as a str slice (input is &str, so
                // boundaries are valid); ASCII copies one byte.
                _ => {
                    let rest = &self.text[self.pos..];
                    let ch = rest.chars().next().expect("peek returned Some");
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn parse_escape(&mut self, out: &mut String) -> Result<(), CheckpointError> {
        let Some(byte) = self.peek() else {
            return Err(self.malformed("unterminated escape sequence"));
        };
        self.pos += 1;
        match byte {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\u{8}'),
            b'f' => out.push('\u{c}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let first = self.parse_hex4()?;
                if (0xD800..0xDC00).contains(&first) {
                    // High surrogate: a low-surrogate escape must follow.
                    if self.peek() == Some(b'\\') && self.bytes.get(self.pos + 1) == Some(&b'u') {
                        self.pos += 2;
                        let second = self.parse_hex4()?;
                        if (0xDC00..0xE000).contains(&second) {
                            let scalar = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
                            out.push(char::from_u32(scalar).expect("surrogate pair is a scalar"));
                        } else {
                            return Err(self.lone_surrogate());
                        }
                    } else {
                        return Err(self.lone_surrogate());
                    }
                } else if (0xDC00..0xE000).contains(&first) {
                    return Err(self.lone_surrogate());
                } else {
                    out.push(char::from_u32(first).expect("non-surrogate u16 is a scalar"));
                }
            }
            _ => return Err(self.malformed("invalid escape sequence")),
        }
        Ok(())
    }

    fn lone_surrogate(&self) -> CheckpointError {
        refusal(
            "json/lone-surrogate",
            format!(
                "JSON contains a lone surrogate escape at byte {}; it has no Unicode scalar value",
                self.pos
            ),
            JsonObject::from([("offset", JsonValue::Int(self.pos as i64))]),
        )
    }

    fn parse_hex4(&mut self) -> Result<u32, CheckpointError> {
        let mut value: u32 = 0;
        for _ in 0..4 {
            let Some(byte) = self.peek() else {
                return Err(self.malformed("truncated \\uXXXX escape"));
            };
            let digit = match byte {
                b'0'..=b'9' => u32::from(byte - b'0'),
                b'a'..=b'f' => u32::from(byte - b'a') + 10,
                b'A'..=b'F' => u32::from(byte - b'A') + 10,
                _ => return Err(self.malformed("invalid hex digit in \\uXXXX escape")),
            };
            value = value * 16 + digit;
            self.pos += 1;
        }
        Ok(value)
    }

    /// Parse a JSON number literal and classify it exactly like the JS
    /// `JSON.parse` → `canonicalize` pipeline: double parse, integer check,
    /// safe-integer check. See the module docs for the three consequences.
    fn parse_number(&mut self) -> Result<JsonValue, CheckpointError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.malformed("invalid number")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.malformed("invalid number: fraction needs a digit"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.malformed("invalid number: exponent needs a digit"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let literal = &self.text[start..self.pos];
        // The grammar scan above guarantees this parses; Rust's f64 parser is
        // correctly rounded, matching V8's JSON.parse.
        let value: f64 = literal.parse().expect("grammar-checked number literal");
        match self.number_policy {
            NumberPolicy::CanonicalInteger => {
                classify_number(value, &self.path).map(JsonValue::Int)
            }
            NumberPolicy::FiniteNumber => {
                if !value.is_finite() {
                    return Err(refusal(
                        "json/non-finite-number",
                        format!("plain JSON refuses a non-finite number at {}", self.path),
                        JsonObject::from([
                            ("path", JsonValue::from(self.path.as_str())),
                            ("value", JsonValue::from(js_number_to_string(value))),
                        ]),
                    ));
                }
                match classify_number(value, &self.path) {
                    Ok(integer) => Ok(JsonValue::Int(integer)),
                    Err(_) => Ok(JsonValue::ApiNumber(
                        ApiNumber::finite(value).expect("finite value checked above"),
                    )),
                }
            }
        }
    }
}

/// Classify a parsed double the way `canonical.mjs` classifies a `number`:
/// non-integer (incl. NaN/Infinity) → `canonical/non-integer`; integer
/// outside the safe range → `canonical/unsafe-integer`; otherwise the exact
/// `i64`. `-0.0` becomes `0`, matching JS `String(-0) === "0"`.
///
/// Public so that any parse front-end whose number pipeline differs from
/// this crate's parser (e.g. one that yields i64/u64/f64 separately) can
/// apply the SAME JS semantics instead of growing its own.
pub fn classify_number(value: f64, path: &str) -> Result<i64, CheckpointError> {
    if !value.is_finite() || value.trunc() != value {
        return Err(refusal(
            "canonical/non-integer",
            format!("canonical encoding refuses a non-integer number at {path}"),
            JsonObject::from([
                ("path", JsonValue::from(path)),
                ("value", JsonValue::from(js_number_to_string(value))),
            ]),
        ));
    }
    if value.abs() > SAFE_INTEGER_ABS_MAX_I64 as f64 {
        return Err(refusal(
            "canonical/unsafe-integer",
            format!("canonical encoding refuses an unsafe integer at {path}"),
            JsonObject::from([
                ("path", JsonValue::from(path)),
                ("value", JsonValue::from(js_number_to_string(value))),
            ]),
        ));
    }
    Ok(value as i64)
}

/// JS `Number.prototype.toString` / `String(n)` for doubles, implementing
/// ECMAScript `Number::toString` (shortest round-trip digits, then the fixed
/// notation / exponent notation split at 10^21 and 10^-6). Used for refusal
/// detail values so messages and details match the JS engine byte-for-byte.
/// Safe integers never reach this through canonicalization (they render from
/// `i64`), but refused numbers (`1.5`, `1e21`) do.
pub fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value < 0.0 { "-Infinity" } else { "Infinity" }.to_string();
    }
    if value == 0.0 {
        return "0".to_string(); // -0 renders as "0"
    }
    let negative = value < 0.0;
    let magnitude = value.abs();
    // Rust's `{:e}` emits the shortest round-trip decimal: "d[.ddd]e±x".
    let scientific = format!("{magnitude:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("`{:e}` always has an exponent");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let exponent: i32 = exponent.parse().expect("`{:e}` exponent is an integer");
    let k = digits.len() as i32;
    // ECMAScript's n: value = 0.digits × 10^n (first digit has place 10^(n-1)).
    let n = exponent + 1;
    let body = if n > 21 {
        exponent_notation(&digits, n)
    } else if n >= k {
        // Fixed notation, no decimal point: digits followed by (n-k) zeros.
        // ECMAScript Number::toString uses k <= n <= 21 here — with n == k
        // (plain integers like 42) the digit string IS the rendering; the
        // interior-point branch below must only fire when n < k.
        let mut s = digits.clone();
        s.extend(std::iter::repeat_n('0', (n - k) as usize));
        s
    } else if n > 0 {
        // Fixed notation with an interior decimal point.
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if n > -6 {
        // Fixed notation below 1: 0.000ddd.
        let mut s = String::from("0.");
        s.extend(std::iter::repeat_n('0', (-n) as usize));
        s.push_str(&digits);
        s
    } else {
        exponent_notation(&digits, n)
    };
    if negative {
        format!("-{body}")
    } else {
        body
    }
}

fn exponent_notation(digits: &str, n: i32) -> String {
    let e = n - 1;
    let mantissa = if digits.len() == 1 {
        digits.to_string()
    } else {
        format!("{}.{}", &digits[..1], &digits[1..])
    };
    if e < 0 {
        format!("{mantissa}e-{e}", e = -e)
    } else {
        format!("{mantissa}e+{e}")
    }
}

#[cfg(test)]
mod tests;

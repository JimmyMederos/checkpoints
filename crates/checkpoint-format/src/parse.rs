//! Strict hand-rolled JSON parser (the dependency policy forbids serde).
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
use crate::value::{JsonObject, JsonValue};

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
    let mut parser = Parser {
        text,
        bytes: text.as_bytes(),
        pos: 0,
        path: String::from("$"),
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
        classify_number(value, &self.path).map(JsonValue::Int)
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
mod tests {
    use super::*;

    fn parse(text: &str) -> JsonValue {
        parse_json(text).unwrap_or_else(|e| panic!("parse failed for {text:?}: {e}"))
    }

    fn refuse_code(text: &str) -> &'static str {
        parse_json(text).unwrap_err().code
    }

    #[test]
    fn scalars() {
        assert_eq!(parse("null"), JsonValue::Null);
        assert_eq!(parse("true"), JsonValue::Bool(true));
        assert_eq!(parse("false"), JsonValue::Bool(false));
        assert_eq!(parse("42"), JsonValue::Int(42));
        assert_eq!(parse("-7"), JsonValue::Int(-7));
        assert_eq!(parse(r#""hi""#), JsonValue::from("hi"));
    }

    #[test]
    fn containers_and_whitespace() {
        assert_eq!(parse("[]"), JsonValue::Array(vec![]));
        assert_eq!(parse("{}"), JsonValue::Object(JsonObject::new()));
        assert_eq!(
            parse("  { \"a\" : [ 1 , null ] , \"b\" : { } }  "),
            JsonValue::Object(JsonObject::from([
                (
                    "a",
                    JsonValue::Array(vec![JsonValue::Int(1), JsonValue::Null])
                ),
                ("b", JsonValue::Object(JsonObject::new())),
            ]))
        );
    }

    #[test]
    fn integral_valued_float_literals_become_integers() {
        // Pinned against node: JSON.parse + canonicalize renders these plain.
        assert_eq!(parse("1e2"), JsonValue::Int(100));
        assert_eq!(parse("5.0"), JsonValue::Int(5));
        assert_eq!(parse("-0"), JsonValue::Int(0));
        assert_eq!(parse("1E+05"), JsonValue::Int(100000));
        assert_eq!(parse("2.5e3"), JsonValue::Int(2500));
        // Underflow to zero, like the double pipeline.
        assert_eq!(parse("1e-999"), JsonValue::Int(0));
    }

    #[test]
    fn non_integers_refuse() {
        assert_eq!(refuse_code("1.5"), "canonical/non-integer");
        assert_eq!(refuse_code("0.1"), "canonical/non-integer");
        assert_eq!(refuse_code("1e-3"), "canonical/non-integer");
        // Overflow to Infinity: Number.isInteger(Infinity) is false.
        assert_eq!(refuse_code("1e400"), "canonical/non-integer");
        assert_eq!(refuse_code("-1e400"), "canonical/non-integer");
    }

    #[test]
    fn safe_integer_boundaries() {
        assert_eq!(parse("9007199254740991"), JsonValue::Int(9007199254740991));
        assert_eq!(
            parse("-9007199254740991"),
            JsonValue::Int(-9007199254740991)
        );
        assert_eq!(refuse_code("9007199254740992"), "canonical/unsafe-integer");
        assert_eq!(refuse_code("-9007199254740992"), "canonical/unsafe-integer");
        // Rounds to exactly 2^53 in the double pipeline -> unsafe, not kept.
        assert_eq!(refuse_code("9007199254740993"), "canonical/unsafe-integer");
        assert_eq!(refuse_code("1e20"), "canonical/unsafe-integer");
    }

    #[test]
    fn malformed_numbers_refuse() {
        for text in ["01", "+1", ".5", "1.", "1e", "-", "0x10", "NaN", "Infinity"] {
            assert_eq!(refuse_code(text), "json/malformed", "input {text:?}");
        }
    }

    #[test]
    fn string_escapes() {
        assert_eq!(
            parse(r#""a\"b\\c\/d\b\f\n\r\t""#),
            JsonValue::from("a\"b\\c/d\u{8}\u{c}\n\r\t")
        );
        assert_eq!(parse(r#""Aé""#), JsonValue::from("Aé"));
        // Surrogate pair -> the astral scalar.
        assert_eq!(parse(r#""\ud83d\ude00""#), JsonValue::from("\u{1F600}"));
        // Raw multi-byte UTF-8 passes through.
        assert_eq!(parse("\"中😀\""), JsonValue::from("中😀"));
    }

    #[test]
    fn lone_surrogates_refuse() {
        assert_eq!(refuse_code(r#""\ud800""#), "json/lone-surrogate");
        assert_eq!(refuse_code(r#""\udfff""#), "json/lone-surrogate");
        // High surrogate followed by a non-surrogate escape.
        assert_eq!(refuse_code(r#""\ud800A""#), "json/lone-surrogate");
        // High surrogate followed by a non-low surrogate pair escape.
        assert_eq!(refuse_code(r#""\ud800A""#), "json/lone-surrogate");
        // High surrogate at end of input.
        assert_eq!(refuse_code(r#""\ud800"#), "json/lone-surrogate");
    }

    #[test]
    fn malformed_strings_refuse() {
        assert_eq!(refuse_code("\"unterminated"), "json/malformed");
        assert_eq!(refuse_code("\"bad\\xescape\""), "json/malformed");
        assert_eq!(refuse_code("\"raw\tcontrol\""), "json/malformed");
        assert_eq!(refuse_code(r#""\u12""#), "json/malformed");
        assert_eq!(refuse_code(r#""\uzzzz""#), "json/malformed");
    }

    #[test]
    fn structural_errors_refuse() {
        for text in [
            "",
            " ",
            "[1,",
            "[1 2]",
            "{",
            "{\"a\"}",
            "{\"a\":1",
            "{\"a\":1,}",
            "{a:1}",
            "[1],",
            "1 2",
            "nullx",
            "tru",
            "nul",
            "]",
            "}",
        ] {
            assert_eq!(refuse_code(text), "json/malformed", "input {text:?}");
        }
    }

    #[test]
    fn duplicate_keys_last_wins() {
        let value = parse(r#"{"a":1,"a":2,"b":3}"#);
        let object = value.as_object().unwrap();
        assert_eq!(object.get("a"), Some(&JsonValue::Int(2)));
        assert_eq!(object.len(), 2);
    }

    #[test]
    fn depth_bound_refuses_instead_of_overflowing() {
        let ok = format!("{}1{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(parse_json(&ok).is_ok());
        let hostile = format!(
            "{}1{}",
            "[".repeat(MAX_DEPTH + 1),
            "]".repeat(MAX_DEPTH + 1)
        );
        let err = parse_json(&hostile).unwrap_err();
        assert_eq!(err.code, "json/too-deep");
        // Also hostile objects.
        let hostile = format!(
            "{}{}{}",
            "{\"a\":".repeat(MAX_DEPTH + 1),
            "1",
            "}".repeat(MAX_DEPTH + 1)
        );
        assert_eq!(parse_json(&hostile).unwrap_err().code, "json/too-deep");
    }

    /// F-5 regression (ruling R-8): a manifest nested 600 deep — measured
    /// valid on the JS side, where the old 512 bound refused it — parses
    /// and canonicalizes byte-identically.
    #[test]
    fn f5_depth_600_manifest_round_trips() {
        let payload = format!("{}1{}", "[".repeat(600), "]".repeat(600));
        let value = parse_json(&payload).expect("depth 600 is within the R-8 bound");
        assert_eq!(
            crate::canonicalize(&value).expect("depth 600 canonicalizes"),
            payload
        );
    }

    /// R-8 proof: on a 1 MiB thread stack (half the default test-thread
    /// stack — the naive recursive raise SIGABRT'd on 2 MiB at depth 1025),
    /// depth MAX_DEPTH+1 refuses BEFORE any native recursion could overflow,
    /// for both the parser (`json/too-deep`) and a hand-built value at the
    /// canonicalizer (`canonical/too-deep`), and depth MAX_DEPTH itself is
    /// accepted on the same small stack.
    #[test]
    fn refusal_before_overflow_on_a_1_mib_stack() {
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let accepted = format!("{}1{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
                let value = parse_json(&accepted).expect("MAX_DEPTH is accepted");
                assert_eq!(
                    crate::canonicalize(&value).expect("MAX_DEPTH canonicalizes"),
                    accepted
                );

                let hostile = format!(
                    "{}1{}",
                    "[".repeat(MAX_DEPTH + 1),
                    "]".repeat(MAX_DEPTH + 1)
                );
                assert_eq!(parse_json(&hostile).unwrap_err().code, "json/too-deep");

                let mut deep = JsonValue::Int(1);
                for _ in 0..=MAX_DEPTH {
                    deep = JsonValue::Array(vec![deep]);
                }
                assert_eq!(
                    crate::canonicalize(&deep).unwrap_err().code,
                    "canonical/too-deep"
                );
            })
            .expect("spawn the 1 MiB thread")
            .join()
            .expect("refusal fired before any stack overflow");
    }

    #[test]
    fn invalid_utf8_bytes_refuse() {
        assert_eq!(
            parse_json_bytes(&[0xff, 0xfe]).unwrap_err().code,
            "json/invalid-utf8"
        );
        assert!(parse_json_bytes(b"[1,2]").is_ok());
    }

    #[test]
    fn refusal_detail_paths_match_js() {
        // canonical.mjs reports the JS-style path of the offending value.
        let err = parse_json(r#"{"a":[1,0.5]}"#).unwrap_err();
        assert_eq!(err.code, "canonical/non-integer");
        assert_eq!(err.detail.get("path"), Some(&JsonValue::from("$.a[1]")));
        assert_eq!(err.detail.get("value"), Some(&JsonValue::from("0.5")));
    }

    #[test]
    // The literal 3.14159 IS the test value (a Number::toString input), not an
    // approximation of PI — do not "fix" it to the constant.
    #[allow(clippy::approx_constant)]
    fn js_number_rendering_matches_js() {
        // Expected values produced by node `String(x)` (see oracle test too).
        let cases: [(f64, &str); 21] = [
            (0.1, "0.1"),
            (1e-7, "1e-7"),
            (1.5e-7, "1.5e-7"),
            (1e-6, "0.000001"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (123456789012345680000.0, "123456789012345680000"),
            (-2.5, "-2.5"),
            (2.5e-8, "2.5e-8"),
            (3.14159, "3.14159"),
            (0.0, "0"),
            (-0.0, "0"),
            (f64::INFINITY, "Infinity"),
            // Plain integers: the n == k case (regression: 42.0 rendered as
            // "42." before the k <= n fix).
            (5.0, "5"),
            (7.0, "7"),
            (42.0, "42"),
            (100.0, "100"),
            (9007199254740991.0, "9007199254740991"),
            (-42.0, "-42"),
            (-9007199254740991.0, "-9007199254740991"),
            (1.5, "1.5"),
        ];
        for (value, expected) in cases {
            assert_eq!(js_number_to_string(value), expected, "value {value}");
        }
    }
}

#![cfg(test)]

use crate::value::{JsonObject, JsonValue};

use super::{js_number_to_string, parse_json, parse_json_bytes, MAX_DEPTH};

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

/// regression: a manifest nested 600 deep — measured
/// valid in practice, where an earlier 512 bound refused it — parses
/// and canonicalizes byte-identically.
#[test]
fn f5_depth_600_manifest_round_trips() {
    let payload = format!("{}1{}", "[".repeat(600), "]".repeat(600));
    let value = parse_json(&payload).expect("depth 600 is within the depth bound");
    assert_eq!(
        crate::canonicalize(&value).expect("depth 600 canonicalizes"),
        payload
    );
}

/// proof: on a 1 MiB thread stack (half the default test-thread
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
fn refusal_detail_paths_use_the_dollar_path_spelling() {
    // Refusals report the `$.a[1]`-style path of the offending value.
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

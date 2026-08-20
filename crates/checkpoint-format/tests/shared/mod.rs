//! Shared canonical-input battery, consumed by BOTH the node oracle test
//! (`tests/oracle.rs`) and the parser-comparison harness
//! (`tests/parser_comparison/`). One list, two consumers: every case the JS
//! engine is pinned against also passes through both parser candidates.
//!
//! Each entry is `(name, raw JSON text)` — the text is what both parsers
//! must accept/refuse identically and, on acceptance, canonicalize to
//! identical bytes (the oracle test additionally byte-compares with node).

#[allow(dead_code)] // not every consumer uses every helper
pub fn canonical_cases() -> Vec<(&'static str, &'static str)> {
    vec![
        // --- scalars and containers ---
        ("null", "null"),
        ("true", "true"),
        ("false", "false"),
        ("zero", "0"),
        ("empty-array", "[]"),
        ("empty-object", "{}"),
        ("empty-string", r#""""#),
        // --- nested objects, mixed shapes ---
        (
            "nested",
            r#"{"b":[1,{"c":null},[true,false]],"a":{"z":{"y":[{"x":0}]}}}"#,
        ),
        ("deepish", r#"[[[{"a":[{"b":[{"c":[]}]}]}]]]"#),
        (
            "whitespace",
            "  {  \"a\" : [ 1 ,\t2 ] ,\n\"b\" : null }\r\n",
        ),
        // --- unicode keys, astral chars, the UTF-16-vs-byte distinguisher ---
        ("unicode-keys", "{\"é\":1,\"z\":2,\"a\":3}"),
        ("astral-vs-e000", "{\"\":1,\"😀\":2,\"z\":3}"),
        ("astral-keys", "{\"😀\":1,\"中\":2,\"😃\":3}"),
        (
            "mixed-keys",
            "{\"Z\":1,\"z\":2,\"É\":3,\"è\":4,\"!\":5,\"~\":6}",
        ),
        ("key-order-insertion", "{\"zzz\":1,\"aaa\":2,\"mmm\":3}"),
        // --- control chars and escaping ---
        ("escapes", r#""a\"b\\c\/d\b\f\n\r\t""#),
        ("control-uu", r#""\u0001\u001f""#),
        ("line-separators", "\"a\u{2028}b\u{2029}c\""),
        ("del-c1", "\"\u{7f}\u{85}\u{9f}\""),
        ("unicode-string", "\"héllo 中😀 world\""),
        // --- numbers: integral-valued fractions/exponents, boundaries ---
        ("exp-integral", "1e2"),
        ("frac-integral", "5.0"),
        ("neg-zero", "-0"),
        ("exp-plus", "1E+05"),
        ("exp-frac-integral", "2.50e3"),
        ("safe-max", "9007199254740991"),
        ("safe-min", "-9007199254740991"),
        ("unsafe-2^53", "9007199254740992"),
        ("unsafe-neg-2^53", "-9007199254740992"),
        // Rounds to exactly 2^53 in the double pipeline.
        ("unsafe-by-rounding", "9007199254740993"),
        ("unsafe-big-exp", "1e20"),
        ("non-integer", "1.5"),
        ("non-integer-tiny", "0.1"),
        ("non-integer-exp", "1e-3"),
        ("infinity-overflow", "1e400"),
        ("neg-infinity-overflow", "-1e400"),
        ("underflow-to-zero", "1e-999"),
        ("deeply-refused", "{\"a\":[1,0.5]}"),
        // --- duplicate keys, parser refusals ---
        ("duplicate-keys", "{\"a\":1,\"a\":2,\"b\":3}"),
        ("parse-error-truncated", "[1,"),
        ("parse-error-trailing", "1 2"),
        ("parse-error-empty", ""),
        ("parse-error-leading-zero", "01"),
        ("parse-error-raw-control", "\"raw\tcontrol\""),
        // --- a record-shaped document, hashed end-to-end ---
        (
            "record-shaped",
            r#"{"schema_version":"1.0","project_id":"p","root_id":"r","producer":{"app":"a","version":"1"},"ts":"2026-08-20T00:00:00.000Z","parents":[],"timeline_id":"default","lanes":{"env":{"entries":{"API_KEY":{"sealed":"a2V5","kdf":{"algorithm":"scrypt","salt":"c2FsdA=="}},"deadbeef":{"value":1}}}}}"#,
        ),
    ]
}

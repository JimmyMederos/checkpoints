//! Oracle tests: run a battery of values through BOTH this crate and the
//! frozen JS engine (via `node tests/oracle.mjs`) and require byte-for-byte
//! agreement on canonical text, hashes, refusal codes, filename mapping, and
//! `Number::toString` rendering.
//!
//! If `node` is unavailable the test SKIPS LOUDLY (a warning on stderr),
//! never silently passes. Set `CKPT_FORMAT_ORACLE=required` to make a
//! missing node a hard failure (CI should do this).

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::canonical::{canonicalize, sha256_hex, stringify_json};
use checkpoint_format::heads::{encode_uri_component, head_filename};
use checkpoint_format::parse::{js_number_to_string, parse_json};
use checkpoint_format::value::{JsonObject, JsonValue};

#[path = "shared/mod.rs"]
mod shared;

struct Case {
    name: String,
    kind: &'static str,
    input: String,
}

impl Case {
    fn canonical(name: &str, input: &str) -> Self {
        Case {
            name: name.to_string(),
            kind: "canonical",
            input: input.to_string(),
        }
    }
    fn encode_uri(name: &str, input: &str) -> Self {
        Case {
            name: name.to_string(),
            kind: "encode_uri",
            input: input.to_string(),
        }
    }
    fn head_name(name: &str, input: &str) -> Self {
        Case {
            name: name.to_string(),
            kind: "head_name",
            input: input.to_string(),
        }
    }
    fn numstr(name: &str, input: &str) -> Self {
        Case {
            name: name.to_string(),
            kind: "numstr",
            input: input.to_string(),
        }
    }
    fn stringify(name: &str, input: &str) -> Self {
        Case {
            name: name.to_string(),
            kind: "stringify",
            input: input.to_string(),
        }
    }
    fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("name", JsonValue::from(self.name.as_str())),
            ("kind", JsonValue::from(self.kind)),
            ("input", JsonValue::from(self.input.as_str())),
        ]))
    }
}

fn battery() -> Vec<Case> {
    // The canonical cases live in tests/shared/ so the parser-comparison
    // harness feeds BOTH parser candidates the exact list the node oracle
    // pins.
    let mut cases: Vec<Case> = shared::canonical_cases()
        .into_iter()
        .map(|(name, input)| Case::canonical(name, input))
        .collect();
    cases.extend([
        // --- head names and the filename mapping ---
        Case::head_name("head-main", "main"),
        Case::head_name("head-slashes", "a/b/c"),
        Case::head_name("head-punctuation", "release-1.2_x/-"),
        Case::head_name("head-128", &"x".repeat(128)),
        Case::head_name("head-bad-empty", ""),
        Case::head_name("head-bad-129", &"x".repeat(129)),
        Case::head_name("head-bad-dotdot", "a..b"),
        Case::head_name("head-bad-slashes", "a//b"),
        Case::head_name("head-bad-trailing", "a/"),
        Case::head_name("head-bad-leading", "/a"),
        Case::head_name("head-bad-space", "a b"),
        Case::head_name("head-bad-unicode", "héllo"),
        // --- encodeURIComponent, full unreserved set + multibyte ---
        Case::encode_uri("uri-unreserved", "AZaz09-_.!~*'()"),
        Case::encode_uri("uri-reserved", "/ ?#&=+%\"<>\\^`{|}"),
        Case::encode_uri("uri-multibyte", "é中😀"),
        Case::encode_uri("uri-empty", ""),
        // --- Number::toString rendering (refusal detail values) ---
        Case::numstr("numstr-0.1", "0.1"),
        Case::numstr("numstr-1e-7", "1e-7"),
        Case::numstr("numstr-1.5e-7", "1.5e-7"),
        Case::numstr("numstr-1e-6", "1e-6"),
        Case::numstr("numstr-1e21", "1e21"),
        Case::numstr("numstr-1e20", "1e20"),
        Case::numstr("numstr-f64-edge", "123456789012345680000"),
        Case::numstr("numstr-neg", "-2.5"),
        Case::numstr("numstr-pi", "3.14159"),
        // Plain integers across magnitudes — regression for the n == k
        // branch that once rendered String(42) as "42." — plus the
        // 10^21 / 10^-6 notation boundaries on both sides.
        Case::numstr("numstr-int-0", "0"),
        Case::numstr("numstr-int-5", "5"),
        Case::numstr("numstr-int-7", "7"),
        Case::numstr("numstr-int-42", "42"),
        Case::numstr("numstr-int-100", "100"),
        Case::numstr("numstr-int-neg-42", "-42"),
        Case::numstr("numstr-int-safe-max", "9007199254740991"),
        Case::numstr("numstr-int-neg-safe-max", "-9007199254740991"),
        Case::numstr("numstr-int-unsafe-2^53", "9007199254740992"),
        Case::numstr("numstr-bound-just-under-1e21", "999999999999999900000"),
        Case::numstr("numstr-bound-1e-6", "0.000001"),
        Case::numstr("numstr-bound-under-1e-6", "0.0000001"),
        // --- JSON.stringify: insertion order preserved, NOT canonical ---
        Case::stringify("stringify-unsorted", r#"{"b":1,"a":2}"#),
        Case::stringify(
            "stringify-nested-unsorted",
            r#"{"z":{"b":[1,{"y":null,"x":true}],"a":{}},"a":[]}"#,
        ),
        Case::stringify(
            "stringify-unicode-unsorted",
            "{\"中\":1,\"é\":2,\"a\":3,\"😀\":4}",
        ),
        Case::stringify(
            "stringify-escapes",
            r#"{"q":"a\"b\\c\u0001\u001f","ls":"x\u2028y"}"#,
        ),
        Case::stringify("stringify-array", r#"[[3,{"k":"v"}],null,true,-7]"#),
        Case::stringify("stringify-empty", "{}"),
        Case::stringify("stringify-scalar-string", "\"plain\""),
    ]);
    cases
}

fn engine_dir() -> PathBuf {
    js_oracle("src")
        .canonicalize()
        .expect("frozen engine source directory must exist")
}

/// Runs the battery through node. `None` means node is unavailable.
fn run_oracle(battery_path: &Path) -> Option<String> {
    let oracle = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/oracle.mjs");
    let output = Command::new("node")
        .arg(&oracle)
        .arg(battery_path)
        .env("ENGINE_DIR", engine_dir())
        .output()
        .ok()?;
    if !output.status.success() {
        panic!(
            "oracle script failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Some(String::from_utf8(output.stdout).expect("oracle output is UTF-8"))
}

/// Our side of a "canonical" case: parse, then canonicalize + hash.
/// Returns ("ok", canonical, hash) | ("refused", code, "").
fn rust_canonical(input: &str) -> (String, String, String) {
    match parse_json(input) {
        Ok(value) => match canonicalize(&value) {
            Ok(text) => ("ok".into(), text.clone(), sha256_hex(text.as_bytes())),
            Err(e) => ("refused".into(), e.code.to_string(), String::new()),
        },
        Err(e) => ("refused".into(), e.code.to_string(), String::new()),
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn byte_exact_against_frozen_js_engine() {
    let battery = battery();
    let battery_json = canonicalize(&JsonValue::Array(
        battery.iter().map(Case::to_json).collect(),
    ))
    .unwrap();

    let battery_path = std::env::temp_dir().join(format!(
        "checkpoint-format-oracle-{}-{}.json",
        std::process::id(),
        "battery"
    ));
    std::fs::write(&battery_path, &battery_json).unwrap();

    let Some(output) = run_oracle(&battery_path) else {
        let message = "ORACLE TEST SKIPPED: `node` is not on PATH; byte-exactness against \
                       the frozen JS engine was NOT verified. Set CKPT_FORMAT_ORACLE=required \
                       to make this a hard failure.";
        eprintln!("WARNING: {message}");
        assert!(
            std::env::var("CKPT_FORMAT_ORACLE").as_deref() != Ok("required"),
            "{message}"
        );
        let _ = std::fs::remove_file(&battery_path);
        return;
    };
    let _ = std::fs::remove_file(&battery_path);

    let parsed = parse_json(&output).expect("oracle output must parse");
    let results = parsed.as_array().expect("oracle output is an array");
    assert_eq!(
        results.len(),
        battery.len(),
        "oracle must answer every case"
    );

    let mut failures = Vec::new();
    for result in results {
        let result = result.as_object().unwrap();
        let name = result.get("name").unwrap().as_str().unwrap().to_string();
        let status = result.get("status").unwrap().as_str().unwrap().to_string();
        let case = battery.iter().find(|c| c.name == name).unwrap();
        let check = match case.kind {
            "canonical" => {
                let (rust_status, rust_text, rust_hash) = rust_canonical(&case.input);
                match status.as_str() {
                    "ok" => {
                        rust_status == "ok"
                            && rust_text == result.get("canonical").unwrap().as_str().unwrap()
                            && rust_hash == result.get("hash").unwrap().as_str().unwrap()
                    }
                    "refused" => {
                        rust_status == "refused"
                            && rust_text == result.get("code").unwrap().as_str().unwrap()
                    }
                    // JS raw SyntaxError: we must refuse with some json/* or
                    // canonical/* code (the Rust spelling of the same event).
                    "parse-error" => {
                        rust_status == "refused"
                            && (rust_text.starts_with("json/")
                                || rust_text.starts_with("canonical/"))
                    }
                    other => panic!("unknown oracle status {other}"),
                }
            }
            "encode_uri" => {
                status == "ok"
                    && encode_uri_component(&case.input)
                        == result.get("out").unwrap().as_str().unwrap()
            }
            "head_name" => match status.as_str() {
                "ok" => {
                    head_filename(&case.input).ok().as_deref()
                        == Some(result.get("filename").unwrap().as_str().unwrap())
                }
                "refused" => {
                    let rust = head_filename(&case.input).unwrap_err();
                    rust.code == result.get("code").unwrap().as_str().unwrap()
                }
                other => panic!("unknown oracle status {other}"),
            },
            "numstr" => {
                status == "ok" && {
                    let parsed = case.input.parse::<f64>().unwrap();
                    js_number_to_string(parsed) == result.get("out").unwrap().as_str().unwrap()
                }
            }
            "stringify" => {
                status == "ok" && {
                    let value = parse_json(&case.input).unwrap();
                    stringify_json(&value).unwrap() == result.get("out").unwrap().as_str().unwrap()
                }
            }
            other => panic!("unknown case kind {other}"),
        };
        if !check {
            let rust_side = match case.kind {
                "canonical" => format!("{:?}", rust_canonical(&case.input)),
                "encode_uri" => encode_uri_component(&case.input),
                "head_name" => format!("{:?}", head_filename(&case.input)),
                "numstr" => js_number_to_string(case.input.parse().unwrap()),
                "stringify" => stringify_json(&parse_json(&case.input).unwrap()).unwrap(),
                _ => unreachable!(),
            };
            failures.push(format!(
                "  case {name:?} ({} {:?}): rust={rust_side} js-status={status}",
                case.kind, case.input
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "oracle mismatches against the frozen JS engine:\n{}",
        failures.join("\n")
    );
}

/// Node must also agree with our parser on the lone-surrogate divergence:
/// JS ACCEPTS `"\ud800"` (and canonicalizes it with the escape re-emitted);
/// Rust refuses per INTERFACES.md ("decoding JSON containing them is a
/// refusal, not a lossy conversion"). This test pins BOTH sides of that
/// deliberate divergence so it can never silently flip.
#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn lone_surrogate_divergence_is_pinned() {
    assert_eq!(
        parse_json(r#""\ud800""#).unwrap_err().code,
        "json/lone-surrogate"
    );
    let probe = "try { const v = JSON.parse('\"\\\\ud800\"'); \
                 const { canonicalize } = await import(process.env.ENGINE_DIR + '/canonical.mjs'); \
                 console.log('js-accepts:' + canonicalize(v)); \
                 } catch (e) { console.log('js-refuses:' + (e.code ?? e.name)); }";
    match Command::new("node")
        .args(["--input-type=module", "-e", probe])
        .env("ENGINE_DIR", engine_dir())
        .output()
    {
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.starts_with("js-accepts:"),
                "expected the JS to keep accepting lone surrogates (the pinned divergence); \
                 if the frozen engine changed, re-pin this: {stdout}"
            );
        }
        _ => {
            eprintln!("WARNING: node unavailable; lone-surrogate JS side not re-verified");
            assert!(std::env::var("CKPT_FORMAT_ORACLE").as_deref() != Ok("required"));
        }
    }
}

/// The retired JS engine, reached only by `#[ignore]`d differential tests.
fn js_oracle(rel: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("CHECKPOINT_JS_ORACLE")
        .expect("set CHECKPOINT_JS_ORACLE to the retired JS checkpoint-engine package directory");
    std::path::PathBuf::from(dir).join(rel)
}

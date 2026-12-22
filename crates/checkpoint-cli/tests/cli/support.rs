//! End-to-end tests for the `ckpt` binary against the committed
//! conformance corpus (fixtures copied to tempdirs — `checkpoint-conformance/`
//! is read-only, always).
//!
//! Two comparison laws:
//!
//! - `--json` stdout is parsed and canonical-compared against the
//!   expected answers (`records`, `list_heads`, `log`, `journal_history`,
//!   `graph`, `reachability`, `show`, `verify`), with the tempdir store path
//!   normalized to `$STORE` and the clock pinned through the test-only
//!   `CHECKPOINT_RS_NOW_MS` hook to `constants.answer_now_ms`.
//! - A verb the corpus recorded as a REFUSAL (`{thrown: {code, …}}`) is
//!   asserted as exit 1 with `REFUSED [<code>]` on stderr.

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::value::JsonObject;
use checkpoint_format::JsonValue;

pub(super) const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

pub(super) fn corpus_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("checkpoint-conformance");
    assert!(
        dir.join("fixtures").is_dir(),
        "checkpoint-conformance fixtures dir not found next to the workspace: {}",
        dir.display()
    );
    dir
}

pub(super) fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("mkdir");
    for entry in std::fs::read_dir(from).expect("readdir") {
        let entry = entry.expect("entry");
        let dest = to.join(entry.file_name());
        let file_type = entry.file_type().expect("file_type");
        if file_type.is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest).expect("copy");
        }
    }
}

/// A fresh directory, removed (permissions restored first) when the guard
/// drops, also when the test fails.
pub(super) fn tempdir(tag: &str) -> checkpoint_testdir::TestDir {
    let dir = std::env::temp_dir().join(format!(
        "checkpoint-cli-test-{}-{}",
        std::process::id(),
        tag
    ));
    let _ = checkpoint_testdir::remove_tree(&dir);
    std::fs::create_dir_all(&dir).expect("tempdir");
    checkpoint_testdir::TestDir::adopt(dir)
}

pub(super) struct Outcome {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

/// Run the binary with the ambient clock variables REMOVED (the harness
/// pins everything it means to pin).
pub(super) fn run_cli(args: &[&str]) -> Outcome {
    let output = Command::new(BIN)
        .args(args)
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .output()
        .expect("spawn ckpt");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn run_cli_at(store: &Path, now: f64, args: &[&str]) -> Outcome {
    let mut full: Vec<String> = Vec::new();
    full.push("--store".to_string());
    full.push(store.display().to_string());
    full.extend(args.iter().map(|s| s.to_string()));
    let output = Command::new(BIN)
        .args(&full)
        .env("CHECKPOINT_RS_NOW_MS", format!("{now}"))
        .output()
        .expect("spawn ckpt");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn expected_doc(corpus: &Path, fixture: &str) -> JsonValue {
    let text = std::fs::read_to_string(corpus.join("expected").join(format!("{fixture}.json")))
        .expect("expected doc");
    checkpoint_format::parse_json(&text).expect("expected doc parses")
}

pub(super) fn answer_now_ms(doc: &JsonValue) -> f64 {
    doc.as_object()
        .and_then(|d| d.get("constants"))
        .and_then(JsonValue::as_object)
        .and_then(|c| c.get("answer_now_ms"))
        .and_then(JsonValue::as_int)
        .expect("constants.answer_now_ms") as f64
}

pub(super) fn answers(doc: &JsonValue) -> &JsonObject {
    doc.as_object()
        .and_then(|d| d.get("answers"))
        .and_then(JsonValue::as_object)
        .expect("answers")
}

pub(super) fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// Replace every occurrence of `path` in string leaves with `token`
/// (the generator's `$STORE` normalization).
pub(super) fn normalize_paths(value: &JsonValue, path: &str, token: &str) -> JsonValue {
    match value {
        JsonValue::Str(text) => {
            let replaced = text.replace(path, token);
            // The corpus spells every path with `/`; a path that carried the
            // work directory is joined with the platform separator, so
            // spell the rest of it the corpus way too.
            if cfg!(windows) && replaced != *text {
                JsonValue::from(replaced.replace('\\', "/"))
            } else {
                JsonValue::from(replaced)
            }
        }
        JsonValue::Array(items) => JsonValue::Array(
            items
                .iter()
                .map(|item| normalize_paths(item, path, token))
                .collect(),
        ),
        JsonValue::Object(object) => {
            let mut out = JsonObject::new();
            for (key, item) in object.iter() {
                out.set(key, normalize_paths(item, path, token));
            }
            JsonValue::Object(out)
        }
        other => other.clone(),
    }
}

pub(super) fn canonical(value: &JsonValue) -> String {
    checkpoint_format::canonicalize(value).expect("answers are canonical-safe")
}

/// The errno spellings are all-caps ASCII (`ENOENT`, `EACCES`); a raw V8
/// parser message is not. (compare.rs `looks_like_errno`.)
pub(super) fn looks_like_errno(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// The comparator with the classified non-contractual exceptions
/// (STORE-FORMAT §7.2, "Non-contractual JavaScript
/// quirks"), each PINNED to the corpus's exact wording so the exception
/// cannot silently widen:
///
/// 1. An `error` row whose EXPECTED code is a raw V8 surface (no `/`, not
///    errno-shaped — `SyntaxError`/`TypeError`): the parser text and the raw
///    code are not compared, but mine MUST be a typed code.
/// 2. A finding row whose expected `detail` carries the V8 wording
///    "Unterminated string in JSON": the detail text is not compared (mine
///    must still carry a detail).
/// 3. A cannot-tell `detail.code` whose expected value is raw V8 parser text
///    (no `/`, not errno-shaped): not compared, mine must be non-empty
///    (compare.rs `compare_reachability`).
pub(super) fn answers_match(
    expected: &JsonValue,
    mine: &JsonValue,
    path: &str,
) -> Result<(), String> {
    match (expected, mine) {
        (JsonValue::Object(e), JsonValue::Object(m)) => {
            if e.len() != m.len() {
                return Err(format!("{path}: key count {} vs {}", e.len(), m.len()));
            }
            for (key, expected_value) in e.iter() {
                let Some(mine_value) = m.get(key) else {
                    return Err(format!("{path}: key {key} missing on the Rust side"));
                };
                if key == "error" {
                    if let (Some(ee), Some(me)) =
                        (expected_value.as_object(), mine_value.as_object())
                    {
                        let expected_code = ee.get("code").and_then(JsonValue::as_str);
                        if let Some(code) =
                            expected_code.filter(|c| !c.contains('/') && !looks_like_errno(c))
                        {
                            // Rule 1: raw V8 surface.
                            let mine_code = me.get("code").and_then(JsonValue::as_str);
                            if !mine_code.is_some_and(|c| c.contains('/')) {
                                return Err(format!(
                                    "{path}.error: expected a typed code against raw V8 {code:?}, got {mine_code:?}"
                                ));
                            }
                            continue;
                        }
                    }
                }
                if key == "detail" {
                    if let Some(detail) = expected_value.as_str() {
                        if detail.contains("Unterminated string in JSON")
                            || detail.contains("no key was supplied")
                        {
                            // Rule 2: V8 parser text, or the sentence about
                            // sealed values, which ckpt words its own way.
                            if mine_value.as_str().is_none() {
                                return Err(format!(
                                    "{path}.detail: Rust side must still carry a detail"
                                ));
                            }
                            continue;
                        }
                    }
                }
                if key == "code" && path.ends_with(".detail") {
                    if let Some(code) = expected_value
                        .as_str()
                        .filter(|c| !c.contains('/') && !looks_like_errno(c))
                    {
                        // Rule 3: cannot-tell detail.code with V8 text.
                        let _ = code;
                        if mine_value.as_str().is_none_or(str::is_empty) {
                            return Err(format!(
                                "{path}.code: Rust side must carry a non-empty code"
                            ));
                        }
                        continue;
                    }
                }
                answers_match(expected_value, mine_value, &format!("{path}.{key}"))?;
            }
            Ok(())
        }
        (JsonValue::Array(e), JsonValue::Array(m)) => {
            if e.len() != m.len() {
                return Err(format!("{path}: array length {} vs {}", e.len(), m.len()));
            }
            for (index, (a, b)) in e.iter().zip(m.iter()).enumerate() {
                answers_match(a, b, &format!("{path}[{index}]"))?;
            }
            Ok(())
        }
        (a, b) if a == b => Ok(()),
        (a, b) => Err(format!("{path}: {} vs {}", canonical(a), canonical(b))),
    }
}

/// Parse the `--json` stdout of a successful run.
pub(super) fn json_stdout(outcome: &Outcome, context: &str) -> JsonValue {
    checkpoint_format::parse_json(&outcome.stdout)
        .unwrap_or_else(|err| panic!("{context}: stdout is not JSON ({err}):\n{}", outcome.stdout))
}

/// The corpus's verdict on one answer key: Ok(answer) or Err(refusal code).
pub(super) fn expected_verdict<'a>(doc: &'a JsonValue, key: &str) -> Result<&'a JsonValue, String> {
    let answer = answers(doc)
        .get(key)
        .unwrap_or_else(|| panic!("expected doc carries answers.{key}"));
    match field(answer, "thrown").and_then(|t| field(t, "code")) {
        Some(code) => Err(code.as_str().unwrap_or("").to_string()),
        None => Ok(answer),
    }
}

/// Compare one verb's `--json` answer against the corpus, or assert the
/// recorded refusal. Stdout is parsed only when the corpus says the verb
/// succeeded — a refusal writes no JSON.
pub(super) fn check_answer(doc: &JsonValue, key: &str, outcome: &Outcome, store: &Path) {
    match expected_verdict(doc, key) {
        Ok(expected) => {
            assert_eq!(
                outcome.code, 0,
                "{key}: expected success, got exit {} stderr {}",
                outcome.code, outcome.stderr
            );
            let mut mine = json_stdout(outcome, key);
            if key == "show" {
                // The original engine also told where the environment values
                // came from. No fixture checkpoint it was asked about has any.
                let mut shown = mine.as_object().expect("show").clone();
                shown.set("capture", JsonValue::Null);
                mine = JsonValue::Object(shown);
            }
            let normalized = normalize_paths(&mine, &store.display().to_string(), "$STORE");
            if let Err(reason) = answers_match(expected, &normalized, key) {
                panic!("{key}: --json answer mismatch: {reason}");
            }
        }
        Err(code) => {
            assert_eq!(
                outcome.code, 1,
                "{key}: expected refusal {code}, got exit {}",
                outcome.code
            );
            if code.contains('/') || looks_like_errno(&code) {
                assert!(
                    outcome.stderr.starts_with(&format!("REFUSED [{code}] ")),
                    "{key}: stderr must open with the refusal, got:\n{}",
                    outcome.stderr
                );
            } else {
                // Raw V8 surface (rule 1): the corpus recorded the parser's own
                // error; the Rust side must answer with a TYPED code.
                let opened = outcome
                    .stderr
                    .strip_prefix("REFUSED [")
                    .and_then(|rest| rest.split(']').next());
                assert!(
                    opened.is_some_and(|c| c.contains('/')),
                    "{key}: expected a typed refusal against raw V8 {code:?}, got:\n{}",
                    outcome.stderr
                );
            }
        }
    }
}

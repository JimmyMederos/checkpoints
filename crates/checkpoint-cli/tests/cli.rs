//! End-to-end tests for the `checkpoint-rs` binary against the frozen
//! conformance corpus (fixtures copied to tempdirs — `checkpoint-conformance/`
//! is read-only, always).
//!
//! Two comparison laws:
//!
//! - `--json` stdout is parsed and canonical-compared against the lane C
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

const BIN: &str = env!("CARGO_BIN_EXE_checkpoint-rs");

fn corpus_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("checkpoint-conformance");
    dir.join("fixtures").is_dir().then_some(dir)
}

fn copy_dir(from: &Path, to: &Path) {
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

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "checkpoint-cli-test-{}-{}",
        std::process::id(),
        tag
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("tempdir");
    dir
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Run the binary with the ambient key/clock variables REMOVED (the harness
/// pins everything it means to pin).
fn run_cli(args: &[&str]) -> Outcome {
    let output = Command::new(BIN)
        .args(args)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .output()
        .expect("spawn checkpoint-rs");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn run_cli_at(store: &Path, now: f64, args: &[&str]) -> Outcome {
    let mut full: Vec<String> = Vec::new();
    full.push("--store".to_string());
    full.push(store.display().to_string());
    full.extend(args.iter().map(|s| s.to_string()));
    let output = Command::new(BIN)
        .args(&full)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env("CHECKPOINT_RS_NOW_MS", format!("{now}"))
        .output()
        .expect("spawn checkpoint-rs");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn expected_doc(corpus: &Path, fixture: &str) -> JsonValue {
    let text = std::fs::read_to_string(corpus.join("expected").join(format!("{fixture}.json")))
        .expect("expected doc");
    checkpoint_format::parse_json(&text).expect("expected doc parses")
}

fn answer_now_ms(doc: &JsonValue) -> f64 {
    doc.as_object()
        .and_then(|d| d.get("constants"))
        .and_then(JsonValue::as_object)
        .and_then(|c| c.get("answer_now_ms"))
        .and_then(JsonValue::as_int)
        .expect("constants.answer_now_ms") as f64
}

fn answers(doc: &JsonValue) -> &JsonObject {
    doc.as_object()
        .and_then(|d| d.get("answers"))
        .and_then(JsonValue::as_object)
        .expect("answers")
}

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// Replace every occurrence of `path` in string leaves with `token`
/// (the generator's `$STORE` normalization).
fn normalize_paths(value: &JsonValue, path: &str, token: &str) -> JsonValue {
    match value {
        JsonValue::Str(text) => JsonValue::from(text.replace(path, token)),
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

fn canonical(value: &JsonValue) -> String {
    checkpoint_format::canonicalize(value).expect("answers are canonical-safe")
}

/// The errno spellings are all-caps ASCII (`ENOENT`, `EACCES`); a raw V8
/// parser message is not. (compare.rs `looks_like_errno`.)
fn looks_like_errno(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// The comparator with lane C's classified non-contractual exceptions
/// (VALID-V1-STORE §7.2 D5 / §9 CL-3,CL-4 — "Non-contractual JavaScript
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
fn answers_match(expected: &JsonValue, mine: &JsonValue, path: &str) -> Result<(), String> {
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
                        if detail.contains("Unterminated string in JSON") {
                            // Rule 2: V8 parser text.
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
fn json_stdout(outcome: &Outcome, context: &str) -> JsonValue {
    checkpoint_format::parse_json(&outcome.stdout)
        .unwrap_or_else(|err| panic!("{context}: stdout is not JSON ({err}):\n{}", outcome.stdout))
}

/// The corpus's verdict on one answer key: Ok(answer) or Err(refusal code).
fn expected_verdict<'a>(doc: &'a JsonValue, key: &str) -> Result<&'a JsonValue, String> {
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
fn check_answer(doc: &JsonValue, key: &str, outcome: &Outcome, store: &Path) {
    match expected_verdict(doc, key) {
        Ok(expected) => {
            assert_eq!(
                outcome.code, 0,
                "{key}: expected success, got exit {} stderr {}",
                outcome.code, outcome.stderr
            );
            let mine = json_stdout(outcome, key);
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
                // Raw V8 surface (rule 1): the JS recorded the parser's own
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

#[test]
fn json_answers_match_the_corpus() {
    let Some(corpus) = corpus_dir() else {
        eprintln!(
            "SKIP-LOUD: checkpoint-conformance fixtures not found next to the workspace; \
             CLI corpus cross-check not run"
        );
        return;
    };
    let mut fixtures: Vec<String> = std::fs::read_dir(corpus.join("fixtures"))
        .expect("fixtures dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    fixtures.sort();
    assert_eq!(fixtures.len(), 14, "the corpus pins fourteen fixtures");

    for fixture in &fixtures {
        let doc = expected_doc(&corpus, fixture);
        let now = answer_now_ms(&doc);
        let work = tempdir(fixture);
        let store = work.join("store");
        copy_dir(&corpus.join("fixtures").join(fixture), &store);

        // ids — the lane C `records` answer shape.
        let outcome = run_cli_at(&store, now, &["ids", "--json"]);
        check_answer(&doc, "records", &outcome, &store);

        // heads — `store.listHeads({against: "main"})`.
        let outcome = run_cli_at(&store, now, &["heads", "--json"]);
        check_answer(&doc, "list_heads", &outcome, &store);

        // log — windowed against the pinned clock.
        let outcome = run_cli_at(&store, now, &["log", "--json"]);
        check_answer(&doc, "log", &outcome, &store);

        // show — resolve + record + planRestore + captureProvenance.
        let outcome = run_cli_at(&store, now, &["show", "--json"]);
        check_answer(&doc, "show", &outcome, &store);

        // graph — full detail, default budget.
        let outcome = run_cli_at(&store, now, &["graph", "--json"]);
        check_answer(&doc, "graph", &outcome, &store);

        // reachability — roots + the collector's walk.
        let outcome = run_cli_at(&store, now, &["reachability", "--json"]);
        check_answer(&doc, "reachability", &outcome, &store);

        // verify — WITHOUT a key. Every fixture but full-lanes carries no
        // sealed entries, so `answers.verify` is the no-key answer; full-lanes
        // compares against `verify_without_key` (the committed cannot-tell).
        let outcome = run_cli_at(&store, now, &["verify", "--json"]);
        let mine = json_stdout(&outcome, "verify");
        let key = if fixture == "full-lanes" {
            "verify_without_key"
        } else {
            "verify"
        };
        match expected_verdict(&doc, key) {
            Ok(expected) => {
                // The corpus ran `answers.verify` WITH the conformance key;
                // this run is keyless, so the ONE tolerated delta is the
                // `key_supplied` flag itself. Overwriting it with the
                // expected value makes any OTHER difference still fail.
                let mut adjusted = mine.clone();
                if key == "verify" {
                    let mut object = adjusted.as_object().expect("verdict").clone();
                    object.set(
                        "key_supplied",
                        field(expected, "key_supplied")
                            .cloned()
                            .unwrap_or(JsonValue::Bool(false)),
                    );
                    adjusted = JsonValue::Object(object);
                }
                let normalized = normalize_paths(&adjusted, &store.display().to_string(), "$STORE");
                if let Err(reason) = answers_match(expected, &normalized, key) {
                    panic!("{key}: --json mismatch on fixture {fixture}: {reason}");
                }
                let state = field(expected, "state").and_then(JsonValue::as_str);
                let want = match state {
                    Some("damaged") => 1,
                    Some("cannot-tell") => 3,
                    _ => 0,
                };
                assert_eq!(
                    outcome.code, want,
                    "verify exit code on {fixture} (state {state:?})"
                );
            }
            Err(code) => {
                panic!("{key}: corpus recorded a refusal {code}; the CLI test does not expect one")
            }
        }

        // journal — only fixtures that recorded the answer key.
        if answers(&doc).get("journal_history").is_some() {
            let outcome = run_cli_at(&store, now, &["journal", "--json", "--all"]);
            assert_eq!(outcome.code, 0, "journal on {fixture}: {}", outcome.stderr);
            let mine = json_stdout(&outcome, "journal");
            let expected = answers(&doc)
                .get("journal_history_all")
                .expect("journal_history_all");
            let mine_mapped = JsonValue::Object(JsonObject::from([
                (
                    "entries",
                    field(&mine, "history").cloned().unwrap_or(JsonValue::Null),
                ),
                (
                    "window",
                    field(&mine, "window").cloned().unwrap_or(JsonValue::Null),
                ),
            ]));
            assert_eq!(
                canonical(&mine_mapped),
                canonical(expected),
                "journal --all mismatch on {fixture}"
            );
        }

        // log_all / log_exercise where recorded.
        if answers(&doc).get("log_all").is_some() {
            let outcome = run_cli_at(&store, now, &["log", "--json", "--all"]);
            check_answer(&doc, "log_all", &outcome, &store);
        }
        if answers(&doc).get("log_experiment").is_some() {
            let outcome = run_cli_at(&store, now, &["log", "experiment", "--json"]);
            check_answer(&doc, "log_experiment", &outcome, &store);
        }
        if answers(&doc).get("show_first").is_some() {
            // show_first resolves the one parentless record by id.
            let expected = answers(&doc).get("show_first").expect("show_first");
            let root_id = field(expected, "record")
                .and_then(|r| field(r, "id"))
                .and_then(JsonValue::as_str)
                .expect("show_first record id");
            let outcome = run_cli_at(&store, now, &["show", root_id, "--json"]);
            check_answer(&doc, "show_first", &outcome, &store);
        }

        let _ = std::fs::remove_dir_all(&work);
    }
}

#[test]
fn verify_exit_codes_carry_the_three_answers() {
    let Some(corpus) = corpus_dir() else {
        eprintln!("SKIP-LOUD: corpus not found");
        return;
    };
    // intact → 0 (text mode, so the renderer is exercised too).
    let work = tempdir("exit-intact");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("scoped-save"), &store);
    let doc = expected_doc(&corpus, "scoped-save");
    let now = answer_now_ms(&doc);
    let outcome = run_cli_at(&store, now, &["verify"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains("INTACT"),
        "text render names the state:\n{}",
        outcome.stdout
    );
    let _ = std::fs::remove_dir_all(&work);

    // damaged → 1.
    let work = tempdir("exit-damaged");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("wrong-bytes"), &store);
    let outcome = run_cli_at(&store, now, &["verify"]);
    assert_eq!(outcome.code, 1, "damaged must exit 1: {}", outcome.stderr);
    let _ = std::fs::remove_dir_all(&work);

    // cannot-tell → 3. --quick can never say intact.
    let work = tempdir("exit-cannot-tell");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("scoped-save"), &store);
    let outcome = run_cli_at(&store, now, &["verify", "--quick"]);
    assert_eq!(outcome.code, 3, "--quick must exit 3: {}", outcome.stderr);
    assert!(
        !outcome.stdout.contains("INTACT"),
        "--quick can never print INTACT:\n{}",
        outcome.stdout
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn a_key_under_the_wrong_id_is_cannot_tell_never_damaged() {
    // CL-1 through the CLI surface: the full-lanes envelopes are sealed under
    // key id "conformance-key"; the CLI's id is "checkpoint-env". Supplying
    // the right BYTES under the wrong id must answer cannot-tell, not damage.
    let Some(corpus) = corpus_dir() else {
        eprintln!("SKIP-LOUD: corpus not found");
        return;
    };
    let work = tempdir("wrong-key-id");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("full-lanes"), &store);
    let key_file = work.join("key.bin");
    std::fs::write(&key_file, [0x03u8; 32]).expect("key file");
    let doc = expected_doc(&corpus, "full-lanes");
    let now = answer_now_ms(&doc);

    let outcome = run_cli_at(
        &store,
        now,
        &[
            "verify",
            "--key-file",
            &key_file.display().to_string(),
            "--json",
        ],
    );
    assert_eq!(
        outcome.code, 3,
        "wrong key id must exit 3: {}",
        outcome.stderr
    );
    let verdict = json_stdout(&outcome, "verify --key-file");
    assert_eq!(
        field(&verdict, "state").and_then(JsonValue::as_str),
        Some("cannot-tell")
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn unknown_command_is_a_two_with_usage() {
    let outcome = run_cli(&["defrag"]);
    assert_eq!(outcome.code, 2);
    assert!(
        outcome
            .stderr
            .starts_with("unknown command: defrag\n\ncheckpoint-rs"),
        "stderr:\n{}",
        outcome.stderr
    );
    // The mutation verbs are unknown here, deliberately.
    let outcome = run_cli(&["save"]);
    assert_eq!(outcome.code, 2);
}

#[test]
fn no_store_is_the_no_project_refusal_never_a_mint() {
    let work = tempdir("no-store");
    let absent = work.join("nothing-here");
    let outcome = run_cli_at(&absent, 0.0, &["heads"]);
    assert_eq!(outcome.code, 1);
    assert!(
        outcome
            .stderr
            .starts_with("REFUSED [cli/no-project] no store here yet"),
        "stderr:\n{}",
        outcome.stderr
    );
    assert!(
        !absent.exists(),
        "a read verb must never create the store directory"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn help_prints_usage_and_exits_zero() {
    let outcome = run_cli(&["help"]);
    assert_eq!(outcome.code, 0);
    assert!(outcome.stdout.starts_with("checkpoint-rs"));
    let outcome = run_cli(&["--help"]);
    assert_eq!(outcome.code, 0);
}

#[test]
fn flag_parser_refusals_are_typed() {
    let work = tempdir("flag-refusals");
    let store = work.join("store");
    if let Some(corpus) = corpus_dir() {
        copy_dir(&corpus.join("fixtures").join("scoped-save"), &store);
    }

    // A value-taking flag with no value.
    let outcome = run_cli(&["log", "--store", &store.display().to_string(), "--limit"]);
    assert_eq!(outcome.code, 1);
    assert!(
        outcome
            .stderr
            .starts_with("REFUSED [cli/flag-missing-value] --limit needs a value"),
        "stderr:\n{}",
        outcome.stderr
    );

    if corpus_dir().is_some() {
        // A non-numeric --limit is typed, never a NaN.
        let outcome = run_cli_at(&store, 0.0, &["log", "--limit", "abc"]);
        assert_eq!(outcome.code, 1);
        assert!(
            outcome
                .stderr
                .starts_with("REFUSED [cli/usage] --limit takes a whole number; got \"abc\""),
            "stderr:\n{}",
            outcome.stderr
        );

        // A non-finite --budget, the JS refusal ported.
        let outcome = run_cli_at(&store, 0.0, &["graph", "--budget", "abc"]);
        assert_eq!(outcome.code, 1);
        assert!(
            outcome
                .stderr
                .starts_with("REFUSED [cli/usage] --budget takes a number of bytes; got \"abc\""),
            "stderr:\n{}",
            outcome.stderr
        );
    }
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn text_modes_render_from_the_same_payload() {
    let Some(corpus) = corpus_dir() else {
        eprintln!("SKIP-LOUD: corpus not found");
        return;
    };
    let work = tempdir("text-modes");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("branched-graph"), &store);
    let doc = expected_doc(&corpus, "branched-graph");
    let now = answer_now_ms(&doc);

    // heads text: the picker line shape, current head starred.
    let outcome = run_cli_at(&store, now, &["heads"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains("* main"),
        "heads text stars the current head:\n{}",
        outcome.stdout
    );

    // log text: serial + ts + lanes.
    let outcome = run_cli_at(&store, now, &["log"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains('['),
        "log text renders lane brackets:\n{}",
        outcome.stdout
    );

    // graph text: the summary line.
    let outcome = run_cli_at(&store, now, &["graph"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains("checkpoints,") && outcome.stdout.contains("fork point"),
        "graph text opens with the summary:\n{}",
        outcome.stdout
    );

    // show text: the checkpoint headline.
    let outcome = run_cli_at(&store, now, &["show"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains("checkpoint "),
        "show text:\n{}",
        outcome.stdout
    );
    let _ = std::fs::remove_dir_all(&work);
}

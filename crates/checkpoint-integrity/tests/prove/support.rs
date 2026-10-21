//! Cross-check `prove` against the frozen conformance corpus (lane C's
//! fixtures + expected docs, READ-ONLY — every fixture store is copied to a
//! tempdir before the rehearsal touches it, and nothing here ever writes
//! into `checkpoint-conformance/`).
//!
//! Comparison law: both answers are canonicalized and string-compared after
//! replacing the tempdir work path with the `$WORK` token, mirroring the
//! generator's normalization (`checkpoint-conformance/gen/generate.mjs`).
//! `elapsed_ms` is 0 on both sides because the clock is pinned to
//! `constants.answer_now_ms`.
//!
//! The classified exceptions, each pinned narrow so it cannot silently
//! widen:
//!
//! - **Quarantine (lane E's read-only nucleus):** the JS CAS read moves a
//!   corrupt object into `quarantine/`; this port never quarantines. In a
//!   `prove/restore-refused` whose cause is `cas/corrupt-object`, exactly
//!   two leaves differ: `cause.detail.quarantined` (JS path vs `null`) and
//!   `cause.message` (`; quarantined` vs `; not quarantined (read-only
//!   nucleus)`). Both shapes are asserted before the leaves are tolerated.
//! - **Raw V8 parser text** (`truncated-record`'s `SyntaxError`):
//!   non-contractual per VALID-V1-STORE §7.2 D5 / §9 CL-3,CL-4. Mine must
//!   carry a typed `json/*` code; message text is not compared.

use std::path::{Path, PathBuf};

use checkpoint_format::value::JsonObject;
use checkpoint_format::JsonValue;
use checkpoint_history::error::Error;
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::prove::prove_checkpoint;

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

pub(super) fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "checkpoint-integrity-prove-{}-{}",
        std::process::id(),
        tag
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("tempdir");
    dir
}

pub(super) fn normalize_paths(value: &JsonValue, path: &str, token: &str) -> JsonValue {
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

pub(super) fn canonical(value: &JsonValue) -> String {
    checkpoint_format::canonicalize(value).expect("answers are canonical-safe")
}

pub(super) fn expected_doc(corpus: &Path, fixture: &str) -> JsonValue {
    let text = std::fs::read_to_string(corpus.join("expected").join(format!("{fixture}.json")))
        .expect("expected doc");
    checkpoint_format::parse_json(&text).expect("expected doc parses")
}

pub(super) fn answer_now_ms(doc: &JsonValue) -> f64 {
    doc.as_object()
        .and_then(|d| d.get("constants"))
        .and_then(|c| c.as_object())
        .and_then(|c| c.get("answer_now_ms"))
        .and_then(JsonValue::as_int)
        .expect("constants.answer_now_ms") as f64
}

pub(super) fn expected_answer<'a>(doc: &'a JsonValue, key: &str) -> &'a JsonValue {
    maybe_answer(doc, key).unwrap_or_else(|| panic!("expected doc carries answers.{key}"))
}

pub(super) fn maybe_answer<'a>(doc: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    doc.as_object()
        .and_then(|d| d.get("answers"))
        .and_then(|a| a.as_object())
        .and_then(|a| a.get(key))
}

pub(super) fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// The `thrown` shape of one error: `{code, message, detail?}`.
pub(super) fn thrown_json(err: &Error) -> JsonValue {
    match err {
        Error::Checkpoint(error) => {
            let mut out = JsonObject::from([
                ("code", JsonValue::from(error.code)),
                ("message", JsonValue::from(error.message.as_str())),
            ]);
            if !error.detail.is_empty() {
                out.set("detail", JsonValue::Object(error.detail.clone()));
            }
            JsonValue::Object(out)
        }
        Error::Io(error) => JsonValue::Object(JsonObject::from([
            ("code", JsonValue::from(checkpoint_format::os_code(error))),
            ("message", JsonValue::from(error.to_string())),
        ])),
    }
}

/// Compare a thrown refusal against the corpus `{thrown}` answer, applying
/// the two classified exceptions (see the module docs).
pub(super) fn compare_thrown(label: &str, mine: &Error, expected: &JsonValue, work: &Path) {
    let mine = normalize_paths(&thrown_json(mine), &work.display().to_string(), "$WORK");
    let expected_code = field(expected, "code").and_then(JsonValue::as_str);
    let mine_code = field(&mine, "code").and_then(JsonValue::as_str);

    if expected_code == Some("SyntaxError") {
        // Raw V8 parser surface: not contractual. Mine must be typed.
        assert!(
            mine_code.is_some_and(|code| code.starts_with("json/")),
            "{label}: expected a typed json/* code against raw V8 SyntaxError, got {mine_code:?}"
        );
        return;
    }
    assert_eq!(mine_code, expected_code, "{label}: thrown code");

    let corrupt_cause = field(expected, "detail")
        .and_then(|d| field(d, "cause"))
        .filter(|cause| {
            field(cause, "code").and_then(JsonValue::as_str) == Some("cas/corrupt-object")
        });
    let (mine, expected) = if let Some(cause) = corrupt_cause {
        // The quarantine divergence, pinned: assert both shapes BEFORE
        // tolerating the two leaves.
        let expected_message = field(cause, "message")
            .and_then(JsonValue::as_str)
            .expect("expected cause.message");
        let expected_prefix = expected_message
            .strip_suffix("; quarantined")
            .unwrap_or_else(|| panic!("{label}: JS cause.message lost its quarantine suffix"));
        assert!(
            field(cause, "detail")
                .and_then(|d| field(d, "quarantined"))
                .and_then(JsonValue::as_str)
                .is_some_and(|q| q.contains("/quarantine/")),
            "{label}: JS quarantined leaf lost its quarantine path shape"
        );
        let mine_cause = field(&mine, "detail")
            .and_then(|d| field(d, "cause"))
            .expect("mine carries a cause");
        let mine_message = field(mine_cause, "message")
            .and_then(JsonValue::as_str)
            .expect("mine cause.message");
        let mine_prefix = mine_message
            .strip_suffix("; not quarantined (this was a read-only check)")
            .unwrap_or_else(|| panic!("{label}: my cause.message lost its read-only suffix"));
        assert_eq!(
            mine_prefix, expected_prefix,
            "{label}: cause.message prefix"
        );
        assert_eq!(
            field(mine_cause, "detail").and_then(|d| field(d, "quarantined")),
            Some(&JsonValue::Null),
            "{label}: this nucleus never quarantines"
        );
        (
            blank_quarantine_leaves(&mine),
            blank_quarantine_leaves(expected),
        )
    } else {
        (mine, expected.clone())
    };
    let expected = with_product_command_name(&expected);
    assert_eq!(canonical(&mine), canonical(&expected), "{label}: thrown");
}

/// The corpus was written by the retired tool, whose command was
/// `checkpoint`; the product's is `ckpt`. A message that points at another
/// command may differ by that name and nothing else, so the expected side is
/// rewritten before the comparison.
fn with_product_command_name(expected: &JsonValue) -> JsonValue {
    const COMMANDS: [&str; 4] = ["verify", "diff", "gc", "restore-files"];
    let mut text = canonical(expected);
    for command in COMMANDS {
        text = text.replace(
            &format!("`checkpoint {command}`"),
            &format!("`ckpt {command}`"),
        );
    }
    checkpoint_format::parse_json(&text).expect("the rewrite keeps the document valid")
}

/// Replace the two quarantine-divergence leaves with a sentinel (after
/// `compare_thrown` has asserted their shapes).
pub(super) fn blank_quarantine_leaves(thrown: &JsonValue) -> JsonValue {
    let mut out = thrown.as_object().expect("thrown").clone();
    let mut detail = out
        .get("detail")
        .and_then(JsonValue::as_object)
        .expect("detail")
        .clone();
    let mut cause = detail
        .get("cause")
        .and_then(JsonValue::as_object)
        .expect("cause")
        .clone();
    cause.set("message", JsonValue::from("<quarantine-message>"));
    let mut cause_detail = cause
        .get("detail")
        .and_then(JsonValue::as_object)
        .expect("cause.detail")
        .clone();
    cause_detail.set("quarantined", JsonValue::from("<quarantined>"));
    cause.set("detail", JsonValue::Object(cause_detail));
    detail.set("cause", JsonValue::Object(cause));
    out.set("detail", JsonValue::Object(detail));
    JsonValue::Object(out)
}

/// Run prove exactly as the generator does: `into` under the work dir, no
/// tree comparison, the clock pinned.
pub(super) fn run_prove(store: &StoreReader, into: &Path, now: f64) -> Result<JsonValue, Error> {
    prove_checkpoint(store, None, Some(into), false, None, || now)
}

#[cfg(unix)]
pub(super) fn plant_symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("symlink");
}

#[cfg(windows)]
pub(super) fn plant_symlink(target: &Path, link: &Path) {
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, link).expect("symlink");
    } else {
        std::os::windows::fs::symlink_file(target, link).expect("symlink");
    }
}

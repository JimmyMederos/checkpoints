//! Gate 2 acceptance: the three blocked conformance rows
//! (`diff_c1_to_c2_files`, `diff_c1_to_c2_hunks`, `diff_since_fork`) must be
//! STRUCTURALLY EQUAL — `checkpoint-conformance/src/compare.rs` semantics,
//! object key order ignored — to the committed expected answers, computed from
//! the committed fixture store bytes (never regenerated).
//!
//! The comparator is mirrored locally because `checkpoint-conformance` sits a
//! layer above this crate and cannot be a test dependency without inverting
//! the write-authority boundary. [`first_mismatch`] is a line-for-line port of
//! `compare.rs::first_mismatch`.

use std::path::PathBuf;

use checkpoint_diff::{diff_checkpoints, diff_since_fork, Detail, DiffOptions};
use checkpoint_format::parse_json;
use checkpoint_format::value::JsonValue;
use checkpoint_history::store::StoreReader;

const FIXTURE_REL: &str = "../../checkpoint-conformance/fixtures/diff-and-fork";
const EXPECTED_REL: &str = "../../checkpoint-conformance/expected/diff-and-fork.json";

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_REL)
}

fn expected_answers() -> JsonValue {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(EXPECTED_REL);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));
    parse_json(&text).expect("expected doc parses")
}

/// First mismatch between two values (compare.rs semantics): deterministic
/// JSON-path-ish string; None means structurally equal, object key order
/// ignored.
pub fn first_mismatch(expected: &JsonValue, actual: &JsonValue, path: &str) -> Option<String> {
    match (expected, actual) {
        (JsonValue::Null, JsonValue::Null) => None,
        (JsonValue::Bool(a), JsonValue::Bool(b)) if a == b => None,
        (JsonValue::Int(a), JsonValue::Int(b)) if a == b => None,
        (JsonValue::Str(a), JsonValue::Str(b)) if a == b => None,
        (JsonValue::Array(a), JsonValue::Array(b)) => {
            if a.len() != b.len() {
                return Some(format!(
                    "{path}: array length expected {} got {}",
                    a.len(),
                    b.len()
                ));
            }
            for (index, (ea, aa)) in a.iter().zip(b.iter()).enumerate() {
                if let Some(found) = first_mismatch(ea, aa, &format!("{path}[{index}]")) {
                    return Some(found);
                }
            }
            None
        }
        (JsonValue::Object(a), JsonValue::Object(b)) => {
            for (key, ea) in a.iter() {
                match b.get(key) {
                    None => return Some(format!("{path}.{key}: missing in the Rust answer")),
                    Some(aa) => {
                        if let Some(found) = first_mismatch(ea, aa, &format!("{path}.{key}")) {
                            return Some(found);
                        }
                    }
                }
            }
            for (key, _) in b.iter() {
                if a.get(key).is_none() {
                    return Some(format!("{path}.{key}: unexpected key in the Rust answer"));
                }
            }
            None
        }
        _ => Some(format!("{path}: expected {expected:?} got {actual:?}")),
    }
}

fn assert_answer(key: &str, produced: Result<JsonValue, checkpoint_history::error::Error>) {
    let answers = expected_answers();
    let expected = answers
        .as_object()
        .and_then(|doc| doc.get("answers"))
        .and_then(|answers| answers.as_object())
        .and_then(|answers| answers.get(key))
        .unwrap_or_else(|| panic!("expected doc lacks key {key}"));
    let actual = match produced {
        Ok(value) => value,
        Err(error) => panic!("{key}: the port refused where the JS answered: {error}"),
    };
    // The generator normalized nothing here (no $STORE paths in diff answers).
    match first_mismatch(expected, &actual, key) {
        None => {}
        Some(found) => panic!("{key}: {found}\nactual:\n{}", {
            checkpoint_format::stringify_json(&actual).unwrap_or_default()
        }),
    }
}

#[test]
fn diff_c1_to_c2_files_matches_expected() {
    let store = StoreReader::new(fixture_dir());
    let c1 = "0a382d8865b69b2e4b7f6d01e73b2e163f9fdf6f818b794f9882214b472859e3";
    let c2 = "b5ba9a31df802e9de1c85fcb614db9dffd33e719e19e3a07b7679eec68a3f6bf";
    let options = DiffOptions {
        detail: Detail::Files,
        ..DiffOptions::default()
    };
    let produced = diff_checkpoints(&store, Some(c1), c2, &options);
    assert_answer("diff_c1_to_c2_files", produced);
}

#[test]
fn diff_c1_to_c2_hunks_matches_expected() {
    let store = StoreReader::new(fixture_dir());
    let c1 = "0a382d8865b69b2e4b7f6d01e73b2e163f9fdf6f818b794f9882214b472859e3";
    let c2 = "b5ba9a31df802e9de1c85fcb614db9dffd33e719e19e3a07b7679eec68a3f6bf";
    let options = DiffOptions {
        detail: Detail::Hunks,
        ..DiffOptions::default()
    };
    let produced = diff_checkpoints(&store, Some(c1), c2, &options);
    assert_answer("diff_c1_to_c2_hunks", produced);
}

#[test]
fn diff_since_fork_matches_expected() {
    let store = StoreReader::new(fixture_dir());
    let options = DiffOptions {
        detail: Detail::Files,
        ..DiffOptions::default()
    };
    let produced = diff_since_fork(&store, Some("side"), Some("main"), &options);
    assert_answer("diff_since_fork", produced);
}

//! Cross-check `verify` against the frozen conformance corpus (lane C's
//! fixtures + expected docs, READ-ONLY — every fixture store is copied to a
//! tempdir before the walk touches it, and nothing here ever writes into
//! `checkpoint-conformance/`).
//!
//! Comparison law: both answers are canonicalized (object key order is
//! non-contractual, CL-9) and string-compared after replacing the tempdir
//! store path with the `$STORE` token, mirroring the generator's
//! normalization (`checkpoint-conformance/gen/generate.mjs`). `elapsed_ms`
//! is 0 on both sides because the clock is pinned to
//! `constants.answer_now_ms`.
//!
//! The ONE classified exception: `truncated-record` findings' `detail`
//! carries raw V8 parser text on the JS side (`Unterminated string in JSON
//! at position 291 …`) and the typed `json/malformed` wording here —
//! non-contractual per VALID-V1-STORE §7.2 D5 / §9 CL-3,CL-4. For that
//! fixture only, findings compare with `detail` stripped (and this test
//! asserts the expected detail really is the V8 wording, so the exception
//! cannot silently widen).

use std::path::{Path, PathBuf};

use checkpoint_format::value::JsonObject;
use checkpoint_format::JsonValue;
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::envelope::StaticKeyProvider;
use checkpoint_integrity::verify::verify_store;

fn corpus_dir() -> PathBuf {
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
        "checkpoint-integrity-corpus-{}-{}",
        std::process::id(),
        tag
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("tempdir");
    dir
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

/// The pinned conformance key (`conformance-key` v1 = 32 bytes of 0x03).
fn conformance_provider() -> StaticKeyProvider {
    StaticKeyProvider::new().insert("conformance-key", "1", &[0x03; 32])
}

fn expected_doc(corpus: &Path, fixture: &str) -> JsonValue {
    let text = std::fs::read_to_string(corpus.join("expected").join(format!("{fixture}.json")))
        .expect("expected doc");
    checkpoint_format::parse_json(&text).expect("expected doc parses")
}

fn answer_now_ms(doc: &JsonValue) -> f64 {
    doc.as_object()
        .and_then(|d| d.get("constants"))
        .and_then(|c| c.as_object())
        .and_then(|c| c.get("answer_now_ms"))
        .and_then(JsonValue::as_int)
        .expect("constants.answer_now_ms") as f64
}

fn expected_answer<'a>(doc: &'a JsonValue, key: &str) -> &'a JsonValue {
    doc.as_object()
        .and_then(|d| d.get("answers"))
        .and_then(|a| a.as_object())
        .and_then(|a| a.get(key))
        .unwrap_or_else(|| panic!("expected doc carries answers.{key}"))
}

/// Strip `detail` from every finding row (the truncated-record exception).
fn strip_finding_details(value: &JsonValue) -> JsonValue {
    let object = value.as_object().expect("verdict object");
    let mut out = JsonObject::new();
    for (key, item) in object.iter() {
        if key == "findings" {
            let rows = item
                .as_array()
                .expect("findings array")
                .iter()
                .map(|row| {
                    let mut row = row.as_object().expect("finding object").clone();
                    row.remove("detail");
                    JsonValue::Object(row)
                })
                .collect();
            out.set("findings", JsonValue::Array(rows));
        } else {
            out.set(key, item.clone());
        }
    }
    JsonValue::Object(out)
}

#[test]
fn verify_matches_the_corpus() {
    let corpus = corpus_dir();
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
    assert_eq!(fixtures.len(), 17, "the corpus pins seventeen fixtures");

    for fixture in &fixtures {
        let doc = expected_doc(&corpus, fixture);
        // Gate-2 writer-journey fixtures carry only writer_* keys; verify
        // coverage for them is gated in checkpoint-conformance.
        let doc_answers = doc.as_object().and_then(|d| d.get("answers"));
        if !doc_answers
            .and_then(|a| a.as_object())
            .is_some_and(|a| a.contains_key("verify"))
        {
            continue;
        }
        let now = answer_now_ms(&doc);
        let work = tempdir(fixture);
        let store_copy = work.join("store");
        copy_dir(&corpus.join("fixtures").join(fixture), &store_copy);

        let store = StoreReader::new(&store_copy);
        let provider = conformance_provider();
        let verdict = verify_store(&store, Some(&provider), true, || now).expect("verify");
        let store_path = store_copy.display().to_string();
        let mine = normalize_paths(&verdict, &store_path, "$STORE");
        let expected = expected_answer(&doc, "verify").clone();

        if fixture == "truncated-record" {
            // The exception must stay honest: the expected finding details
            // really are the raw V8 parser wording.
            let findings = expected
                .as_object()
                .and_then(|v| v.get("findings"))
                .and_then(JsonValue::as_array)
                .expect("expected findings");
            assert!(
                findings.iter().any(|row| row
                    .as_object()
                    .and_then(|r| r.get("detail"))
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d.contains("Unterminated string in JSON"))),
                "truncated-record exception requires the V8 wording on the JS side"
            );
            assert_eq!(
                canonical(&strip_finding_details(&mine)),
                canonical(&strip_finding_details(&expected)),
                "truncated-record verify mismatch (details stripped per CL-3/CL-4)"
            );
        } else {
            assert_eq!(
                canonical(&mine),
                canonical(&expected),
                "verify mismatch on fixture {fixture}"
            );
        }

        if fixture == "full-lanes" {
            // verify_without_key: same walk, no provider. The committed
            // expected doc already answers cannot-tell (the no-key-supplied
            // branch), so this compares exactly.
            let verdict = verify_store(&store, None, true, || now).expect("verify");
            let mine = normalize_paths(&verdict, &store_path, "$STORE");
            let expected = expected_answer(&doc, "verify_without_key").clone();
            assert_eq!(
                canonical(&mine),
                canonical(&expected),
                "verify_without_key mismatch on full-lanes"
            );
        }

        let _ = std::fs::remove_dir_all(&work);
    }
}

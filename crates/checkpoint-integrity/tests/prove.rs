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
use checkpoint_format::{JsonValue, RecordId};
use checkpoint_history::error::Error;
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::prove::{
    prove_checkpoint, prove_checkpoint_for_testing, NOT_PROVED, PROVED, PROVE_CANNOT_TELL,
};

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
        "checkpoint-integrity-prove-{}-{}",
        std::process::id(),
        tag
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("tempdir");
    dir
}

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
    maybe_answer(doc, key).unwrap_or_else(|| panic!("expected doc carries answers.{key}"))
}

fn maybe_answer<'a>(doc: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    doc.as_object()
        .and_then(|d| d.get("answers"))
        .and_then(|a| a.as_object())
        .and_then(|a| a.get(key))
}

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// The `thrown` shape of one error: `{code, message, detail?}`.
fn thrown_json(err: &Error) -> JsonValue {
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
fn compare_thrown(label: &str, mine: &Error, expected: &JsonValue, work: &Path) {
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
            .strip_suffix("; not quarantined (read-only nucleus)")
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
    assert_eq!(canonical(&mine), canonical(&expected), "{label}: thrown");
}

/// Replace the two quarantine-divergence leaves with a sentinel (after
/// `compare_thrown` has asserted their shapes).
fn blank_quarantine_leaves(thrown: &JsonValue) -> JsonValue {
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
fn run_prove(store: &StoreReader, into: &Path, now: f64) -> Result<JsonValue, Error> {
    prove_checkpoint(store, None, Some(into), false, None, || now)
}

#[test]
fn prove_matches_the_corpus() {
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
    assert_eq!(fixtures.len(), 14, "the corpus pins fourteen fixtures");

    let mut full_results = 0;
    let mut thrown = 0;
    let mut skipped = 0;

    for fixture in &fixtures {
        let doc = expected_doc(&corpus, fixture);
        let now = answer_now_ms(&doc);
        let work = tempdir(fixture);
        let store_copy = work.join("store");
        copy_dir(&corpus.join("fixtures").join(fixture), &store_copy);

        let prove = expected_answer(&doc, "prove");
        if let Some(expected) = field(prove, "thrown") {
            // e.g. empty-store: the refusal IS the answer.
            let store = StoreReader::new(&store_copy);
            let into = work.join(format!("prove-{fixture}"));
            let error = run_prove(&store, &into, now).expect_err("prove must refuse");
            compare_thrown(&format!("{fixture}.prove"), &error, expected, &work);
            thrown += 1;
        } else if field(prove, "skipped").is_some() {
            skipped += 1;
        } else {
            let store = StoreReader::new(&store_copy);
            let into = work.join(format!("prove-{fixture}"));
            let result = run_prove(&store, &into, now).expect("prove");
            let mine = normalize_paths(&result, &work.display().to_string(), "$WORK");
            assert_eq!(
                canonical(&mine),
                canonical(prove),
                "prove mismatch on fixture {fixture}"
            );
            assert_eq!(
                field(&mine, "state").and_then(JsonValue::as_str),
                Some(PROVED)
            );
            full_results += 1;
        }

        if let Some(expected) =
            maybe_answer(&doc, "prove_no_files_lane").and_then(|a| field(a, "thrown"))
        {
            let store = StoreReader::new(&store_copy);
            let into = work.join(format!("prove-{fixture}"));
            let error = run_prove(&store, &into, now).expect_err("prove must refuse");
            compare_thrown(
                &format!("{fixture}.prove_no_files_lane"),
                &error,
                expected,
                &work,
            );
        }

        if let Some(copy_answer) =
            maybe_answer(&doc, "prove_on_copy").and_then(JsonValue::as_object)
        {
            // Run against a throwaway copy, as the generator does: prove
            // reads through the CAS, and the JS CAS quarantines a corrupt
            // blob — a write — so it never runs against the fixture itself.
            // (This nucleus never quarantines, but the law stands.)
            let scratch = work.join(format!("prove-copy-{fixture}"));
            let copy_root = scratch.join("store");
            copy_dir(&corpus.join("fixtures").join(fixture), &copy_root);
            let store = StoreReader::new(&copy_root);
            let into = scratch.join("into");
            let error = run_prove(&store, &into, now).expect_err("prove on copy must fail");
            compare_thrown(
                &format!("{fixture}.prove_on_copy"),
                &error,
                field(&JsonValue::Object(copy_answer.clone()), "result")
                    .and_then(|r| field(r, "thrown"))
                    .expect("prove_on_copy.result.thrown"),
                &work,
            );
        }

        if let Some(copy_answer) =
            maybe_answer(&doc, "prove_damaged_copy").and_then(JsonValue::as_object)
        {
            // One content blob overwritten in a throwaway copy (the
            // generator's recipe: hello.txt's blob, same length, 0x58).
            let scratch = work.join("prove-recovery-damaged");
            let copy_root = scratch.join("store");
            copy_dir(&corpus.join("fixtures").join(fixture), &copy_root);
            let store = StoreReader::new(&copy_root);
            let head = store.heads.read("main").expect("head");
            let id = field(&head, "checkpoint_id")
                .and_then(JsonValue::as_str)
                .expect("checkpoint_id");
            let record = store
                .records
                .read(&RecordId::new(id).expect("record id"))
                .expect("record");
            let payload = read_manifest(&store.blobs, &store.registry, &record, FILES_LANE)
                .expect("files manifest");
            let hash = field(&payload, "entries")
                .and_then(JsonValue::as_array)
                .expect("entries")
                .iter()
                .filter(|entry| {
                    field(entry, "path").and_then(JsonValue::as_str) == Some("hello.txt")
                })
                .filter_map(|entry| field(entry, "hash").and_then(JsonValue::as_str))
                .next()
                .expect("hello.txt carries a hash")
                .to_string();
            let hash = checkpoint_format::ContentHash::new(hash).expect("hash");
            let blob = store.blobs.path_for(&hash);
            let size = std::fs::metadata(&blob).expect("blob stat").len();
            std::fs::write(&blob, vec![0x58u8; size as usize]).expect("damage the copy's blob");

            let into = scratch.join("into");
            let error = run_prove(&store, &into, now).expect_err("prove on damaged copy must fail");
            compare_thrown(
                &format!("{fixture}.prove_damaged_copy"),
                &error,
                field(&JsonValue::Object(copy_answer.clone()), "result")
                    .and_then(|r| field(r, "thrown"))
                    .expect("prove_damaged_copy.result.thrown"),
                &work,
            );
        }

        let _ = std::fs::remove_dir_all(&work);
    }

    // The sweep really exercised every shape: nothing in this test is
    // allowed to degenerate into a no-op.
    assert_eq!(full_results, 7, "seven fixtures carry a full prove result");
    assert_eq!(thrown, 1, "empty-store throws store/empty");
    assert_eq!(skipped, 6, "six fixtures skip prove itself");
}

#[test]
fn prove_refuses_a_non_empty_into() {
    let corpus = corpus_dir();
    let work = tempdir("non-empty-into");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let into = work.join("occupied");
    std::fs::create_dir_all(&into).expect("mkdir");
    std::fs::write(into.join("already-here.txt"), b"mine").expect("plant");

    let store = StoreReader::new(&store_copy);
    let error =
        prove_checkpoint(&store, None, Some(&into), false, None, || 0.0).expect_err("must refuse");
    let Error::Checkpoint(error) = error else {
        panic!("a typed refusal, not raw I/O");
    };
    assert_eq!(error.code, "prove/target-not-empty");
    assert_eq!(
        error.message,
        format!(
            "refusing to rehearse into {}: it holds 1 entry already",
            into.display()
        )
    );
    assert_eq!(
        error.detail.get("holds"),
        Some(&JsonValue::Array(vec![JsonValue::from("already-here.txt")]))
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_refuses_a_target_inside_the_store() {
    let corpus = corpus_dir();
    let work = tempdir("inside-store");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);

    let store = StoreReader::new(&store_copy);
    for into in [store_copy.clone(), store_copy.join("objects")] {
        let error = prove_checkpoint(&store, None, Some(&into), false, None, || 0.0)
            .expect_err("must refuse");
        let Error::Checkpoint(error) = error else {
            panic!("a typed refusal, not raw I/O");
        };
        assert_eq!(error.code, "prove/target-inside-store");
        assert!(error.message.ends_with("that is inside the store itself"));
    }
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_refuses_a_symlinked_alias_of_the_store() {
    // F-8 regression: the inside-store check must see through a symlinked
    // alias — `--into alias/scratch` is lexically OUTSIDE the store and
    // physically INSIDE it, and a rehearsal there would write into the
    // store being proved.
    let corpus = corpus_dir();
    let work = tempdir("alias-into");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let alias = work.join("alias");
    std::os::unix::fs::symlink(&store_copy, &alias).expect("symlink alias");

    let store = StoreReader::new(&store_copy);
    let into = alias.join("scratch");
    let error =
        prove_checkpoint(&store, None, Some(&into), false, None, || 0.0).expect_err("must refuse");
    let Error::Checkpoint(error) = error else {
        panic!("a typed refusal, not raw I/O");
    };
    assert_eq!(error.code, "prove/target-inside-store");
    assert!(error.message.ends_with("that is inside the store itself"));
    assert!(
        !store_copy.join("scratch").exists(),
        "nothing was written into the store"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_temporary_scratch_goes_unless_kept() {
    let corpus = corpus_dir();
    let work = tempdir("temporary-scratch");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);

    // Default: minted under the OS temp dir and removed after the run.
    let result = prove_checkpoint(&store, None, None, false, None, || 0.0).expect("prove");
    assert_eq!(field(&result, "temporary"), Some(&JsonValue::Bool(true)));
    let target = field(&result, "target")
        .and_then(JsonValue::as_str)
        .expect("target")
        .to_string();
    assert!(
        !Path::new(&target).exists(),
        "a temporary scratch is removed after the run"
    );

    // --keep: the scratch stays, and it is a clean copy of the checkpoint.
    let result = prove_checkpoint(&store, None, None, true, None, || 0.0).expect("prove");
    assert_eq!(field(&result, "kept"), Some(&JsonValue::Bool(true)));
    let target = field(&result, "target")
        .and_then(JsonValue::as_str)
        .expect("target")
        .to_string();
    assert!(Path::new(&target).is_dir(), "--keep keeps the scratch");
    let _ = std::fs::remove_dir_all(&target);

    let _ = std::fs::remove_dir_all(&work);
}

/// The first manifest file path of a fixture store (for sabotage).
fn first_file_path(store: &StoreReader) -> String {
    let head = store.heads.read("main").expect("head");
    let id = field(&head, "checkpoint_id")
        .and_then(JsonValue::as_str)
        .expect("checkpoint_id")
        .to_string();
    let record = store
        .records
        .read(&RecordId::new(&id).expect("record id"))
        .expect("record");
    let payload =
        read_manifest(&store.blobs, &store.registry, &record, FILES_LANE).expect("files manifest");
    field(&payload, "entries")
        .and_then(JsonValue::as_array)
        .expect("entries")
        .iter()
        .filter(|entry| field(entry, "kind").and_then(JsonValue::as_str) == Some("file"))
        .filter_map(|entry| field(entry, "path").and_then(JsonValue::as_str))
        .next()
        .expect("a file entry")
        .to_string()
}

#[test]
fn prove_sabotage_deleted_file_is_not_proved() {
    let corpus = corpus_dir();
    let work = tempdir("sabotage-delete");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);
    let path = first_file_path(&store);
    let into = work.join("into");

    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&|scratch: &Path| {
            std::fs::remove_file(scratch.join(&path)).expect("sabotage delete");
        }),
    )
    .expect("sabotage is a verdict, never a crash");
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(NOT_PROVED)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(
        findings.iter().any(|finding| {
            field(finding, "state").and_then(JsonValue::as_str) == Some("missing")
                && field(finding, "detail").and_then(JsonValue::as_str)
                    == Some("the restore did not produce this file")
        }),
        "the deleted file is the missing row: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_sabotage_unreadable_file_is_cannot_tell() {
    let corpus = corpus_dir();
    let work = tempdir("sabotage-chmod");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);
    let path = first_file_path(&store);
    let into = work.join("into");

    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&|scratch: &Path| {
            use std::os::unix::fs::PermissionsExt;
            let file = scratch.join(&path);
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))
                .expect("sabotage chmod");
        }),
    )
    .expect("sabotage is a verdict, never a crash");
    // Root reads straight through a 000 file; then this environment cannot
    // express the sabotage and the test says so rather than passing vacuously.
    if field(&result, "state").and_then(JsonValue::as_str) == Some(PROVED) {
        eprintln!(
            "SKIP-LOUD: running with a uid that ignores file modes; cannot-tell row not exercised"
        );
        let _ = std::fs::remove_dir_all(&work);
        return;
    }
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(PROVE_CANNOT_TELL)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(
        findings.iter().any(|finding| {
            field(finding, "state").and_then(JsonValue::as_str) == Some("cannot-tell")
                && field(finding, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d == "EACCES reading the restored file")
        }),
        "the unreadable file is the cannot-tell row: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_sabotage_directory_at_a_files_path_is_cannot_tell_eisdir() {
    let corpus = corpus_dir();
    let work = tempdir("sabotage-dir");
    let store_copy = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store_copy);
    let store = StoreReader::new(&store_copy);
    let path = first_file_path(&store);
    let into = work.join("into");

    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&|scratch: &Path| {
            let file = scratch.join(&path);
            std::fs::remove_file(&file).expect("sabotage delete");
            std::fs::create_dir(&file).expect("sabotage mkdir");
        }),
    )
    .expect("sabotage is a verdict, never a crash");
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(PROVE_CANNOT_TELL)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(
        findings.iter().any(|finding| {
            field(finding, "state").and_then(JsonValue::as_str) == Some("cannot-tell")
                && field(finding, "detail").and_then(JsonValue::as_str)
                    == Some("EISDIR reading the restored file")
        }),
        "the planted directory is the JS EISDIR row: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

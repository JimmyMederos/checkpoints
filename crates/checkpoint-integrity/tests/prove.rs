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

use checkpoint_format::records::{compute_id, compute_integrity};
use checkpoint_format::value::JsonObject;
use checkpoint_format::{canonicalize, sha256_hex, stamp_config, JsonValue, RecordId};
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
    assert_eq!(fixtures.len(), 17, "the corpus pins seventeen fixtures");

    let mut full_results = 0;
    let mut thrown = 0;
    let mut skipped = 0;

    for fixture in &fixtures {
        let doc = expected_doc(&corpus, fixture);
        // Gate-2 writer-journey fixtures carry only writer_* keys; prove
        // coverage for them is gated in checkpoint-conformance.
        {
            let answers = doc.as_object().and_then(|d| d.get("answers"));
            if !answers
                .and_then(|a| a.as_object())
                .is_some_and(|a| a.contains_key("prove"))
            {
                continue;
            }
        }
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
    // allowed to degenerate into a no-op. Census of the current corpus
    // (b5f02019 "prove corpus completion", 289ec40a link-modes): eight
    // fixtures prove in full, seven throw a refusal (dangling-head,
    // empty-store, history-window, missing-object, truncated-blob,
    // truncated-record, wrong-bytes), and none skip prove itself.
    assert_eq!(
        full_results, 8,
        "eight fixtures carry a full prove result (link-modes included, 289ec40a)"
    );
    assert_eq!(thrown, 7, "seven fixtures throw a prove refusal");
    assert_eq!(skipped, 0, "no fixture skips prove itself");
}

/// Plant a symlink whose stored target text is exactly `target`
/// (relative or absolute as given). Directory targets get directory links
/// where the platform distinguishes them.
#[cfg(unix)]
fn plant_symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("symlink");
}

#[cfg(windows)]
fn plant_symlink(target: &Path, link: &Path) {
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, link).expect("symlink");
    } else {
        std::os::windows::fs::symlink_file(target, link).expect("symlink");
    }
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
    plant_symlink(&store_copy, &alias);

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

// POSIX-only: manufactures EACCES via mode 0o000 permission bits.
#[cfg(unix)]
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

// ---------------------------------------------------------------------------
// Store minting for link/mode rehearsals (the conformance corpus captures
// zero links, so these drills build their own stores from checkpoint-format
// primitives — the same construction checkpoint-recover's tests use).
// ---------------------------------------------------------------------------

/// Write a store member into `root` (test-side plain fs; the verb under test
/// reads through containment).
fn write_member(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Write a content blob; returns its hash.
fn write_blob(root: &Path, bytes: &[u8]) -> String {
    let hash = sha256_hex(bytes);
    write_member(root, &format!("objects/{}/{}", &hash[..2], hash), bytes);
    hash
}

/// A minimal store config (the `RecordStore.mint` pipeline's config half).
fn write_config(root: &Path) {
    let config = JsonObject::from([
        ("schema_version", JsonValue::from("1.0")),
        ("record_schema_version", JsonValue::from("1.0")),
        ("project_id", JsonValue::from("test/project")),
        ("root_id", JsonValue::from("test/root")),
        (
            "settings",
            JsonValue::Object(JsonObject::from([(
                "env_key_kdf",
                JsonValue::Object(JsonObject::from([
                    ("algorithm", JsonValue::from("scrypt")),
                    ("salt", JsonValue::from("AAAAAAAAAAAAAAAAAAAAAA==")),
                ])),
            )])),
        ),
    ]);
    let stamped = stamp_config(&config).expect("stamp config");
    let text = canonicalize(&JsonValue::Object(stamped)).expect("config canonicalizes");
    write_member(root, "store.json", text.as_bytes());
}

/// Mint a one-record store whose files-lane manifest carries exactly
/// `entries` (the caller writes any content blobs first). Prove reads head
/// → record → manifest; no journal is needed. Returns the record id.
fn mint_store_with_entries(root: &Path, entries: Vec<JsonObject>) -> String {
    write_config(root);
    let manifest = JsonValue::Object(JsonObject::from([
        ("lane", JsonValue::from("files")),
        ("codec_version", JsonValue::Int(1)),
        (
            "payload",
            JsonValue::Object(JsonObject::from([
                ("captured_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
                (
                    "entries",
                    JsonValue::Array(entries.into_iter().map(JsonValue::Object).collect()),
                ),
                // The decode refuses a manifest with no capture-time ignore
                // set (`files/no-ignore-set`, lanes.rs); an empty pattern list
                // is a statement of authority, not an omission.
                (
                    "ignore",
                    JsonValue::Object(JsonObject::from([(
                        "patterns",
                        JsonValue::Array(Vec::new()),
                    )])),
                ),
            ])),
        ),
    ]));
    let manifest_bytes = canonicalize(&manifest).expect("manifest canonicalizes");
    let manifest_hash = sha256_hex(manifest_bytes.as_bytes());
    write_member(
        root,
        &format!("objects/{}/{}", &manifest_hash[..2], manifest_hash),
        manifest_bytes.as_bytes(),
    );

    let mut draft = JsonObject::from([
        ("schema_version", JsonValue::from("1.0")),
        ("project_id", JsonValue::from("test/project")),
        ("root_id", JsonValue::from("test/root")),
        (
            "producer",
            JsonValue::Object(JsonObject::from([
                ("app", JsonValue::from("checkpoint-integrity-test")),
                ("version", JsonValue::from("0.0.0")),
            ])),
        ),
        ("ts", JsonValue::from("2026-01-05T00:00:00.000Z")),
        ("parents", JsonValue::Array(Vec::new())),
        ("timeline_id", JsonValue::from("default")),
        (
            "lanes",
            JsonValue::Object(JsonObject::from([(
                "files",
                JsonValue::Object(JsonObject::from([
                    ("codec_version", JsonValue::Int(1)),
                    ("manifest_hash", JsonValue::from(manifest_hash)),
                ])),
            )])),
        ),
    ]);
    let id = compute_id(&draft).expect("record id");
    draft.set("id", JsonValue::from(id.as_str()));
    draft.set("short_serial", JsonValue::from(&id.as_str()[..8]));
    let integrity = compute_integrity(&draft).expect("record integrity");
    draft.set("integrity", JsonValue::from(integrity.as_str()));
    let text = canonicalize(&JsonValue::Object(draft)).expect("record canonicalizes");
    write_member(
        root,
        &format!("records/{}/{}.json", &id.as_str()[..2], id.as_str()),
        text.as_bytes(),
    );

    let head = JsonObject::from([
        ("name", JsonValue::from("main")),
        ("checkpoint_id", JsonValue::from(id.as_str())),
        ("promoted", JsonValue::Bool(false)),
        ("forked_from", JsonValue::Null),
        ("created_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
        ("updated_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
    ]);
    let text = canonicalize(&JsonValue::Object(head)).expect("head canonicalizes");
    write_member(root, "heads/main.json", text.as_bytes());
    let current = JsonObject::from([
        ("name", JsonValue::from("main")),
        ("updated_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
    ]);
    let text = canonicalize(&JsonValue::Object(current)).expect("current-head canonicalizes");
    write_member(root, "current-head.json", text.as_bytes());
    id.as_str().to_string()
}

/// A file entry carrying a POSIX mode claim, plus its content blob.
fn file_entry(root: &Path, path: &str, content: &[u8], mode: i64) -> JsonObject {
    let hash = write_blob(root, content);
    JsonObject::from([
        ("path", JsonValue::from(path)),
        ("kind", JsonValue::from("file")),
        ("hash", JsonValue::from(hash)),
        ("size", JsonValue::Int(content.len() as i64)),
        ("mode", JsonValue::Int(mode)),
    ])
}

fn link_entry(path: &str, target: &str) -> JsonObject {
    JsonObject::from([
        ("path", JsonValue::from(path)),
        ("kind", JsonValue::from("link")),
        ("target", JsonValue::from(target)),
    ])
}

/// Mint the link+mode drill store: one file with a 0o600 claim and one link
/// pointing at it. Returns (work, store, record unused).
fn links_modes_store(tag: &str) -> (PathBuf, PathBuf) {
    let work = tempdir(tag);
    let store_root = work.join("store");
    std::fs::create_dir_all(&store_root).expect("store dir");
    let entries = vec![
        file_entry(&store_root, "hello.txt", b"hello linked world\n", 0o600),
        link_entry("hello-link", "hello.txt"),
    ];
    mint_store_with_entries(&store_root, entries);
    (work, store_root)
}

#[test]
fn prove_creates_links_and_applies_modes_for_real() {
    // Audit correction 4: the rehearsal exercises the SAME effects real
    // FILES recovery will perform — links are created with verbatim targets
    // (A5) and fresh-write mode claims are chmod'd on. The verdict comes
    // from the disk, so assert the disk AND the report agree.
    let (work, store_root) = links_modes_store("links-modes");
    let store = StoreReader::new(&store_root);
    let into = work.join("into");
    let result = prove_checkpoint(&store, None, Some(&into), false, None, || 0.0).expect("prove");
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(PROVED)
    );

    // The link landed with the VERBATIM target, never resolved.
    let actual = std::fs::read_link(into.join("hello-link")).expect("the link exists on disk");
    assert_eq!(actual, Path::new("hello.txt"));
    // The mode claim landed on the fresh write (POSIX-observable here).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(into.join("hello.txt"))
            .expect("meta")
            .permissions()
            .mode()
            & checkpoint_reconcile::MODE_MASK;
        assert_eq!(mode, 0o600, "the fresh write carries the claimed mode");
    }

    // The report records what ACTUALLY happened: both entries matched, the
    // link counted as a link, `written` counts file + link (the JS counting
    // — files-restore.mjs:1111), and no finding survived.
    let counts = field(&result, "counts").expect("counts");
    assert_eq!(
        field(counts, "matched").and_then(JsonValue::as_int),
        Some(2)
    );
    assert_eq!(
        field(counts, "cannot-tell").and_then(JsonValue::as_int),
        Some(0)
    );
    let entries = field(&result, "entries").expect("entries");
    assert_eq!(field(entries, "links").and_then(JsonValue::as_int), Some(1));
    assert_eq!(field(entries, "files").and_then(JsonValue::as_int), Some(1));
    let summary = field(&result, "restore_summary").expect("restore_summary");
    assert_eq!(
        field(summary, "written").and_then(JsonValue::as_int),
        Some(2)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(
        findings.is_empty(),
        "a clean rehearsal lists no findings: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_sabotage_deleted_link_is_not_proved() {
    // The materializer's `Linked` report is the CLAIM under test: when the
    // link is gone at read-back, the disk wins and the verdict says so.
    let (work, store_root) = links_modes_store("sabotage-link-delete");
    let store = StoreReader::new(&store_root);
    let into = work.join("into");
    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&|scratch: &Path| {
            std::fs::remove_file(scratch.join("hello-link")).expect("sabotage unlink");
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
            field(finding, "path").and_then(JsonValue::as_str) == Some("hello-link")
                && field(finding, "state").and_then(JsonValue::as_str) == Some("missing")
                && field(finding, "kind").and_then(JsonValue::as_str) == Some("link")
                && field(finding, "detail").and_then(JsonValue::as_str)
                    == Some("the restore did not produce this link")
        }),
        "the JS proveLink ENOENT row: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_sabotage_retargeted_link_is_wrong_bytes() {
    // A link that points somewhere else is a restored tree that behaves
    // differently from the captured one (prove-verb.mjs:319-324).
    let (work, store_root) = links_modes_store("sabotage-link-retarget");
    let store = StoreReader::new(&store_root);
    let into = work.join("into");
    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&|scratch: &Path| {
            let link = scratch.join("hello-link");
            std::fs::remove_file(&link).expect("sabotage unlink");
            plant_symlink(Path::new("evil.txt"), &link);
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
            field(finding, "path").and_then(JsonValue::as_str) == Some("hello-link")
                && field(finding, "state").and_then(JsonValue::as_str) == Some("wrong-bytes")
                && field(finding, "kind").and_then(JsonValue::as_str) == Some("link")
                && field(finding, "expected").and_then(JsonValue::as_str) == Some("hello.txt")
                && field(finding, "actual").and_then(JsonValue::as_str) == Some("evil.txt")
                && field(finding, "detail").and_then(JsonValue::as_str)
                    == Some("the restored link points somewhere else")
        }),
        "the JS proveLink retarget row: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_refuses_when_a_link_effect_cannot_run() {
    // A rehearsal that could not exercise an effect the real recovery would
    // perform must SAY so rather than pass: a link whose parent NO effect
    // creates fails typed in the materializer (it never conjures
    // directories), and prove rethrows — the same answer the JS gives when
    // the executor throws a non-cas error (`restore/link-unwritable`).
    let work = tempdir("link-no-parent");
    let store_root = work.join("store");
    std::fs::create_dir_all(&store_root).expect("store dir");
    mint_store_with_entries(
        &store_root,
        vec![link_entry("absent-dir/link", "hello.txt")],
    );
    let store = StoreReader::new(&store_root);
    let into = work.join("into");
    let error = prove_checkpoint(&store, None, Some(&into), false, None, || 0.0)
        .expect_err("the unexercisable effect must surface");
    let Error::Checkpoint(error) = error else {
        panic!("a typed refusal, not raw I/O");
    };
    assert_eq!(error.code, "ENOENT", "the fs-layer errno, carried whole");
    let _ = std::fs::remove_dir_all(&work);
}

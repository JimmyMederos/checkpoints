
use checkpoint_format::{JsonValue, RecordId};
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::prove::PROVED;

use super::support::{
    answer_now_ms, canonical, compare_thrown, copy_dir, corpus_dir, expected_answer, expected_doc,
    field, maybe_answer, normalize_paths, run_prove, tempdir,
};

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

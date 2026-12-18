use std::path::Path;
use std::process::Command;

use checkpoint_format::JsonValue;

use super::support::{
    answer_now_ms, answers, answers_match, copy_dir, corpus_dir, expected_doc, field, json_stdout,
    normalize_paths, run_cli_at, tempdir, Outcome, BIN,
};

// ---- prove ----------------------------------------------------------------
//
// The rehearsal verb. `--json` answers compare against the corpus `prove`
// rows with the work dir normalized to `$WORK` (the generator's token; the
// prove target lives under the work dir, not the store). Refusals assert
// exit 1 with `REFUSED [<code>]` on stderr, as every verb does. The
// damaged fixtures prove against a throwaway COPY of the fixture (the
// corpus law: the original CAS quarantines on read; this nucleus never does, but
// the rehearsal still never touches a checked-in fixture).

/// Run prove the way the corpus generator does: explicit empty `--into`
/// under the work dir, no tree comparison, pinned clock.
fn run_prove_cli(store: &Path, into: &Path, now: f64) -> Outcome {
    run_cli_at(
        store,
        now,
        &[
            "prove",
            "--json",
            "--no-tree",
            "--into",
            &into.display().to_string(),
        ],
    )
}

#[test]
fn prove_json_answers_match_the_corpus() {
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

    let mut proved = 0;
    let mut refused = 0;

    for fixture in &fixtures {
        let doc = expected_doc(&corpus, fixture);
        // Same scoping rule as the read battery: only fixtures that recorded
        // a prove answer take part (writer-journey fixtures do not).
        if answers(&doc).get("prove").is_none() {
            continue;
        }
        let now = answer_now_ms(&doc);
        let work = tempdir(&format!("prove-{fixture}"));
        let store = work.join("store");
        copy_dir(&corpus.join("fixtures").join(fixture), &store);
        let prove = answers(&doc).get("prove").expect("answers.prove");

        if let Some(expected) = field(prove, "thrown") {
            // empty-store: the refusal IS the answer.
            let into = work.join(format!("prove-{fixture}"));
            let outcome = run_prove_cli(&store, &into, now);
            assert_eq!(outcome.code, 1, "{fixture}.prove: {}", outcome.stdout);
            let code = field(expected, "code")
                .and_then(JsonValue::as_str)
                .expect("thrown.code");
            if code.contains('/') {
                assert!(
                    outcome.stderr.starts_with(&format!("REFUSED [{code}] ")),
                    "{fixture}.prove stderr:\n{}",
                    outcome.stderr
                );
            } else {
                // Raw V8 surface (SyntaxError/TypeError — no slash): the raw
                // error NAME is a non-contractual detail (STORE-FORMAT
                // §7.2 D5, §9 the same classification the
                // conformance comparator applies). The contract here is that
                // the CLI refuses, exit 1, with a typed code — which one is
                // the port's own vocabulary. truncated-record pins this row.
                assert!(
                    outcome.stderr.starts_with("REFUSED ["),
                    "{fixture}.prove: expected a typed refusal for raw-V8 js code {code}, stderr:\n{}",
                    outcome.stderr
                );
            }
            refused += 1;
        } else if field(prove, "skipped").is_some() {
            // The damaged fixtures and history-window skip `prove` itself;
            // their pinned answers run below.
        } else {
            let into = work.join(format!("prove-{fixture}"));
            let outcome = run_prove_cli(&store, &into, now);
            assert_eq!(
                outcome.code, 0,
                "{fixture}.prove: exit {} stderr {}",
                outcome.code, outcome.stderr
            );
            let mine = json_stdout(&outcome, "prove");
            let normalized = normalize_paths(&mine, &work.display().to_string(), "$WORK");
            if let Err(reason) = answers_match(prove, &normalized, "prove") {
                panic!("prove --json mismatch on {fixture}: {reason}");
            }
            proved += 1;
        }

        // history-window: a checkpoint with no files lane is refused by name.
        if let Some(expected) = answers(&doc)
            .get("prove_no_files_lane")
            .and_then(|a| field(a, "thrown"))
        {
            let into = work.join(format!("prove-{fixture}"));
            let outcome = run_prove_cli(&store, &into, now);
            assert_eq!(outcome.code, 1, "prove_no_files_lane: {}", outcome.stdout);
            let code = field(expected, "code")
                .and_then(JsonValue::as_str)
                .expect("thrown.code");
            assert!(
                outcome.stderr.starts_with(&format!("REFUSED [{code}] ")),
                "prove_no_files_lane stderr:\n{}",
                outcome.stderr
            );
        }

        // The damaged fixtures: prove against a throwaway copy, exactly as
        // the generator's prove_on_copy does.
        if let Some(copy_answer) = answers(&doc).get("prove_on_copy") {
            let scratch = work.join(format!("prove-copy-{fixture}"));
            let copy_root = scratch.join("store");
            copy_dir(&corpus.join("fixtures").join(fixture), &copy_root);
            let into = scratch.join("into");
            let outcome = run_prove_cli(&copy_root, &into, now);
            assert_eq!(
                outcome.code, 1,
                "{fixture}.prove_on_copy: exit {} stdout {}",
                outcome.code, outcome.stdout
            );
            let code = field(copy_answer, "result")
                .and_then(|r| field(r, "thrown"))
                .and_then(|t| field(t, "code"))
                .and_then(JsonValue::as_str)
                .expect("prove_on_copy.result.thrown.code");
            if code.contains('/') {
                assert!(
                    outcome.stderr.starts_with(&format!("REFUSED [{code}] ")),
                    "{fixture}.prove_on_copy stderr:\n{}",
                    outcome.stderr
                );
            } else {
                // Raw V8 surface (truncated-record's SyntaxError): the Rust
                // side answers with a TYPED code (rule 1 of answers_match).
                let opened = outcome
                    .stderr
                    .strip_prefix("REFUSED [")
                    .and_then(|rest| rest.split(']').next());
                assert!(
                    opened.is_some_and(|c| c.contains('/')),
                    "{fixture}.prove_on_copy: expected a typed refusal against raw V8 {code:?}:\n{}",
                    outcome.stderr
                );
            }
        }

        let _ = std::fs::remove_dir_all(&work);
    }

    assert_eq!(
        proved, 8,
        "eight fixtures carry a full prove result (link-modes included, 289ec40a)"
    );
    // Since the prove corpus completion NO
    // fixture skips prove: the other seven carry thrown answers — empty-store
    // (store/empty), dangling-head (record/missing), history-window
    // (prove/no-files-lane), missing-object/truncated-blob/wrong-bytes
    // (prove/restore-refused), truncated-record (raw V8 SyntaxError, typed on
    // the Rust side).
    assert_eq!(refused, 7, "seven fixtures refuse prove by name");
}

#[test]
fn prove_text_render_and_exit_code_carry_proved() {
    let corpus = corpus_dir();
    let work = tempdir("prove-text");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("scoped-save"), &store);
    let doc = expected_doc(&corpus, "scoped-save");
    let now = answer_now_ms(&doc);
    let into = work.join("prove-scoped-save");

    let outcome = run_cli_at(
        &store,
        now,
        &["prove", "--no-tree", "--into", &into.display().to_string()],
    );
    assert_eq!(outcome.code, 0, "proved exits 0: {}", outcome.stderr);
    assert!(
        outcome
            .stdout
            .starts_with("PROVED — every file came back byte-for-byte\n"),
        "the headline:\n{}",
        outcome.stdout
    );
    assert!(
        outcome
            .stdout
            .contains(&format!("restored into {}", into.display())),
        "line two names the target:\n{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("2 manifest entries: 2 matched, 0 wrong bytes, 0 missing, 0 cannot-tell — 23 B read back and re-hashed"),
        "the tally line:\n{}",
        outcome.stdout
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_into_refusals_are_typed() {
    let corpus = corpus_dir();
    let work = tempdir("prove-into-refusals");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store);
    let doc = expected_doc(&corpus, "single-files");
    let now = answer_now_ms(&doc);

    // A target with anything in it is refused by name.
    let occupied = work.join("occupied");
    std::fs::create_dir_all(&occupied).expect("mkdir");
    std::fs::write(occupied.join("already-here.txt"), b"mine").expect("plant");
    let outcome = run_prove_cli(&store, &occupied, now);
    assert_eq!(outcome.code, 1);
    assert!(
        outcome
            .stderr
            .starts_with("REFUSED [prove/target-not-empty] "),
        "stderr:\n{}",
        outcome.stderr
    );

    // A target inside the store itself is refused by name.
    let inside = store.join("objects");
    let outcome = run_prove_cli(&store, &inside, now);
    assert_eq!(outcome.code, 1);
    assert!(
        outcome
            .stderr
            .starts_with("REFUSED [prove/target-inside-store] "),
        "stderr:\n{}",
        outcome.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_temporary_scratch_goes_unless_kept() {
    let corpus = corpus_dir();
    let work = tempdir("prove-temporary");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store);
    let doc = expected_doc(&corpus, "single-files");
    let now = answer_now_ms(&doc);

    // No --into: a temporary scratch is minted and removed after the run.
    let outcome = run_cli_at(&store, now, &["prove", "--json", "--no-tree"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let result = json_stdout(&outcome, "prove");
    assert_eq!(field(&result, "temporary"), Some(&JsonValue::Bool(true)));
    let target = field(&result, "target")
        .and_then(JsonValue::as_str)
        .expect("target")
        .to_string();
    assert!(
        !Path::new(&target).exists(),
        "a temporary scratch is removed after the run"
    );

    // --keep keeps it, and the receipt says so.
    let outcome = run_cli_at(&store, now, &["prove", "--json", "--no-tree", "--keep"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let result = json_stdout(&outcome, "prove --keep");
    assert_eq!(field(&result, "kept"), Some(&JsonValue::Bool(true)));
    let target = field(&result, "target")
        .and_then(JsonValue::as_str)
        .expect("target")
        .to_string();
    let kept = checkpoint_testdir::TestDir::adopt(&target);
    assert!(Path::new(&target).is_dir(), "--keep keeps the scratch");
    drop(kept);

    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_default_scratch_creates_a_missing_tmpdir() {
    // A TMPDIR that does not exist yet is created, as before the scratch
    // became exclusive and private (#68): only checkpoint-prove-* inside it
    // is created exclusively. In a subprocess so the process-global TMPDIR
    // touches no other test.
    let corpus = corpus_dir();
    let work = tempdir("prove-tmpdir-missing");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store);
    let doc = expected_doc(&corpus, "single-files");
    let now = answer_now_ms(&doc);
    let missing = work.join("not-yet").join("tmp");

    let outcome = Command::new(BIN)
        .args([
            "--store",
            &store.display().to_string(),
            "prove",
            "--json",
            "--no-tree",
        ])
        .env_remove("CHECKPOINT_ENV_KEY")
        .env("CHECKPOINT_RS_NOW_MS", format!("{now}"))
        .env("TMPDIR", &missing)
        // Windows' temp directory comes from TMP / TEMP, not TMPDIR.
        .env("TMP", &missing)
        .env("TEMP", &missing)
        .output()
        .expect("spawn ckpt");
    let stderr = String::from_utf8_lossy(&outcome.stderr);
    assert_eq!(outcome.status.code(), Some(0), "stderr:\n{stderr}");
    assert!(missing.is_dir(), "the missing TMPDIR is created");
    let left: Vec<_> = std::fs::read_dir(&missing)
        .expect("tmpdir")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert!(left.is_empty(), "the scratch is cleaned up: {left:?}");

    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_default_scratch_refuses_a_tmpdir_inside_the_store() {
    // N-1 regression: with no --into the scratch is minted under TMPDIR —
    // a TMPDIR pointed INSIDE the store would write checkpoint-prove-* into
    // the store being proved (and --keep would leave it there). The default
    // branch runs the same canonicalized inside-store refusal as --into, in
    // a subprocess so the process-global TMPDIR touches no other test.
    let corpus = corpus_dir();
    let work = tempdir("prove-tmpdir-inside");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store);
    let doc = expected_doc(&corpus, "single-files");
    let now = answer_now_ms(&doc);

    let outcome = Command::new(BIN)
        .args([
            "--store",
            &store.display().to_string(),
            "prove",
            "--json",
            "--no-tree",
        ])
        .env_remove("CHECKPOINT_ENV_KEY")
        .env("CHECKPOINT_RS_NOW_MS", format!("{now}"))
        .env("TMPDIR", &store)
        // Windows' temp directory comes from TMP / TEMP, not TMPDIR.
        .env("TMP", &store)
        .env("TEMP", &store)
        .output()
        .expect("spawn ckpt");
    let code = outcome.status.code().unwrap_or(-1);
    let stderr = String::from_utf8_lossy(&outcome.stderr);
    assert_eq!(code, 1);
    assert!(
        stderr.starts_with("REFUSED [prove/target-inside-store] "),
        "stderr:\n{stderr}"
    );
    let minted: Vec<String> = std::fs::read_dir(&store)
        .expect("store dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with("checkpoint-prove-"))
        .collect();
    assert!(
        minted.is_empty(),
        "no scratch was minted inside the store: {minted:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// A directory holding only symlinks has no file effect to create it (the
/// manifest records files and links, not directories); prove must still
/// rebuild it. The Linux kernel's `scripts/dtc/include-prefixes/` is one.
#[cfg(unix)]
#[test]
fn prove_rebuilds_a_directory_that_holds_only_links() {
    let work = tempdir("prove-link-only-dir");
    let root = work.join("proj");
    std::fs::create_dir_all(root.join("src")).expect("src");
    std::fs::create_dir_all(root.join("only-links/deeper")).expect("only-links");
    std::fs::write(root.join("src/a.txt"), "hello\n").expect("a.txt");
    std::os::unix::fs::symlink("../src/a.txt", root.join("only-links/a")).expect("link a");
    std::os::unix::fs::symlink("../../src", root.join("only-links/deeper/src")).expect("link src");
    let store = work.join("store");
    let run = |args: &[&str]| {
        Command::new(BIN)
            .args(args)
            .current_dir(&root)
            .env_remove("CHECKPOINT_ENV_KEY")
            .output()
            .expect("spawn ckpt")
    };
    let store_arg = store.display().to_string();
    let init = run(&["init", "--store", &store_arg, "--project", "links"]);
    assert!(init.status.success(), "init: {init:?}");
    let save = run(&["save", "--store", &store_arg, "--files", "--root", "."]);
    assert!(save.status.success(), "save: {save:?}");

    let into = work.join("out");
    let prove = run(&[
        "prove",
        "--store",
        &store_arg,
        "--into",
        &into.display().to_string(),
        "--keep",
        "--no-tree",
    ]);
    assert!(
        prove.status.success(),
        "prove stderr:\n{}",
        String::from_utf8_lossy(&prove.stderr)
    );
    assert_eq!(
        std::fs::read_link(into.join("only-links/a")).expect("link a"),
        Path::new("../src/a.txt")
    );
    assert_eq!(
        std::fs::read_link(into.join("only-links/deeper/src")).expect("link src"),
        Path::new("../../src")
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// H126: an object the rehearsal cannot read (EACCES) exits 3, cannot tell —
/// the exit verify gives the same object — never 1, "not proved".
#[cfg(unix)]
#[test]
fn prove_exits_three_when_an_object_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let corpus = corpus_dir();
    let work = tempdir("prove-unreadable-object");
    let store = work.join("store");
    copy_dir(&corpus.join("fixtures").join("single-files"), &store);
    let doc = expected_doc(&corpus, "single-files");
    let now = answer_now_ms(&doc);
    let parse = |path: &Path| {
        checkpoint_format::parse_json(&std::fs::read_to_string(path).expect("read")).expect("json")
    };
    let head = parse(&store.join("heads").join("main.json"));
    let tip = field(&head, "checkpoint_id")
        .and_then(JsonValue::as_str)
        .expect("tip")
        .to_string();
    let record = parse(
        &store
            .join("records")
            .join(&tip[..2])
            .join(format!("{tip}.json")),
    );
    let manifest = field(&record, "lanes")
        .and_then(|lanes| field(lanes, "files"))
        .and_then(|files| field(files, "manifest_hash"))
        .and_then(JsonValue::as_str)
        .expect("manifest_hash")
        .to_string();
    let mut locked = Vec::new();
    for shard in std::fs::read_dir(store.join("objects")).expect("objects") {
        let shard = shard.expect("shard").path();
        if !shard.is_dir() || shard.file_name().is_some_and(|n| n.len() != 2) {
            continue;
        }
        for entry in std::fs::read_dir(&shard).expect("shard dir") {
            let path = entry.expect("object").path();
            if path
                .file_name()
                .is_some_and(|n| n.len() == 64 && *n != *manifest)
            {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
                    .expect("chmod");
                locked.push(path);
            }
        }
    }
    assert!(!locked.is_empty(), "a content object");
    if std::fs::read(&locked[0]).is_ok() {
        eprintln!("SKIP-LOUD: running with a uid that ignores file modes; EACCES not exercised");
        let _ = std::fs::remove_dir_all(&work);
        return;
    }

    let outcome = run_prove_cli(&store, &work.join("into"), now);
    for path in &locked {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).expect("chmod back");
    }
    assert_eq!(outcome.code, 3, "cannot tell exits 3: {}", outcome.stdout);
    let envelope = json_stdout(&outcome, "prove unreadable object");
    assert_eq!(
        field(&envelope, "code").and_then(JsonValue::as_str),
        Some("prove/restore-cannot-tell")
    );
    let _ = std::fs::remove_dir_all(&work);
}

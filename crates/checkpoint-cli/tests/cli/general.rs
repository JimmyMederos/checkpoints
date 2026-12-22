use checkpoint_format::value::JsonObject;
use checkpoint_format::JsonValue;

use super::support::{
    answer_now_ms, answers, answers_match, canonical, check_answer, copy_dir, corpus_dir,
    expected_doc, expected_verdict, field, json_stdout, normalize_paths, run_cli, run_cli_at,
    tempdir,
};

#[test]
fn workspace_registry_usage_refuses_before_discovery() {
    let dir = tempdir("ws-registry-usage");
    let store = dir.join("absent");
    let refused = |tail: &[&str]| {
        let args = [&["ws", "--json", "--lock-timeout=1"][..], tail].concat();
        let out = run_cli_at(&store, 0.0, &args);
        assert_eq!(out.code, 2, "{args:?}: {}{}", out.stdout, out.stderr);
        let doc = json_stdout(&out, "workspace registry usage");
        assert_eq!(
            field(&doc, "code").and_then(JsonValue::as_str),
            Some("cli/usage")
        );
        doc
    };
    for (tail, unexpected) in [
        (&["list", "extra"][..], "extra"),
        (&["list", "--", "extra"][..], "extra"),
        (&["path", "Agent", "extra"][..], "extra"),
        (&["path", "Agent", "--", "extra"][..], "extra"),
        (&["release", "Agent", "extra"][..], "extra"),
        (&["release", "Agent", "--", "--undo"][..], "--undo"),
    ] {
        let doc = refused(tail);
        let details = field(&doc, "details").unwrap();
        assert_eq!(
            field(details, "got").and_then(JsonValue::as_str),
            Some(unexpected)
        );
    }
    let bad_timeout = refused(&["list", "--lock-timeout=bad"]);
    assert_eq!(
        field(field(&bad_timeout, "details").unwrap(), "value").and_then(JsonValue::as_str),
        Some("bad")
    );
    for invalid in ["extra", "--stale", "--stale="] {
        assert_eq!(
            bad_timeout,
            refused(&["list", invalid, "--lock-timeout=bad"])
        );
    }
    assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
    std::fs::remove_dir(&dir).unwrap();
}

#[cfg(not(target_os = "macos"))]
#[test]
fn workspace_list_rejects_stale_switches_and_preserves_plain_list_output() {
    let dir = tempdir("ws-list-stale");
    let store = dir.join("store");
    let init = run_cli_at(
        &store,
        0.0,
        &[
            "init",
            "--project",
            "registry-test",
            "--root",
            dir.to_str().unwrap(),
        ],
    );
    assert_eq!(init.code, 0, "{}{}", init.stdout, init.stderr);

    for json in [false, true] {
        let mut args = vec!["ws", "list", "--lock-timeout=1"];
        if json {
            args.push("--json");
        }
        let empty = run_cli_at(&store, 0.0, &args);
        assert_eq!(empty.code, 0, "{}{}", empty.stdout, empty.stderr);
        assert_eq!(empty.stderr, "");
        if json {
            let store =
                checkpoint_format::stringify_json(&JsonValue::from(store.to_str().unwrap()))
                    .unwrap();
            assert_eq!(
                empty.stdout,
                format!("{{\n  \"schema\": 1,\n  \"store\": {store},\n  \"count\": 0,\n  \"workspaces\": [],\n  \"damaged\": []\n}}\n")
            );
        } else {
            assert_eq!(
                empty.stdout,
                format!("0 workspace(s) registered in {}\n", store.display())
            );
        }

        let bare = run_cli_at(&store, 0.0, &[args.as_slice(), &["--stale"]].concat());
        assert_eq!(bare.code, 2, "{}{}", bare.stdout, bare.stderr);
        assert_eq!(bare.stderr, "REFUSED [cli/usage] ws list --stale is not available yet (stale policy arrives with ws reclaim)\nhint: see `ckpt --help`\n");
        if json {
            assert_eq!(
                bare.stdout,
                r#"{
  "ok": false,
  "code": "cli/usage",
  "message": "ws list --stale is not available yet (stale policy arrives with ws reclaim)",
  "exit": 2,
  "details": {
    "got": "--stale"
  }
}
"#
            );
        } else {
            assert_eq!(bare.stdout, "");
        }

        let inline = run_cli_at(&store, 0.0, &[args.as_slice(), &["--stale="]].concat());
        assert_eq!(inline.code, 2, "{}{}", inline.stdout, inline.stderr);
        assert!(inline
            .stderr
            .contains("REFUSED [cli/usage] --stale does not take a value"));
        if json {
            let doc = json_stdout(&inline, "workspace list inline stale");
            let details = field(&doc, "details").unwrap();
            assert_eq!(
                field(details, "got").and_then(JsonValue::as_str),
                Some("--stale=")
            );
        } else {
            assert!(inline.stdout.is_empty());
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn json_answers_match_the_corpus() {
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
        // Writer-journey fixtures (writer-basics) carry only their
        // writer_* answer keys; the CLI read battery exercises exactly the
        // keys a doc declares (same rule as journal_history below). Their
        // gating lives in checkpoint-conformance.
        if answers(&doc).get("records").is_none() {
            continue;
        }
        let now = answer_now_ms(&doc);
        let work = tempdir(fixture);
        let store = work.join("store");
        copy_dir(&corpus.join("fixtures").join(fixture), &store);

        // ids — the `records` answer shape.
        let outcome = run_cli_at(&store, now, &["ids", "--json"]);
        check_answer(&doc, "records", &outcome, &store);

        // heads — `store.listHeads({against: "main"})`.
        let outcome = run_cli_at(&store, now, &["heads", "--json"]);
        if fixture == "truncated-record" {
            // The one deliberate difference: the original refused the whole
            // list when one head's checkpoint was damaged. A save tells the
            // user to go on from another head then, so the list has to work.
            assert!(expected_verdict(&doc, "list_heads").is_err());
            assert_eq!(outcome.code, 0, "{}", outcome.stderr);
            assert!(outcome.stdout.contains("\"tip_state\": \"damaged\""));
        } else {
            check_answer(&doc, "list_heads", &outcome, &store);
        }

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
    let corpus = corpus_dir();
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
    // through the CLI surface: the full-lanes envelopes are sealed under
    // key id "conformance-key"; the CLI's id is "checkpoint-env". Supplying
    // the right BYTES under the wrong id must answer cannot-tell, not damage.
    let corpus = corpus_dir();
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
    // A short refusal and a pointer, not the whole usage text.
    assert!(
        outcome
            .stderr
            .starts_with("REFUSED [cli/unknown-command] unknown command: defrag\n"),
        "stderr:\n{}",
        outcome.stderr
    );
    assert!(outcome.stderr.contains("ckpt --help"), "{}", outcome.stderr);
    assert!(
        !outcome.stderr.contains("views over a checkpoint store"),
        "the usage text must not be dumped:\n{}",
        outcome.stderr
    );
    assert!(outcome.stdout.is_empty());
    let outcome = run_cli(&["defragment"]);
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
    assert!(outcome.stdout.starts_with("ckpt"));
    let outcome = run_cli(&["--help"]);
    assert_eq!(outcome.code, 0);
}

#[test]
fn flag_parser_refusals_are_typed() {
    let work = tempdir("flag-refusals");
    let store = work.join("store");
    let corpus = corpus_dir();
    copy_dir(&corpus.join("fixtures").join("scoped-save"), &store);

    // A value-taking flag with no value.
    let outcome = run_cli(&["log", "--store", &store.display().to_string(), "--limit"]);
    assert_eq!(outcome.code, 2);
    assert!(
        outcome
            .stderr
            .starts_with("REFUSED [cli/flag-missing-value] --limit needs a value"),
        "stderr:\n{}",
        outcome.stderr
    );

    // A non-numeric --limit is typed, never a NaN.
    let outcome = run_cli_at(&store, 0.0, &["log", "--limit", "abc"]);
    assert_eq!(outcome.code, 2);
    assert!(
        outcome
            .stderr
            .starts_with("REFUSED [cli/usage] --limit takes a whole number; got \"abc\""),
        "stderr:\n{}",
        outcome.stderr
    );

    // A non-finite --budget is refused.
    let outcome = run_cli_at(&store, 0.0, &["graph", "--budget", "abc"]);
    assert_eq!(outcome.code, 2);
    assert!(
        outcome
            .stderr
            .starts_with("REFUSED [cli/usage] --budget takes a number of bytes; got \"abc\""),
        "stderr:\n{}",
        outcome.stderr
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn text_modes_render_from_the_same_payload() {
    let corpus = corpus_dir();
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

    // log text: one line per checkpoint of the same payload, led by its
    // serial, with its age and the head that names it.
    let outcome = run_cli_at(&store, now, &["log"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let json = run_cli_at(&store, now, &["log", "--json"]);
    let doc = checkpoint_format::parse_json(&json.stdout).expect("log --json");
    let entries = doc
        .as_object()
        .and_then(|d| d.get("entries"))
        .and_then(|e| e.as_array())
        .expect("entries");
    assert!(!entries.is_empty());
    for entry in entries {
        let serial = entry
            .as_object()
            .and_then(|e| e.get("short_serial"))
            .and_then(|s| s.as_str())
            .expect("short_serial");
        assert!(
            outcome.stdout.lines().any(|l| l.starts_with(serial)),
            "log text omits {serial}:\n{}",
            outcome.stdout
        );
    }
    assert!(
        outcome.stdout.contains(" ago"),
        "log text shows ages:\n{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("(main)"),
        "log text names the head at the tip:\n{}",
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

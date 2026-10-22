//! Node-oracle tests: the SAME fixture store read through BOTH the frozen JS
//! engine (`node tests/oracle.mjs`) and this crate, requiring agreement on
//! every answer — id listing and serial resolution (with ambiguity refusals),
//! head listing order and current-head, journal entries/history/picker/undo/
//! redo, torn-tail law, divergence, fork points, roots and reachability, and
//! `readGraph` byte-for-byte via `JSON.stringify` vs `js_stringify`.
//!
//! If `node` is unavailable the test SKIPS LOUDLY (a warning on stderr),
//! never silently passes. Set `CKPT_HISTORY_ORACLE=required` to make a
//! missing node a hard failure.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::{
    divergence, find_fork_point, read_graph, total_bytes, CurrentHead, HeadStoreReader,
    JournalReader, LaneRegistryReader, RecordStoreReader, StoreReader, WalkOutcome,
    JOURNAL_HORIZON_MS,
};
use common::*;

/// `Date.parse("2026-08-20T02:00:00.000Z")` — the crate's strict-ISO parser
/// is crate-private, so the test pins the literal.
fn now_ms() -> f64 {
    1_787_191_200_000.0
}

/// Insertion-order `JSON.stringify` — the shared format-crate serializer
/// (the crate under test uses the same one for its budget receipts).
fn js_stringify(value: &JsonValue) -> String {
    checkpoint_format::stringify_json(value).expect("oracle values are plain parsed JSON")
}

fn engine_dir() -> PathBuf {
    js_oracle("src")
        .canonicalize()
        .expect("frozen engine source directory must exist")
}

struct Fixture {
    store_root: PathBuf,
    ids: Vec<String>,
    main: Vec<String>,
    branch: Vec<String>,
    unrelated: String,
}

/// Build the main store: a 6-record main line with lanes on the tip, a
/// 2-record branch off main[2], an unrelated root, a collation-rich head
/// set, a journal with undo/redo rows, and an in-flight restore intent.
fn build_fixture() -> Fixture {
    let root = temp_store("oracle-main");
    let paths = paths_of(&root);
    let mut ids = Vec::new();

    // Lane manifests + one content blob; the tip record carries all three lanes.
    let blob = write_blob(&paths, b"oracle blob bytes");
    let mut tip_lanes = JsonObject::new();
    tip_lanes.set(
        "files",
        write_manifest(&paths, "files", 1, files_payload(&[("src/lib.rs", &blob)])),
    );
    tip_lanes.set(
        "env",
        write_manifest(
            &paths,
            "env",
            1,
            JsonValue::Object(JsonObject::from([("providers", JsonValue::Array(vec![]))])),
        ),
    );
    tip_lanes.set(
        "state",
        write_manifest(
            &paths,
            "state",
            1,
            JsonValue::Object(JsonObject::from([("floors", JsonValue::Array(vec![]))])),
        ),
    );

    let ts = |day: u8| format!("2026-08-{day:02}T12:00:00.000Z");
    let mut main: Vec<String> = Vec::new();
    for i in 0..6usize {
        let parents: Vec<&str> = main
            .last()
            .map(|s: &String| s.as_str())
            .into_iter()
            .collect();
        let lanes = if i == 5 {
            tip_lanes.clone()
        } else {
            JsonObject::new()
        };
        let minted = mint_record(
            &paths,
            &ts((i + 1) as u8),
            &parents,
            lanes,
            &format!("main-{i}"),
        );
        ids.push(minted.id.clone());
        main.push(minted.id);
    }
    let mut branch: Vec<String> = Vec::new();
    for i in 0..2usize {
        let parent = if i == 0 {
            main[2].as_str()
        } else {
            branch[i - 1].as_str()
        };
        let minted = mint_record(
            &paths,
            &ts(10 + i as u8),
            &[parent],
            JsonObject::new(),
            &format!("branch-{i}"),
        );
        ids.push(minted.id.clone());
        branch.push(minted.id);
    }
    let unrelated = mint_record(&paths, &ts(12), &[], JsonObject::new(), "unrelated").id;
    ids.push(unrelated.clone());

    // Collation-rich head names (all legal per head/bad-name).
    for (name, id) in [
        ("main", main[5].as_str()),
        ("dev", branch[1].as_str()),
        ("A", main[0].as_str()),
        ("a", main[1].as_str()),
        ("a-b", main[2].as_str()),
        ("ab", main[3].as_str()),
        ("a_b", main[4].as_str()),
        ("aa", branch[0].as_str()),
        ("0", unrelated.as_str()),
        ("9z", main[0].as_str()),
        ("z", main[1].as_str()),
        ("Z", main[2].as_str()),
    ] {
        write_head(&paths, name, id, name == "dev", None, &ts(15));
    }
    write_current(&paths, "main", &ts(15));

    // Journal: three commands, then undo+redo of the third.
    let snap = |name: &str, id: Option<&str>| heads_snapshot(&[(name, id)]);
    let rows = vec![
        journal_row(
            1,
            &ts(16),
            "command",
            Some("save"),
            "save: first",
            snap("main", None),
            JsonValue::Null,
        ),
        journal_row(
            2,
            &ts(17),
            "command",
            Some("save"),
            "save: second",
            snap("main", Some(&main[0])),
            JsonValue::Null,
        ),
        journal_row(
            3,
            &ts(18),
            "command",
            Some("save"),
            "save: third",
            snap("main", Some(&main[1])),
            JsonValue::Null,
        ),
        JsonValue::Object(JsonObject::from([
            ("seq", JsonValue::Int(4)),
            ("ts", JsonValue::from(ts(19).as_str())),
            ("kind", JsonValue::from("undo")),
            ("target_seq", JsonValue::Int(3)),
            ("summary", JsonValue::from("undo: save: third")),
            ("inverse", snap("main", Some(&main[2]))),
            ("forward", snap("main", Some(&main[1]))),
        ])),
        JsonValue::Object(JsonObject::from([
            ("seq", JsonValue::Int(5)),
            ("ts", JsonValue::from(ts(19).as_str())),
            ("kind", JsonValue::from("redo")),
            ("target_seq", JsonValue::Int(3)),
            ("summary", JsonValue::from("redo: save: third")),
            ("inverse", snap("main", Some(&main[1]))),
            ("forward", snap("main", Some(&main[2]))),
        ])),
    ];
    write_journal(&root, &rows);

    // An in-flight restore intent pinning the rescue head.
    let restore = root.join("restore");
    std::fs::create_dir_all(&restore).unwrap();
    std::fs::write(
        restore.join("restore-intent.json"),
        checkpoint_format::canonicalize(&JsonValue::Object(JsonObject::from([
            ("rescue_head", JsonValue::from("dev")),
            ("target", JsonValue::from(branch[1].as_str())),
        ])))
        .unwrap(),
    )
    .unwrap();

    Fixture {
        store_root: root,
        ids,
        main,
        branch,
        unrelated,
    }
}

/// The exact corpus handed to the oracle's collation battery.
fn fixture_collation_corpus() -> Vec<String> {
    [
        "a",
        "A",
        "aa",
        "aA",
        "Aa",
        "AA",
        "ab",
        "a-b",
        "a_b",
        "a.b",
        "a/b",
        "a-",
        "a_",
        "a.",
        "a/",
        "a0",
        "0",
        "9z",
        "9-z",
        "_",
        "-",
        ".",
        "/",
        "z",
        "Z",
        "zz-1",
        "Z9",
        "main",
        "Main",
        "dev/x",
        "dev.x",
        "dev_x",
        "dev-1",
        "dev/1/x",
        "xxxxxxxxxxxxxxxxxxxx",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// The ambiguity store: two hand-placed record files sharing an 8-char prefix.
fn build_ambiguity_store() -> PathBuf {
    let root = temp_store("oracle-amb");
    let paths = paths_of(&root);
    let shard = paths.records_dir.join("ab");
    std::fs::create_dir_all(&shard).unwrap();
    for tail in ["0".repeat(56), "1".repeat(56)] {
        std::fs::write(shard.join(format!("abcdef01{tail}.json")), b"{}").unwrap();
    }
    root
}

fn build_torn_stores() -> (PathBuf, PathBuf) {
    let tail_root = temp_store("oracle-torn-tail");
    let rows = vec![
        journal_row(
            1,
            "2026-08-16T12:00:00.000Z",
            "command",
            Some("save"),
            "one",
            heads_snapshot(&[("main", None)]),
            JsonValue::Null,
        ),
        journal_row(
            2,
            "2026-08-17T12:00:00.000Z",
            "command",
            Some("save"),
            "two",
            heads_snapshot(&[("main", None)]),
            JsonValue::Null,
        ),
    ];
    write_journal(&tail_root, &rows);
    append_journal_raw(&tail_root, "{\"seq\":3,\"ts\":\"2026-08");

    let interior_root = temp_store("oracle-torn-interior");
    write_journal(&interior_root, &rows);
    append_journal_raw(&interior_root, "{\"seq\":3,\"oops\n");
    append_journal_raw(
        &interior_root,
        "{\"seq\":4,\"ts\":\"2026-08-18T12:00:00.000Z\",\"kind\":\"command\"}\n",
    );
    (tail_root, interior_root)
}

fn write_spec(fixture: &Fixture, amb: &Path, torn: &(PathBuf, PathBuf)) -> PathBuf {
    let pairs: Vec<JsonValue> = [
        (fixture.main[5].clone(), fixture.main[5].clone()), // same
        (fixture.main[5].clone(), fixture.main[0].clone()), // descendant
        (fixture.main[0].clone(), fixture.main[5].clone()), // ancestor
        (fixture.main[5].clone(), fixture.branch[1].clone()), // parted
        (fixture.main[5].clone(), fixture.unrelated.clone()), // unrelated
    ]
    .iter()
    .map(|(a, b)| {
        JsonValue::Array(vec![
            JsonValue::from(a.as_str()),
            JsonValue::from(b.as_str()),
        ])
    })
    .collect();
    let divergence_pairs: Vec<JsonValue> = [
        (fixture.main[5].clone(), fixture.branch[1].clone()),
        (fixture.main[5].clone(), fixture.unrelated.clone()),
        (fixture.main[3].clone(), fixture.main[3].clone()),
    ]
    .iter()
    .map(|(a, b)| {
        JsonValue::Array(vec![
            JsonValue::from(a.as_str()),
            JsonValue::from(b.as_str()),
        ])
    })
    .collect();
    let collation_corpus: Vec<JsonValue> = [
        "a",
        "A",
        "aa",
        "aA",
        "Aa",
        "AA",
        "ab",
        "a-b",
        "a_b",
        "a.b",
        "a/b",
        "a-",
        "a_",
        "a.",
        "a/",
        "a0",
        "0",
        "9z",
        "9-z",
        "_",
        "-",
        ".",
        "/",
        "z",
        "Z",
        "zz-1",
        "Z9",
        "main",
        "Main",
        "dev/x",
        "dev.x",
        "dev_x",
        "dev-1",
        "dev/1/x",
        "x".repeat(20).as_str(),
    ]
    .into_iter()
    .map(JsonValue::from)
    .collect();
    let spec = JsonValue::Object(JsonObject::from([
        ("collation_corpus", JsonValue::Array(collation_corpus)),
        (
            "store_root",
            JsonValue::from(fixture.store_root.to_str().unwrap()),
        ),
        ("ambiguity_root", JsonValue::from(amb.to_str().unwrap())),
        ("torn_tail_root", JsonValue::from(torn.0.to_str().unwrap())),
        (
            "torn_interior_root",
            JsonValue::from(torn.1.to_str().unwrap()),
        ),
        ("now", JsonValue::Int(now_ms() as i64)),
        (
            "ids",
            JsonValue::Array(
                fixture
                    .ids
                    .iter()
                    .map(|i| JsonValue::from(i.as_str()))
                    .collect(),
            ),
        ),
        ("fork_pairs", JsonValue::Array(pairs)),
        ("divergence_pairs", JsonValue::Array(divergence_pairs)),
        (
            "budgets",
            JsonValue::Array(
                vec![65536, 3000, 1200, 400, 10]
                    .into_iter()
                    .map(JsonValue::Int)
                    .collect(),
            ),
        ),
        (
            "details",
            JsonValue::Array(vec![JsonValue::from("full"), JsonValue::from("lines")]),
        ),
    ]));
    let spec_path = std::env::temp_dir().join(format!(
        "ckpt-history-oracle-spec-{}-{}-{}.json",
        std::process::id(),
        {
            // The clock alone is not unique (a coarse Windows timer gives two
            // parallel tests the same reading); this counter is.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        },
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&spec_path, checkpoint_format::canonicalize(&spec).unwrap()).unwrap();
    spec_path
}

/// The Rust projection of oracle.mjs's `capture`: {ok: V} | {refused, detail}.
fn capture<T>(
    result: Result<T, checkpoint_history::Error>,
    to_json: impl Fn(&T) -> JsonValue,
) -> JsonValue {
    match result {
        Ok(value) => JsonValue::Object(JsonObject::from([("ok", to_json(&value))])),
        Err(err) => {
            let detail = match &err {
                checkpoint_history::Error::Checkpoint(e) => JsonValue::Object(e.detail.clone()),
                checkpoint_history::Error::Io(_) => JsonValue::Null,
            };
            JsonValue::Object(JsonObject::from([
                ("refused", JsonValue::from(err.code_string())),
                ("detail", detail),
            ]))
        }
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn byte_exact_against_frozen_js_engine() {
    let fixture = build_fixture();
    let amb = build_ambiguity_store();
    let torn = build_torn_stores();
    let spec_path = write_spec(&fixture, &amb, &torn);

    let oracle = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/oracle.mjs");
    let output = match Command::new("node")
        .arg(&oracle)
        .arg(&spec_path)
        .env("ENGINE_DIR", engine_dir())
        .output()
    {
        Ok(output) => output,
        Err(_) => {
            let message = "ORACLE TEST SKIPPED: `node` is not on PATH; agreement with the frozen \
                           JS engine was NOT verified. Set CKPT_HISTORY_ORACLE=required to make \
                           this a hard failure.";
            eprintln!("WARNING: {message}");
            assert!(
                std::env::var("CKPT_HISTORY_ORACLE").as_deref() != Ok("required"),
                "{message}"
            );
            return;
        }
    };
    assert!(
        output.status.success(),
        "oracle script failed: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let js = checkpoint_format::parse_json(&String::from_utf8(output.stdout).unwrap())
        .expect("oracle output must parse");

    let mut failures: Vec<String> = Vec::new();
    fn check(failures: &mut Vec<String>, name: &str, rust: &JsonValue, js_side: &JsonValue) {
        if rust != js_side {
            failures.push(format!(
                "  {name}:\n    rust: {}\n    js:   {}",
                js_stringify(rust),
                js_stringify(js_side)
            ));
        }
    }

    let paths = paths_of(&fixture.store_root);
    let records = RecordStoreReader::new(&paths.records_dir);
    let heads = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    let journal = JournalReader::new(&fixture.store_root);

    // --- records ---
    check(
        &mut failures,
        "list_ids",
        &JsonValue::Array(
            records
                .list_ids()
                .unwrap()
                .iter()
                .map(|i| JsonValue::from(i.as_str()))
                .collect(),
        ),
        js.g("list_ids"),
    );
    let js_serials = js.g("mint_serial");
    let js_resolve = js.g("resolve");
    for id in &fixture.ids {
        check(
            &mut failures,
            &format!("mint_serial:{id}"),
            &JsonValue::from(records.mint_serial(id).unwrap().as_str()),
            js_serials.g(id),
        );
        check(
            &mut failures,
            &format!("resolve:{id}"),
            &capture(records.resolve(id), |v| JsonValue::from(v.as_str())),
            js_resolve.g(id),
        );
        check(
            &mut failures,
            &format!("resolve-prefix:{id}"),
            &capture(records.resolve(&id[..8]), |v| JsonValue::from(v.as_str())),
            js_resolve.g(&id[..8]),
        );
    }

    // --- ambiguity store (refusal code + candidates, detail shape differs) ---
    let amb_records = RecordStoreReader::new(paths_of(&amb).records_dir);
    let js_amb = js.g("ambiguity");
    let rust_prefix = capture(amb_records.resolve("abcdef01"), |v| {
        JsonValue::from(v.as_str())
    });
    assert_eq!(
        rust_prefix.g("refused").as_str(),
        js_amb.g("prefix").g("refused").as_str(),
        "ambiguity refusal code"
    );
    assert_eq!(
        rust_prefix.g("detail").g("candidates"),
        js_amb.g("prefix").g("detail").g("candidates"),
        "ambiguity candidates"
    );
    check(
        &mut failures,
        "ambiguity-longer",
        &capture(amb_records.resolve("abcdef010"), |v| {
            JsonValue::from(v.as_str())
        }),
        js_amb.g("longer_a"),
    );
    check(
        &mut failures,
        "ambiguity-serial-a",
        &JsonValue::from(
            amb_records
                .mint_serial(&("abcdef01".to_string() + &"0".repeat(56)))
                .unwrap()
                .as_str(),
        ),
        js_amb.g("serial_a"),
    );
    check(
        &mut failures,
        "ambiguity-serial-b",
        &JsonValue::from(
            amb_records
                .mint_serial(&("abcdef01".to_string() + &"1".repeat(56)))
                .unwrap()
                .as_str(),
        ),
        js_amb.g("serial_b"),
    );

    // --- heads ---
    check(
        &mut failures,
        "heads_list",
        &JsonValue::Array(heads.list().unwrap()),
        js.g("heads_list"),
    );
    let rust_current = match heads.current().unwrap() {
        CurrentHead::NoName => {
            JsonValue::Object(JsonObject::from([("undefined", JsonValue::Bool(true))]))
        }
        other => JsonValue::Object(JsonObject::from([(
            "ok",
            match other {
                CurrentHead::Absent => JsonValue::Null,
                CurrentHead::Name(value) => value,
                CurrentHead::NoName => unreachable!(),
            },
        )])),
    };
    check(
        &mut failures,
        "current-head",
        &rust_current,
        js.g("current"),
    );

    // --- journal ---
    let js_journal = js.g("journal");
    check(
        &mut failures,
        "journal-entries",
        &JsonValue::Array(journal.entries().unwrap()),
        js_journal.g("entries"),
    );
    let history = journal.history(None, false, now_ms()).unwrap();
    check(
        &mut failures,
        "journal-history",
        &JsonValue::Object(JsonObject::from([
            ("entries", JsonValue::Array(history.entries)),
            ("window", history.window.to_json()),
        ])),
        js_journal.g("history"),
    );
    let history_all = journal.history(None, true, now_ms()).unwrap();
    check(
        &mut failures,
        "journal-history-all",
        &JsonValue::Object(JsonObject::from([
            ("entries", JsonValue::Array(history_all.entries)),
            ("window", history_all.window.to_json()),
        ])),
        js_journal.g("history_all"),
    );
    check(
        &mut failures,
        "journal-picker",
        &JsonValue::Array(journal.picker(None).unwrap()),
        js_journal.g("picker"),
    );
    check(
        &mut failures,
        "journal-undo-target",
        &journal.undo_target().unwrap().unwrap_or(JsonValue::Null),
        js_journal.g("undo_target"),
    );
    check(
        &mut failures,
        "journal-redo-target",
        &journal.redo_target().unwrap().unwrap_or(JsonValue::Null),
        js_journal.g("redo_target"),
    );
    check(
        &mut failures,
        "journal-consecutive-undo",
        &JsonValue::Bool(journal.is_consecutive_undo().unwrap()),
        js_journal.g("consecutive_undo"),
    );
    check(
        &mut failures,
        "journal-intervening",
        &JsonValue::Array(journal.intervening_commands().unwrap()),
        js_journal.g("intervening"),
    );
    let mut offered: Vec<i64> = checkpoint_history::offered_seqs(&journal)
        .unwrap()
        .into_iter()
        .collect();
    offered.sort();
    check(
        &mut failures,
        "journal-offered-seqs",
        &JsonValue::Array(offered.into_iter().map(JsonValue::Int).collect()),
        js_journal.g("offered"),
    );

    // --- collation battery ---
    let mut rust_sorted: Vec<String> = fixture_collation_corpus();
    rust_sorted.sort_by(|a, b| locale_compare_ascii(a, b));
    check(
        &mut failures,
        "collation",
        &JsonValue::Array(
            rust_sorted
                .iter()
                .map(|s| JsonValue::from(s.as_str()))
                .collect(),
        ),
        js.g("collation"),
    );

    // --- torn journals ---
    let torn_journal = JournalReader::new(&torn.0);
    check(
        &mut failures,
        "torn-tail-entries",
        &JsonValue::Array(torn_journal.entries().unwrap()),
        js.g("torn_tail_entries"),
    );
    assert!(
        torn_journal.scan().unwrap().torn.is_some(),
        "torn tail must be surfaced"
    );
    let interior_journal = JournalReader::new(&torn.1);
    // The `cause` is the raw SyntaxError message in JS (register #16: raw
    // surfaces unpinned) — compare the refusal code and the structured
    // detail fields, not the parser's sentence.
    let strip_cause = |v: &JsonValue| -> JsonValue {
        let Some(mut object) = v.as_object().cloned() else {
            return v.clone();
        };
        if let Some(mut detail) = object.get("detail").and_then(JsonValue::as_object).cloned() {
            detail.remove("cause");
            object.set("detail", JsonValue::Object(detail));
        }
        JsonValue::Object(object)
    };
    check(
        &mut failures,
        "torn-interior-refusal",
        &strip_cause(&capture(interior_journal.entries(), |v| {
            JsonValue::Array(v.clone())
        })),
        &strip_cause(js.g("torn_interior")),
    );

    // --- divergence + fork points ---
    let pairs = [
        (fixture.main[5].as_str(), fixture.branch[1].as_str()),
        (fixture.main[5].as_str(), fixture.unrelated.as_str()),
        (fixture.main[3].as_str(), fixture.main[3].as_str()),
    ];
    for (index, (a, b)) in pairs.iter().enumerate() {
        check(
            &mut failures,
            &format!("divergence:{index}"),
            &divergence(&records, a, b, None).unwrap().to_json(),
            &js.g("divergence").as_array().unwrap()[index],
        );
    }
    let fork_pairs = [
        (fixture.main[5].as_str(), fixture.main[5].as_str()),
        (fixture.main[5].as_str(), fixture.main[0].as_str()),
        (fixture.main[0].as_str(), fixture.main[5].as_str()),
        (fixture.main[5].as_str(), fixture.branch[1].as_str()),
        (fixture.main[5].as_str(), fixture.unrelated.as_str()),
    ];
    for (index, (a, b)) in fork_pairs.iter().enumerate() {
        check(
            &mut failures,
            &format!("fork:{index}"),
            &find_fork_point(&records, a, b, None).unwrap(),
            &js.g("forks").as_array().unwrap()[index],
        );
    }

    // --- readGraph: byte-exact ---
    for graph_case in js.g("graphs").as_array().unwrap() {
        let detail = graph_case.g("detail").as_str().unwrap();
        let budget = graph_case.g("budgetBytes").as_int().unwrap() as u64;
        let rust_graph = read_graph(&records, &heads, now_ms(), detail, budget).unwrap();
        let rust_json = js_stringify(&rust_graph);
        let js_json = graph_case.g("json").as_str().unwrap();
        if rust_json != js_json {
            // Find the first differing byte to make the failure debuggable.
            let at = rust_json
                .bytes()
                .zip(js_json.bytes())
                .position(|(a, b)| a != b)
                .unwrap_or(rust_json.len().min(js_json.len()));
            failures.push(format!(
                "  readGraph({detail}, {budget}): first difference at byte {at}\n    rust: {}\n    js:   {}",
                &rust_json[at.saturating_sub(80)..(at + 120).min(rust_json.len())],
                &js_json[at.saturating_sub(80)..(at + 120).min(js_json.len())],
            ));
        }
    }

    // --- roots + reachability ---
    let store = StoreReader::new(&fixture.store_root);
    let roots_outcome = store.roots(now_ms()).unwrap();
    let rust_roots = match &roots_outcome {
        WalkOutcome::Complete(collected) => JsonValue::Object(JsonObject::from([
            ("complete", JsonValue::Bool(true)),
            (
                "roots",
                JsonValue::Array(collected.roots.iter().map(|r| r.to_json()).collect()),
            ),
            ("journal", JsonValue::Object(collected.journal.clone())),
        ])),
        WalkOutcome::CannotTell { reason, detail } => JsonValue::Object(JsonObject::from([
            ("complete", JsonValue::Bool(false)),
            ("reason", JsonValue::from(reason.as_str())),
            ("detail", JsonValue::Object(detail.clone())),
        ])),
    };
    check(&mut failures, "roots", &rust_roots, js.g("roots"));

    if let WalkOutcome::Complete(collected) = &roots_outcome {
        let reachable = store.reachable(&collected.roots).unwrap();
        let WalkOutcome::Complete(set) = &reachable else {
            panic!("oracle fixture walk must complete: {reachable:?}");
        };
        let rust_reachable = JsonValue::Object(JsonObject::from([
            ("complete", JsonValue::Bool(true)),
            ("records", JsonValue::Int(set.records)),
            (
                "objects",
                JsonValue::Array(set.objects.iter().map(|o| o.to_json()).collect()),
            ),
            (
                "total_bytes",
                JsonValue::Int(total_bytes(&reachable).unwrap() as i64),
            ),
        ]));
        check(
            &mut failures,
            "reachable",
            &rust_reachable,
            js.g("reachable"),
        );
    }

    let _ = LaneRegistryReader::engine_lanes(); // surfaced for API users
    let _ = JOURNAL_HORIZON_MS;

    assert!(
        failures.is_empty(),
        "oracle mismatches against the frozen JS engine:\n{}",
        failures.join("\n")
    );
}

/// The retired JS engine, reached only by `#[ignore]`d differential tests.
fn js_oracle(rel: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("CHECKPOINT_JS_ORACLE")
        .expect("set CHECKPOINT_JS_ORACLE to the retired JS checkpoint-engine package directory");
    std::path::PathBuf::from(dir).join(rel)
}

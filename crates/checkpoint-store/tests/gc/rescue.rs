//! Rescue-head retention through the public GC surface: what the dry run
//! announces, what `--yes` closes, what is never touched, and what the
//! receipts say.

use checkpoint_format::{parse_json, JsonObject, JsonValue};

use super::support::{
    add_record, add_rescue_heads, fixture, gc, names, set_retention, write_head, TIP,
};

const CLOCK: &str = "4102444800000";

fn rows(path: &std::path::Path) -> Vec<JsonObject> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| parse_json(line).unwrap().into_object().unwrap())
        .collect()
}

fn only_run(root: &std::path::Path) -> std::path::PathBuf {
    let mut runs: Vec<_> = std::fs::read_dir(root.join("gc"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(runs.len(), 1, "{runs:?}");
    runs.pop().unwrap()
}

fn rescue_report(outcome: &checkpoint_store::GcOutcome) -> JsonValue {
    outcome.payload.get("rescue_heads").unwrap().clone()
}

#[test]
fn dry_run_lists_the_heads_that_will_be_closed_and_touches_nothing() {
    let root = fixture();
    let heads = add_rescue_heads(&root, 10);
    // The two oldest are tied on created_at in a second pair: name breaks it.
    write_head(
        &root,
        "pre-main-aa",
        TIP,
        "2026-01-01T00:00:00.000Z",
        true,
        false,
    );
    write_head(
        &root,
        "pre-main-ab",
        TIP,
        "2026-01-01T00:00:00.000Z",
        true,
        false,
    );
    let before = std::fs::read_dir(root.join("heads")).unwrap().count();
    let outcome = gc(&root, false, CLOCK);
    let report = rescue_report(&outcome);
    assert_eq!(
        names(&report, "will_close"),
        vec![
            "pre-main-aa",
            "pre-main-ab",
            heads[0].as_str(),
            heads[1].as_str()
        ],
        "oldest first by created_at, then name; 12 stamped heads - 8 kept = 4"
    );
    let report = report.as_object().unwrap();
    assert_eq!(report.get("limit"), Some(&JsonValue::Int(8)));
    assert_eq!(report.get("stamped"), Some(&JsonValue::Int(12)));
    assert!(names_empty(report, "closed") && names_empty(report, "skipped"));
    assert!(outcome
        .lines
        .iter()
        .any(|line| line.starts_with("This run would CLOSE 4 rescue head(s)")));
    assert!(outcome
        .lines
        .iter()
        .any(|line| line.starts_with("  close head pre-main-aa ")));
    assert_eq!(
        std::fs::read_dir(root.join("heads")).unwrap().count(),
        before
    );
    assert!(!root.join("gc").exists(), "a dry run writes no receipts");
}

fn names_empty(report: &JsonObject, key: &str) -> bool {
    report.get(key).unwrap().as_array().unwrap().is_empty()
}

#[test]
fn dry_run_preview_counts_what_closing_would_free() {
    let root = fixture();
    let only = add_record(&root, 7);
    write_head(
        &root,
        "pre-main-only",
        &only,
        "2026-01-01T00:00:00.000Z",
        true,
        false,
    );
    add_rescue_heads(&root, 8);
    let outcome = gc(&root, false, CLOCK);
    let ids: Vec<String> = outcome
        .payload
        .get("collectable")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            row.as_object()
                .unwrap()
                .get("id")
                .and_then(JsonValue::as_str)
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        ids,
        vec![only],
        "the record only the oldest rescue head held"
    );
}

#[test]
fn consented_run_closes_oldest_beyond_the_bound_and_frees_their_records_in_the_same_run() {
    let root = fixture();
    let only = add_record(&root, 11);
    // Oldest of all, and the only holder of `only`.
    write_head(
        &root,
        "pre-main-oldest",
        &only,
        "2026-01-01T00:00:00.000Z",
        true,
        false,
    );
    let heads = add_rescue_heads(&root, 8);
    // Protected and out-of-bound heads, all OLDER than every counted head.
    write_head(
        &root,
        "pre-main-pinned",
        TIP,
        "2025-12-01T00:00:00.000Z",
        true,
        true,
    );
    write_head(
        &root,
        "pre-main-legacy",
        TIP,
        "2025-12-02T00:00:00.000Z",
        false,
        false,
    );
    write_head(
        &root,
        "plain-user-head",
        TIP,
        "2025-12-03T00:00:00.000Z",
        false,
        false,
    );
    let outcome = gc(&root, true, CLOCK);

    let report = rescue_report(&outcome);
    assert_eq!(names(&report, "will_close"), vec!["pre-main-oldest"]);
    assert_eq!(names(&report, "closed"), vec!["pre-main-oldest"]);
    assert!(names_empty(report.as_object().unwrap(), "skipped"));
    // Legacy unstamped pre-* heads are REPORTED, never touched; a user head
    // that merely is not a rescue head is not even reported.
    assert_eq!(
        names(&report, "outside_bound"),
        vec!["pre-main-legacy"],
        "unstamped pre-* heads are reported outside the bound"
    );
    assert!(outcome
        .lines
        .iter()
        .any(|line| line.starts_with("CLOSED 1 rescue head(s)")));
    assert!(outcome
        .lines
        .iter()
        .any(|line| line.contains("pre-main-legacy (unstamped-legacy)")));

    let heads_dir = root.join("heads");
    assert!(!heads_dir.join("pre-main-oldest.json").exists());
    for survivor in heads.iter().map(String::as_str).chain([
        "main",
        "pre-main-pinned",
        "pre-main-legacy",
        "plain-user-head",
    ]) {
        assert!(
            heads_dir.join(format!("{survivor}.json")).exists(),
            "{survivor}"
        );
    }
    // Same-run freeing: the head went first, THEN the mark ran.
    let record = root
        .join("records")
        .join(&only[..2])
        .join(format!("{only}.json"));
    assert!(
        !record.exists(),
        "the closed head's private record is swept in this run"
    );
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    assert_eq!(sweep.get("swept_objects"), Some(&JsonValue::Int(1)));

    // Receipts: decision row BEFORE the progress row, both in the run dir.
    let run = only_run(&root);
    let lines = rows(&run.join("heads.jsonl"));
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[0].get("record_type"),
        Some(&JsonValue::from("checkpoint-gc-head-decision"))
    );
    assert_eq!(
        lines[0].get("head"),
        Some(&JsonValue::from("pre-main-oldest"))
    );
    assert_eq!(
        lines[0].get("checkpoint_id"),
        Some(&JsonValue::from(only.as_str()))
    );
    assert_eq!(lines[0].get("verdict"), Some(&JsonValue::from("close")));
    assert_eq!(lines[0].get("limit"), Some(&JsonValue::Int(8)));
    assert_eq!(
        lines[1].get("record_type"),
        Some(&JsonValue::from("checkpoint-gc-head-closed"))
    );
    assert_eq!(lines[1].get("outcome"), Some(&JsonValue::from("closed")));
    // The staged (witnessed) removal is kept under the run, emptied.
    let staged = run.join("head-removals/pre-main-oldest.json");
    assert_eq!(std::fs::metadata(staged).unwrap().len(), 0);
}

#[test]
fn nothing_closes_at_or_under_the_bound_and_no_head_receipts_are_written() {
    let root = fixture();
    add_rescue_heads(&root, 8);
    let outcome = gc(&root, true, CLOCK);
    assert!(names_empty(
        rescue_report(&outcome).as_object().unwrap(),
        "closed"
    ));
    assert_eq!(std::fs::read_dir(root.join("heads")).unwrap().count(), 9);
    assert!(!only_run(&root).join("heads.jsonl").exists());
}

#[test]
fn current_and_promoted_rescue_heads_are_exempt_and_do_not_count() {
    let root = fixture();
    // 9 counted heads + a promoted one + one the current pointer names.
    add_rescue_heads(&root, 9);
    write_head(
        &root,
        "pre-main-pinned",
        TIP,
        "2025-01-01T00:00:00.000Z",
        true,
        true,
    );
    write_head(
        &root,
        "pre-main-here",
        TIP,
        "2025-01-02T00:00:00.000Z",
        true,
        false,
    );
    std::fs::write(
        root.join("current-head.json"),
        r#"{"name":"pre-main-here","updated_at":"2026-01-05T00:00:04.000Z"}"#,
    )
    .unwrap();
    let outcome = gc(&root, true, CLOCK);
    let report = rescue_report(&outcome);
    assert_eq!(
        report.as_object().unwrap().get("stamped"),
        Some(&JsonValue::Int(11))
    );
    assert_eq!(
        report.as_object().unwrap().get("counted"),
        Some(&JsonValue::Int(9))
    );
    assert_eq!(names(&report, "closed"), vec!["pre-main-00"]);
    assert!(root.join("heads/pre-main-pinned.json").exists());
    assert!(root.join("heads/pre-main-here.json").exists());
}

#[test]
fn store_json_retention_overrides_the_default_and_malformed_retention_refuses_before_any_effect() {
    let root = fixture();
    add_rescue_heads(&root, 5);
    set_retention(
        &root,
        Some(JsonValue::Object(JsonObject::from([(
            "max_rescue_heads",
            JsonValue::Int(2),
        )]))),
    );
    let dry = rescue_report(&gc(&root, false, CLOCK));
    assert_eq!(
        names(&dry, "will_close"),
        vec!["pre-main-00", "pre-main-01", "pre-main-02"]
    );
    assert_eq!(
        dry.as_object().unwrap().get("limit"),
        Some(&JsonValue::Int(2))
    );

    // Malformed: refuse, close nothing, write nothing.
    set_retention(
        &root,
        Some(JsonValue::Object(JsonObject::from([(
            "max_rescue_heads",
            JsonValue::from("2"),
        )]))),
    );
    for consented in [false, true] {
        let err = super::support::with_clock(CLOCK, || {
            checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
                root: root.to_path_buf(),
                consented,
                project_id: None,
            })
        })
        .unwrap_err();
        assert_eq!(err.code, "store/config-bad-retention");
    }
    assert_eq!(std::fs::read_dir(root.join("heads")).unwrap().count(), 6);
    assert!(!root.join("gc").exists());

    // An old config (no retention block at all) keeps working: default 8.
    set_retention(&root, None);
    assert_eq!(
        rescue_report(&gc(&root, false, CLOCK))
            .as_object()
            .unwrap()
            .get("limit"),
        Some(&JsonValue::Int(8))
    );
}

#[test]
fn an_unreadable_head_refuses_as_cannot_assess_before_any_effect() {
    let root = fixture();
    add_rescue_heads(&root, 10);
    std::fs::write(
        root.join("heads").join("pre-main-03.json"),
        b"{\"checkpoint_id\":null}\n",
    )
    .unwrap();
    for consented in [false, true] {
        let err = super::support::with_clock(CLOCK, || {
            checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
                root: root.to_path_buf(),
                consented,
                project_id: None,
            })
        })
        .unwrap_err();
        assert_eq!(err.code, "gc/cannot-assess");
        let detail = err.detail.get("detail").unwrap().as_object().unwrap();
        assert_eq!(detail.get("code"), Some(&JsonValue::from("head/bad-shape")));
    }
    assert_eq!(std::fs::read_dir(root.join("heads")).unwrap().count(), 11);
    assert!(!root.join("gc").exists());
}

/// Every file below `root` with its bytes, except the writer lock's own.
fn files(root: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if !path.to_string_lossy().contains("lock") {
                found.push((path.clone(), std::fs::read(path).unwrap()));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn damage_that_stops_the_mark_refuses_before_any_head_is_closed() {
    for damage in ["journal", "ancestor"] {
        let root = fixture();
        add_rescue_heads(&root, 10);
        if damage == "journal" {
            std::fs::write(root.join("journal.jsonl"), "not a row\n").unwrap();
        } else {
            let id = add_record(&root, 7);
            write_head(&root, "side", &id, "2026-01-01T00:00:00.000Z", false, false);
            let record = root.join("records").join(&id[..2]);
            std::fs::write(record.join(format!("{id}.json")), "{}").unwrap();
        }
        let before = files(&root);
        super::support::with_clock(CLOCK, || {
            checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
                root: root.to_path_buf(),
                consented: true,
                project_id: None,
            })
        })
        .unwrap_err();
        assert!(files(&root) == before, "{damage}: the store was changed");
        assert!(!root.join("gc").exists(), "{damage}: no run was opened");
    }
}

#[test]
fn a_foreign_project_assertion_refuses_before_any_head_is_closed() {
    let root = fixture();
    add_rescue_heads(&root, 10);
    let err = super::support::with_clock(CLOCK, || {
        checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
            root: root.to_path_buf(),
            consented: true,
            project_id: Some("someone/else".to_string()),
        })
    })
    .unwrap_err();
    assert_eq!(err.code, "store/foreign-store");
    assert_eq!(std::fs::read_dir(root.join("heads")).unwrap().count(), 11);
}

#[test]
fn a_head_named_by_an_in_flight_restore_intent_is_never_closed() {
    let root = fixture();
    add_rescue_heads(&root, 10);
    std::fs::create_dir_all(root.join("restore")).unwrap();
    std::fs::write(
        root.join("restore/restore-intent.json"),
        r#"{"rescue_head":"pre-main-00","rescue_ref":"pre-main-00@x"}"#,
    )
    .unwrap();
    let outcome = gc(&root, true, CLOCK);
    let closed = names(&rescue_report(&outcome), "closed");
    // 10 stamped, one exempt (the intent's) => 9 counted => exactly one over.
    assert_eq!(closed, vec!["pre-main-01"]);
    assert!(root.join("heads/pre-main-00.json").exists());
}

#[test]
fn unreadable_restore_intent_refuses_before_closing_rescues_or_sweeping() {
    use checkpoint_store::{garbage_collect, GcRequest};

    use super::support::{add_orphans, with_clock};
    let root = fixture();
    add_rescue_heads(&root, 10);
    let (record, blob) = add_orphans(&root);
    std::fs::create_dir_all(root.join("restore")).unwrap();
    // A load whose head is damaged or missing, and another restore's.
    let lineage = |head: &str| {
        let lineage = format!(r#""target_id":"{TIP}","rescue_id":null,"later_rescues":[]{head}"#);
        format!(r#"{{"rescue_head":null,"phase":"writing","lineage":{{{lineage}}}}}"#)
    };
    let heads = [
        r#","verb":"load","target_head":7"#,
        r#","verb":"load","target_head":null"#,
        r#","verb":"load""#,
        r#","verb":"restore-files","target_head":7"#,
    ]
    .map(lineage);
    let malformed = [
        "{",
        "null",
        "{}",
        r#"{"rescue_head":null,"phase":"complete"}"#,
        r#"{"rescue_head":null,"lineage":{}}"#,
    ];
    for malformed in malformed
        .into_iter()
        .chain(heads.iter().map(String::as_str))
    {
        std::fs::write(root.join("restore/restore-intent.json"), malformed).unwrap();
        for consented in [false, true] {
            let error = with_clock(CLOCK, || {
                garbage_collect(GcRequest {
                    root: root.to_path_buf(),
                    consented,
                    project_id: None,
                })
            })
            .unwrap_err();
            assert_eq!(error.code, "gc/cannot-assess");
            assert_eq!(
                error.detail.get("reason").and_then(JsonValue::as_str),
                Some("restore-intent-unreadable")
            );
            assert_eq!(std::fs::read_dir(root.join("heads")).unwrap().count(), 11);
            assert!(record.exists() && blob.exists());
            assert!(!root.join("gc").exists());
        }
    }
    // One that was given a checkpoint and no head is whole.
    let whole = lineage(r#","verb":"restore-files","target_head":null"#);
    std::fs::write(root.join("restore/restore-intent.json"), whole).unwrap();
    gc(&root, false, CLOCK);
}

#[test]
fn unknown_head_keys_ride_through_readers_and_the_stamp_survives_a_real_checkpoint() {
    // The stamp must not break any reader that predates it: a head with an
    // extra key still lists, resolves and roots.
    let root = fixture();
    write_head(
        &root,
        "pre-main-x",
        TIP,
        "2026-02-01T00:00:00.000Z",
        true,
        false,
    );
    let reader = checkpoint_history::StoreReader::new(&root);
    let listed = reader.heads.list().unwrap();
    assert!(listed
        .iter()
        .any(|head| { head.as_object().unwrap().get("rescue") == Some(&JsonValue::Bool(true)) }));
    assert!(reader.resolve(Some("pre-main-x")).is_ok());
    let outcome = gc(&root, false, CLOCK);
    assert!(outcome
        .payload
        .get("roots")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .any(|root| format!("{root:?}").contains("pre-main-x")));
}

fn open_restore_intent(root: &std::path::Path, phase: &str, ids: [&str; 3], later_head: &str) {
    open_restore_intent_of("main", root, phase, ids, later_head);
}

fn open_restore_intent_of(
    target_head: &str,
    root: &std::path::Path,
    phase: &str,
    ids: [&str; 3],
    later_head: &str,
) {
    let finished = if phase == "complete" {
        r#","finished_at":"2026-01-01T00:00:00.000Z""#
    } else {
        ""
    };
    std::fs::create_dir_all(root.join("restore")).unwrap();
    std::fs::write(
        root.join("restore/restore-intent.json"),
        format!(
            r#"{{"phase":"{phase}","rescue_head":"gone-head","rescue_ref":"gone-head@x"{finished},
"lineage":{{"verb":"load","target_id":"{}","target_head":"{target_head}","target_ref":"{target_head}","scope":null,
"rescue_id":"{}","later_rescues":[{{"rescue_ref":"{later_head}@y","rescue_head":"{later_head}","rescue_id":"{}"}}],"attempt":2}}}}"#,
            ids[0], ids[1], ids[2]
        ),
    )
    .unwrap();
}

/// R10. While a restore is open, the checkpoint it is moving to, the rescue copy
/// taken before it began and every later rescue copy are kept even when no
/// head names them (the head moved, was deleted, or was closed). Once the
/// restore is complete they are ordinary garbage again.
#[test]
fn the_target_and_every_rescue_of_an_open_restore_survive_collection() {
    let root = fixture();
    let ids = [
        checkpoint_store_test_record(&root, 101),
        checkpoint_store_test_record(&root, 102),
        checkpoint_store_test_record(&root, 103),
    ];
    let file = |id: &str| {
        root.join("records")
            .join(&id[..2])
            .join(format!("{id}.json"))
    };
    open_restore_intent(&root, "writing", [&ids[0], &ids[1], &ids[2]], "gone-too");
    let outcome = gc(&root, true, CLOCK);
    for id in &ids {
        assert!(
            file(id).exists(),
            "{id} was collected while the restore is open"
        );
    }
    drop(outcome);

    open_restore_intent(&root, "complete", [&ids[0], &ids[1], &ids[2]], "gone-too");
    gc(&root, true, CLOCK);
    for id in &ids {
        assert!(
            !file(id).exists(),
            "{id} should be garbage once the restore is complete"
        );
    }
}

fn checkpoint_store_test_record(root: &std::path::Path, nonce: i64) -> String {
    super::support::add_record(root, nonce)
}

/// R10, heads. A later pass's rescue head is never closed by the retention
/// bound while the restore is open.
#[test]
fn the_rescue_heads_of_later_passes_are_never_closed_while_the_restore_is_open() {
    let root = fixture();
    add_rescue_heads(&root, 10);
    let ids = [
        checkpoint_store_test_record(&root, 201),
        checkpoint_store_test_record(&root, 202),
        checkpoint_store_test_record(&root, 203),
    ];
    // `pre-main-00` is the oldest, the first the bound would close.
    open_restore_intent(&root, "writing", [&ids[0], &ids[1], &ids[2]], "pre-main-00");
    let outcome = gc(&root, true, CLOCK);
    let closed = names(&rescue_report(&outcome), "closed");
    assert!(!closed.contains(&"pre-main-00".to_string()), "{closed:?}");
    assert!(root.join("heads/pre-main-00.json").exists());
}

/// `ckpt load <rescue head>` that was interrupted: `--continue` refuses
/// (`restore/target-moved`) when the head it was loading is gone, so the
/// bound leaves that head alone until the restore is complete.
#[test]
fn the_head_an_open_load_is_moving_to_is_never_closed() {
    let root = fixture();
    add_rescue_heads(&root, 10);
    let ids = [
        checkpoint_store_test_record(&root, 301),
        checkpoint_store_test_record(&root, 302),
        checkpoint_store_test_record(&root, 303),
    ];
    let ids = [ids[0].as_str(), ids[1].as_str(), ids[2].as_str()];
    let oldest = "pre-main-00";
    open_restore_intent_of(oldest, &root, "writing", ids, "gone-too");
    let outcome = gc(&root, true, CLOCK);
    let closed = names(&rescue_report(&outcome), "closed");
    assert!(!closed.contains(&oldest.to_string()), "{closed:?}");
    assert!(root.join("heads/pre-main-00.json").exists());

    open_restore_intent_of(oldest, &root, "complete", ids, "gone-too");
    gc(&root, true, CLOCK);
    assert!(!root.join("heads/pre-main-00.json").exists());
}

#[test]
fn hard_linked_expired_rescue_head_keeps_outside_copy_intact() {
    let root = fixture();
    add_rescue_heads(&root, 9);
    let oldest = root.join("heads/pre-main-00.json");
    let original_bytes = std::fs::read(&oldest).unwrap();
    let outside = checkpoint_testdir::TestDir::adopt(root.with_extension("head-backup"));
    std::fs::create_dir_all(&outside).unwrap();
    let backup_head = outside.join("pre-main-00.json");
    std::fs::hard_link(&oldest, &backup_head).unwrap();

    let outcome = gc(&root, true, CLOCK);
    assert_eq!(
        names(&rescue_report(&outcome), "closed"),
        vec!["pre-main-00".to_string()]
    );
    assert!(!oldest.exists(), "expired rescue head removed from store");
    assert_eq!(
        std::fs::read(&backup_head).unwrap(),
        original_bytes,
        "hard-linked outside copy of closed rescue head must keep its bytes intact"
    );
}

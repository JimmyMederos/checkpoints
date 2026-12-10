//! GC receipt retention (newest 8 finished runs kept, older ones summarized
//! into the overflow ledger first) and the integer age clamp.

use std::path::Path;

use checkpoint_format::{parse_json, JsonObject, JsonValue};
use checkpoint_integrity::receipts::{
    explain_missing_object, StoreFs, GONE_OVERFLOWED, GONE_RETIRED, GONE_UNEXPLAINED,
    GONE_UNREADABLE,
};

use super::support::{fixture, gc};

const BASE: u64 = 4_102_444_800_000;
const LEDGER: &str = "gc/receipt-overflow.jsonl";

/// One consented run that sweeps exactly one fresh orphan blob; returns the
/// run id and the blob id it took. Clocks strictly increase so `finished_at`
/// orders the runs.
fn run_one(root: &Path, index: u64) -> (String, String) {
    let bytes = format!("orphan blob number {index}\n");
    let id = checkpoint_format::sha256_hex(bytes.as_bytes());
    let path = root.join("objects").join(&id[..2]).join(&id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    let outcome = gc(root, true, &(BASE + index * 10_000_000).to_string());
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    assert_eq!(
        sweep.get("swept_objects"),
        Some(&JsonValue::Int(1)),
        "run {index}"
    );
    (
        sweep
            .get("run")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string(),
        id,
    )
}

fn run_dirs(root: &Path) -> Vec<String> {
    let mut runs: Vec<String> = std::fs::read_dir(root.join("gc"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    runs.sort();
    runs
}

fn ledger(root: &Path) -> Vec<JsonObject> {
    std::fs::read_to_string(root.join(LEDGER))
        .unwrap()
        .lines()
        .map(|line| parse_json(line).unwrap().into_object().unwrap())
        .collect()
}

#[test]
fn recovery_repairs_swept_logs_even_without_removal_markers() {
    let root = fixture();
    let absent = "a".repeat(64);
    let taken = "b".repeat(64);
    let cases = [
        ("old-tail", b"{\"run\":".as_slice(), false),
        ("old-gap", b"\0\0\n", true),
        ("old-malformed", b"{\"run\":\n", true),
    ];
    let row = |run: &str, id: &str, present: bool| {
        format!(
            "{{\"record_type\":\"checkpoint-gc-swept\",\"run\":\"{run}\",\"kind\":\"blob\",\"id\":\"{id}\",\"bytes\":1,\"present\":{present},\"at\":\"2100-01-01T00:00:00Z\"}}\n"
        )
    };
    for (run, damage, interior) in cases {
        let dir = root.join("gc").join(run);
        std::fs::create_dir_all(&dir).unwrap();
        let decisions = [&absent, &taken].map(|id| {
            format!(
                "{{\"record_type\":\"checkpoint-gc-decision\",\"run\":\"{run}\",\"kind\":\"blob\",\"id\":\"{id}\",\"bytes\":1,\"verdict\":\"collectable\"}}\n"
            )
        });
        std::fs::write(dir.join("decisions.jsonl"), decisions.concat()).unwrap();
        let mut log = row(run, &absent, false).into_bytes();
        log.extend_from_slice(damage);
        if interior {
            log.extend_from_slice(row(run, &taken, true).as_bytes());
        }
        std::fs::write(dir.join("swept.jsonl"), log).unwrap();
    }

    gc(&root, true, &BASE.to_string());

    for (run, _, interior) in cases {
        let dir = root.join("gc").join(run);
        let mut expected = row(run, &absent, false);
        if interior {
            expected.push_str(&row(run, &taken, true));
        }
        assert!(dir.join("done.json").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("swept.jsonl")).unwrap(),
            expected,
            "{run}"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_newest_eight_finished_runs_stay_and_older_ones_are_ledgered_then_removed() {
    let root = fixture();
    let mut taken = Vec::new();
    for index in 0..10 {
        taken.push(run_one(&root, index));
    }
    let mut expected_kept: Vec<String> = taken[2..].iter().map(|(run, _)| run.clone()).collect();
    expected_kept.sort();
    assert_eq!(
        run_dirs(&root),
        expected_kept,
        "exactly the newest 8 remain"
    );

    let rows = ledger(&root);
    assert_eq!(rows.len(), 2);
    for (row, (run, blob)) in rows.iter().zip(&taken) {
        assert_eq!(
            row.keys().collect::<Vec<_>>(),
            vec![
                "record_type",
                "run",
                "reason",
                "limit",
                "finished_at",
                "swept_objects",
                "swept_bytes",
                "object_ids",
                "removed_at"
            ]
        );
        assert_eq!(
            row.get("record_type"),
            Some(&JsonValue::from("checkpoint-gc-receipt-overflow"))
        );
        assert_eq!(row.get("run"), Some(&JsonValue::from(run.as_str())));
        assert_eq!(
            row.get("reason"),
            Some(&JsonValue::from("receipt-retention-limit"))
        );
        assert_eq!(row.get("limit"), Some(&JsonValue::Int(8)));
        assert_eq!(row.get("swept_objects"), Some(&JsonValue::Int(1)));
        assert_eq!(row.get("swept_bytes"), Some(&JsonValue::Int(21)));
        let ids = row.get("object_ids").unwrap().as_array().unwrap();
        let id = ids[0].as_object().unwrap();
        assert_eq!(id.get("kind"), Some(&JsonValue::from("blob")));
        assert_eq!(id.get("id"), Some(&JsonValue::from(blob.as_str())));
        assert!(row.get("finished_at").and_then(JsonValue::as_str).is_some());
        assert!(row.get("removed_at").and_then(JsonValue::as_str).is_some());
    }

    // Verify's question: an object a pruned run took is explained by the
    // ledger; one from a kept run by its own receipts; an unknown one is
    // still an alarm.
    let fs = StoreFs::open(&root);
    let pruned = explain_missing_object(&fs, &root, "blob", &taken[0].1);
    assert_eq!(pruned.state, GONE_OVERFLOWED);
    assert_eq!(pruned.run.as_deref(), Some(taken[0].0.as_str()));
    let kept = explain_missing_object(&fs, &root, "blob", &taken[9].1);
    assert_eq!(kept.state, GONE_RETIRED);
    let unknown = explain_missing_object(&fs, &root, "blob", &"c".repeat(64));
    assert_eq!(unknown.state, GONE_UNEXPLAINED);

    // An unreadable ledger is the existing unreadable state, never a guess.
    let good = std::fs::read(root.join(LEDGER)).unwrap();
    let mut torn = b"{ not json\n".to_vec();
    torn.extend(&good);
    std::fs::write(root.join(LEDGER), torn).unwrap();
    let unreadable = explain_missing_object(&fs, &root, "blob", &"c".repeat(64));
    assert_eq!(unreadable.state, GONE_UNREADABLE);
    std::fs::write(root.join(LEDGER), good).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_pruning_run_reports_what_it_pruned_and_kept() {
    let root = fixture();
    let mut runs = Vec::new();
    for index in 0..9 {
        runs.push(run_one(&root, index).0);
    }
    // The ninth run already pruned run 0; a tenth prunes run 1.
    let outcome = gc(&root, true, &(BASE + 9 * 10_000_000).to_string());
    let retention = outcome
        .payload
        .get("sweep")
        .unwrap()
        .as_object()
        .unwrap()
        .get("receipt_retention")
        .unwrap()
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(retention.get("limit"), Some(&JsonValue::Int(8)));
    assert_eq!(retention.get("kept"), Some(&JsonValue::Int(8)));
    assert_eq!(
        retention.get("pruned").unwrap().as_array().unwrap().len(),
        1,
        "run 0 went with the ninth run; the tenth prunes run 1"
    );
    assert!(outcome
        .lines
        .iter()
        .any(|line| line.starts_with("Pruned 1 old GC receipt run(s), keeping the newest 8;")));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_full_overflow_ledger_keeps_the_old_run_and_reports_the_skip() {
    use std::io::Read;

    let root = fixture();
    let (oldest, _) = run_one(&root, 0);
    for index in 1..8 {
        run_one(&root, index);
    }
    let ledger_path = root.join(LEDGER);
    let limit = 64 * 1024 * 1024;
    // Blank space is readable as an empty ledger that has no append capacity.
    let mut file = std::fs::File::create(&ledger_path).unwrap();
    assert_eq!(
        std::io::copy(&mut std::io::repeat(b' ').take(limit), &mut file).unwrap(),
        limit
    );
    drop(file);

    let outcome = gc(&root, true, &(BASE + 8 * 10_000_000).to_string());
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    let retention = sweep.get("receipt_retention").unwrap().as_object().unwrap();
    assert!(retention
        .get("pruned")
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());
    let [skip] = retention.get("skipped").unwrap().as_array().unwrap() else {
        panic!("expected one overflow-budget skip: {retention:?}");
    };
    let skip = skip.as_object().unwrap();
    assert_eq!(
        skip.get("run").and_then(JsonValue::as_str),
        Some(oldest.as_str())
    );
    assert_eq!(
        skip.get("reason").and_then(JsonValue::as_str),
        Some("overflow-budget")
    );
    assert_eq!(std::fs::metadata(ledger_path).unwrap().len(), limit);
    assert!(root.join("gc").join(oldest).join("swept.jsonl").is_file());
    assert_eq!(run_dirs(&root).len(), 9);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn unfinished_and_unreadable_runs_are_never_removed() {
    let root = fixture();
    for index in 0..8 {
        run_one(&root, index);
    }
    // An unfinished run (no done marker): the next sweep closes it as
    // interrupted; it is never pruned out from under that recovery.
    let unfinished = root.join("gc/aaa-unfinished");
    std::fs::create_dir_all(&unfinished).unwrap();
    // A run whose done marker cannot be read: left exactly as it is.
    let garbage = root.join("gc/aab-garbage-done");
    std::fs::create_dir_all(&garbage).unwrap();
    std::fs::write(garbage.join("done.json"), b"{ torn").unwrap();
    std::fs::write(garbage.join("decisions.jsonl"), b"keep me\n").unwrap();

    let outcome = gc(&root, true, &(BASE + 8 * 10_000_000).to_string());
    let retention = outcome
        .payload
        .get("sweep")
        .unwrap()
        .as_object()
        .unwrap()
        .get("receipt_retention")
        .unwrap()
        .as_object()
        .unwrap()
        .clone();
    assert!(
        unfinished.join("done.json").is_file(),
        "closed, not removed"
    );
    assert_eq!(
        std::fs::read(garbage.join("decisions.jsonl")).unwrap(),
        b"keep me\n"
    );
    let skipped = retention.get("skipped").unwrap().as_array().unwrap();
    assert!(skipped.iter().any(|row| {
        row.as_object().unwrap().get("run") == Some(&JsonValue::from("aab-garbage-done"))
            && row.as_object().unwrap().get("reason")
                == Some(&JsonValue::from("unreadable-done-marker"))
    }));
    let ledgered: Vec<_> = ledger(&root)
        .iter()
        .map(|row| {
            row.get("run")
                .and_then(JsonValue::as_str)
                .unwrap()
                .to_string()
        })
        .collect();
    assert!(!ledgered.contains(&"aab-garbage-done".to_string()));
    assert!(!ledgered.contains(&"aaa-unfinished".to_string()));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_run_with_an_unexpected_entry_is_kept_and_not_ledgered() {
    let root = fixture();
    // A finished run so old it is the first overflow, holding a stranger.
    let old = root.join("gc/zz-old-run");
    std::fs::create_dir_all(old.join("weird")).unwrap();
    std::fs::write(
        old.join("done.json"),
        b"{\"finished_at\":\"2000-01-01T00:00:00.000Z\",\"record_type\":\"checkpoint-gc-run\",\"run\":\"zz-old-run\"}\n",
    )
    .unwrap();
    for index in 0..8 {
        run_one(&root, index);
    }
    assert!(old.join("weird").is_dir(), "kept whole");
    assert!(
        !root.join(LEDGER).exists(),
        "no ledger row for a run that was not removed"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn pruning_never_follows_a_symlinked_run_entry() {
    let root = fixture();
    let outside = root.with_extension("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), b"mine").unwrap();
    std::fs::write(
        outside.join("done.json"),
        b"{\"finished_at\":\"2000-01-01T00:00:00.000Z\",\"record_type\":\"checkpoint-gc-run\"}\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("gc")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("gc/zz-linked")).unwrap();
    for index in 0..9 {
        run_one(&root, index);
    }
    assert_eq!(std::fs::read(outside.join("keep.txt")).unwrap(), b"mine");
    assert!(outside.join("done.json").exists());
    assert!(root.join("gc/zz-linked").exists());
    std::fs::remove_dir_all(&outside).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

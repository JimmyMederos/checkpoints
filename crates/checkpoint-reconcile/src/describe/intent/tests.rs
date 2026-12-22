use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use checkpoint_format::JsonValue;
use checkpoint_fs::budget::{BudgetPolicy, ByteBudget};
use checkpoint_fs::PlatformRootedDir;

use super::{
    check_intent_size_with_limit, read_record_with_policy, record_intent, render_two_space,
    unreadable_intent_advice, AnnouncedTotals, Lineage, RestoreInspection, RestoreIntent,
    RestorePhase, RestoreTarget, RECORD_TYPE, RECORD_TYPE_V2, RESTORE_INTENT_FILE, VERB_LOAD,
};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-intent-unit-{tag}-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn encoded_len(intent: &RestoreIntent) -> usize {
    let rendered = intent.to_json().unwrap();
    render_two_space(&rendered, 0).len() + 1
}

fn sample_lineage(durability_unconfirmed: bool, durability_dirs: Option<Vec<String>>) -> Lineage {
    Lineage {
        target: RestoreTarget {
            verb: VERB_LOAD.to_string(),
            target_id: "1".repeat(64),
            target_head: Some("main".to_string()),
            target_ref: "main".to_string(),
            scope: None,
            resolved_scope: None,
        },
        rescue_id: Some("2".repeat(64)),
        later_rescues: Vec::new(),
        attempt: 1,
        durability_unconfirmed,
        durability_dirs,
        resolved_planned_paths: false,
        current_ignore: Default::default(),
    }
}

#[test]
fn a_load_scope_round_trips_and_legacy_missing_scope_means_whole_tree() {
    let mut lineage = sample_lineage(false, None);
    lineage.target.scope = Some(vec!["dir/file.txt".into()]);
    let encoded = lineage.to_json().unwrap();
    assert_eq!(Lineage::try_from(&encoded).unwrap(), lineage);

    let mut legacy = encoded.into_object().unwrap();
    legacy.remove("scope");
    let decoded = Lineage::try_from(&JsonValue::Object(legacy)).unwrap();
    assert_eq!(decoded.target.scope, None);
    assert_eq!(decoded.rescue_id, lineage.rescue_id);
}

fn sample_rescued(lineage: Option<Lineage>) -> RestoreIntent {
    RestoreIntent {
        phase: RestorePhase::Rescued,
        root: "/data/work".to_string(),
        root_id: "1:2".to_string(),
        rescue_ref: "pre-load-1206@deadbeef".to_string(),
        rescue_head: Some("pre-load-1206".to_string()),
        announced: AnnouncedTotals {
            count: 2,
            total_bytes: 128,
            overwrite_count: 1,
            overwrite_bytes: 64,
        },
        confirmed_unusual: false,
        unusual_reasons: Vec::new(),
        planned_deletes: vec!["old/file.txt".to_string()],
        planned_writes: vec!["new/file.txt".to_string()],
        plan_digest: Some("3".repeat(64)),
        started_at: "2026-01-01T00:00:00.000Z".to_string(),
        finished_at: None,
        lineage,
    }
}

/// Every later phase write (Rescued, Deleting, Writing, Writing+pending,
/// Complete) must stay at or below the largest form checked at preflight.
#[test]
fn preflight_bounds_every_later_phase_across_lineage_shapes() {
    let shapes = [
        ("no-lineage", None),
        ("linux-fresh", Some(sample_lineage(false, None))),
        (
            "linux-after-failed-barrier",
            Some(sample_lineage(true, None)),
        ),
        (
            "macos-empty-dirs",
            Some(sample_lineage(false, Some(Vec::new()))),
        ),
        (
            "macos-large-dirs",
            Some(sample_lineage(
                false,
                Some(vec![
                    "deep/nested/directory/path/one".to_string(),
                    "deep/nested/directory/path/two".to_string(),
                ]),
            )),
        ),
        (
            "macos-after-failed-barrier",
            Some(sample_lineage(
                true,
                Some(vec!["deep/nested/directory/path/one".to_string()]),
            )),
        ),
    ];

    for (label, lineage) in shapes {
        let rescued = sample_rescued(lineage);
        let rescued_len = encoded_len(&rescued);

        let mut deleting = rescued.clone();
        deleting.phase = RestorePhase::Deleting;

        let mut writing = rescued.clone();
        writing.phase = RestorePhase::Writing;

        let mut pending = writing.clone();
        if let Some(lineage) = pending.lineage.as_mut() {
            lineage.durability_unconfirmed = true;
        }

        let mut complete = rescued.clone();
        complete.phase = RestorePhase::Complete;
        complete.finished_at = Some(crate::execute::now_iso());
        if let Some(lineage) = complete.lineage.as_mut() {
            lineage.durability_unconfirmed = false;
            lineage.durability_dirs = None;
        }

        let phases = [
            ("rescued", &rescued),
            ("deleting", &deleting),
            ("writing", &writing),
            ("pending", &pending),
            ("complete", &complete),
        ];
        let max_actual = phases
            .iter()
            .map(|(_, intent)| encoded_len(intent))
            .max()
            .unwrap();

        // At limit == max_actual, preflight and every single phase write pass.
        check_intent_size_with_limit(&rescued, rescued_len, max_actual)
            .unwrap_or_else(|e| panic!("{label}: preflight failed at exact limit: {e}"));
        for (phase_name, intent) in phases {
            check_intent_size_with_limit(intent, encoded_len(intent), max_actual).unwrap_or_else(
                |e| panic!("{label}/{phase_name}: failed at exact limit {max_actual}: {e}"),
            );
        }

        // At limit == max_actual - 1, preflight refuses with the exact maximal byte count.
        let err = check_intent_size_with_limit(&rescued, rescued_len, max_actual - 1)
            .expect_err(&format!("{label}: expected refusal below {max_actual}"));
        assert_eq!(err.code, "restore/intent-too-large", "{label}: {err}");
        assert_eq!(
            err.detail.get("bytes"),
            Some(&JsonValue::Int(max_actual as i64)),
            "{label}: {err}"
        );
        assert_eq!(
            err.detail.get("limit"),
            Some(&JsonValue::Int((max_actual - 1) as i64)),
            "{label}: {err}"
        );
    }
}

fn pad_file_over_budget(path: &std::path::Path) {
    let limit = ByteBudget::RESTORE_INTENT.bytes;
    let current = std::fs::metadata(path).unwrap().len();
    assert!(current <= limit);
    let pad = (limit - current + 1) as usize;
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    let chunk = vec![b' '; 1024 * 1024];
    let mut remaining = pad;
    while remaining > 0 {
        let take = remaining.min(chunk.len());
        file.write_all(&chunk[..take]).unwrap();
        remaining -= take;
    }
    file.flush().unwrap();
    assert_eq!(std::fs::metadata(path).unwrap().len(), limit + 1);
}

/// An intent file larger than the 64 MiB default budget maps to Unreadable
/// (carrying the override hint and producing the move-aside advice) instead of
/// failing inspection, and raising the `restore-intent` role reads it cleanly.
#[test]
fn oversized_intent_maps_to_unreadable_and_reads_under_raised_policy() {
    let scratch = Scratch::new("oversized-read");
    let control = scratch.0.join("restore");
    std::fs::create_dir_all(&control).unwrap();
    let path = control.join(RESTORE_INTENT_FILE);

    let incomplete = sample_rescued(Some(sample_lineage(false, None)));
    record_intent(&control, &incomplete).unwrap();
    pad_file_over_budget(&path);

    let dir = PlatformRootedDir::open(&control).unwrap();
    match read_record_with_policy(&dir, RESTORE_INTENT_FILE, &BudgetPolicy::new()).unwrap() {
        RestoreInspection::Unreadable { reason } => {
            assert!(reason.contains("fs/budget-exceeded"), "{reason}");
            assert!(reason.contains("restore-intent"), "{reason}");
            assert!(
                reason.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
                "{reason}"
            );
            let advice = unreadable_intent_advice(&reason, &control);
            assert!(
                advice.recover.contains("move this record aside"),
                "{}",
                advice.recover
            );
            assert!(
                advice.recover.contains(RESTORE_INTENT_FILE),
                "{}",
                advice.recover
            );
            assert!(
                advice.recover.contains("ckpt heads") && advice.recover.contains("--all"),
                "{}",
                advice.recover
            );
        }
        other => panic!("expected Unreadable for oversized intent, got {other:?}"),
    }

    let raised = BudgetPolicy::new().with_override("restore-intent", 128 * 1024 * 1024);
    match read_record_with_policy(&dir, RESTORE_INTENT_FILE, &raised).unwrap() {
        RestoreInspection::Incomplete(loaded) => assert_eq!(*loaded, incomplete),
        other => panic!("expected Incomplete under raised policy, got {other:?}"),
    }

    // Same for a Complete record padded past 64 MiB.
    let mut complete = incomplete;
    complete.phase = RestorePhase::Complete;
    complete.finished_at = Some(crate::execute::now_iso());
    record_intent(&control, &complete).unwrap();
    pad_file_over_budget(&path);

    assert!(matches!(
        read_record_with_policy(&dir, RESTORE_INTENT_FILE, &BudgetPolicy::new()).unwrap(),
        RestoreInspection::Unreadable { .. }
    ));
    match read_record_with_policy(&dir, RESTORE_INTENT_FILE, &raised).unwrap() {
        RestoreInspection::Complete(loaded) => assert_eq!(*loaded, complete),
        other => panic!("expected Complete under raised policy, got {other:?}"),
    }
}

#[test]
fn resolved_scope_round_trips_and_rejects_mismatched_or_unscoped_values() {
    let mut lineage = sample_lineage(false, None);
    // Absent when None so ordinary intents stay byte-identical.
    let plain = sample_rescued(Some(lineage.clone())).to_json().unwrap();
    assert!(
        plain
            .as_object()
            .unwrap()
            .get("lineage")
            .unwrap()
            .as_object()
            .unwrap()
            .get("resolved_scope")
            .is_none(),
        "resolved_scope must be omitted when None"
    );

    // Widened spellings round-trip alongside the logical scope.
    lineage.target.scope = Some(vec!["Dir".to_string()]);
    lineage.target.resolved_scope = Some(vec!["Dir".to_string(), "dir".to_string()]);
    let intent = sample_rescued(Some(lineage));
    let json = intent.to_json().unwrap();
    let parsed = RestoreIntent::try_from(&json).unwrap();
    assert_eq!(parsed, intent);

    // Tampered resolved_scope that widens outside scope is rejected.
    let mut widened_obj = json.as_object().unwrap().clone();
    let mut widened_lin = widened_obj
        .get("lineage")
        .unwrap()
        .as_object()
        .unwrap()
        .clone();
    widened_lin.set(
        "resolved_scope",
        JsonValue::Array(vec![JsonValue::from("Dir"), JsonValue::from("other")]),
    );
    widened_obj.set("lineage", JsonValue::Object(widened_lin));
    assert!(RestoreIntent::try_from(&JsonValue::Object(widened_obj)).is_err());

    // resolved_scope without scope is rejected.
    let mut unscoped_obj = json.as_object().unwrap().clone();
    let mut unscoped_lin = unscoped_obj
        .get("lineage")
        .unwrap()
        .as_object()
        .unwrap()
        .clone();
    unscoped_lin.set("scope", JsonValue::Null);
    unscoped_obj.set("lineage", JsonValue::Object(unscoped_lin));
    assert!(RestoreIntent::try_from(&JsonValue::Object(unscoped_obj)).is_err());

    // resolved_scope on a take intent is rejected (take never legitimately mints one).
    let mut take_obj = json.as_object().unwrap().clone();
    let mut take_lin = take_obj
        .get("lineage")
        .unwrap()
        .as_object()
        .unwrap()
        .clone();
    take_lin.set("verb", JsonValue::from(crate::VERB_TAKE));
    take_obj.set("lineage", JsonValue::Object(take_lin));
    assert!(RestoreIntent::try_from(&JsonValue::Object(take_obj)).is_err());

    // resolved_planned_paths is omitted when false and round-trips when true.
    assert!(
        plain
            .as_object()
            .unwrap()
            .get("lineage")
            .unwrap()
            .as_object()
            .unwrap()
            .get("resolved_planned_paths")
            .is_none(),
        "resolved_planned_paths must be omitted when false"
    );
    let mut exact_lineage = sample_lineage(false, None);
    exact_lineage.resolved_planned_paths = true;
    let exact_intent = sample_rescued(Some(exact_lineage));
    let exact_json = exact_intent.to_json().unwrap();
    assert_eq!(RestoreIntent::try_from(&exact_json).unwrap(), exact_intent);
}

/// An open record with `current_ignore` has a type that older versions refuse;
/// without it, and once completed, it has the one they read.
#[test]
fn a_record_older_versions_must_not_resume_has_another_type() {
    let with = |patterns: &[&str], phase: RestorePhase| {
        let mut lineage = sample_lineage(false, None);
        lineage.current_ignore = patterns.iter().map(|p| p.to_string()).collect();
        let mut intent = sample_rescued(Some(lineage));
        intent.phase = phase;
        intent.finished_at =
            (phase == RestorePhase::Complete).then(|| "2026-01-01T00:00:00Z".to_string());
        intent
    };
    for phase in [
        RestorePhase::Rescued,
        RestorePhase::Deleting,
        RestorePhase::Writing,
        RestorePhase::Complete,
    ] {
        for patterns in [&[][..], &[".env", "/target"]] {
            let intent = with(patterns, phase);
            let json = intent.to_json().unwrap();
            let open = phase != RestorePhase::Complete && !patterns.is_empty();
            let object = json.as_object().unwrap();
            assert_eq!(
                object.get("record_type").and_then(JsonValue::as_str),
                Some(if open { RECORD_TYPE_V2 } else { RECORD_TYPE }),
                "{phase:?} {patterns:?}"
            );
            let lineage = object.get("lineage").unwrap().as_object().unwrap();
            assert_eq!(lineage.contains_key("current_ignore"), open);
            let read = RestoreIntent::try_from(&json).unwrap();
            assert_eq!(read, with(if open { patterns } else { &[] }, phase));
        }
    }
}

/// A type this version does not know, or one that does not fit what the
/// record holds, is unreadable and blocks: never "no restore".
#[test]
fn an_unknown_or_unfitting_record_type_is_unreadable() {
    let scratch = Scratch::new("record-type");
    let mut lineage = sample_lineage(false, None);
    lineage.current_ignore = vec![".env".to_string()];
    let v2 = sample_rescued(Some(lineage)).to_json().unwrap();
    let v1 = sample_rescued(Some(sample_lineage(false, None)));
    let v1 = v1.to_json().unwrap();
    for (record, record_type) in [
        (&v1, "checkpoint-restore-intent-v3"),
        (&v2, "checkpoint-restore-intent-v3"),
        (&v2, RECORD_TYPE),
        (&v1, RECORD_TYPE_V2),
    ] {
        let mut object = record.clone().into_object().unwrap();
        object.set("record_type", JsonValue::from(record_type));
        let text = render_two_space(&JsonValue::Object(object), 0);
        std::fs::write(scratch.0.join(RESTORE_INTENT_FILE), text).unwrap();
        let found = super::inspect_intent(&scratch.0).unwrap();
        assert!(found.blocks_fresh_restore());
        let RestoreInspection::Unreadable { reason } = found else {
            panic!("{record_type}: {found:?}");
        };
        assert!(reason.contains("record_type"), "{reason}");
    }
}

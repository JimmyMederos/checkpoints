//! A restore that supersedes an interrupted one (`--continue`, `--abort`) at
//! the executor: it is a FRESH run standing behind the exact record it was
//! given, and the record's origin (target, original rescue) survives every
//! pass. docs/HAZARDS.md R1, R3, R4, R9.

use std::path::Path;

use checkpoint_format::CheckpointError;
use checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_restore::describe::{
    inspect_intent, record_intent, Lineage, RestoreInspection, RestoreIntent, RestorePhase,
    RestoreTarget,
};
use checkpoint_restore::execute::{
    confirm_plan, execute_restore_with, ExecuteArgs, RestoreContext, RestorePlan,
};
use checkpoint_restore::rescue::{RescueRef, RescueSink};

use super::support::{authority, TempRoot};

struct Sink;
impl RescueSink for Sink {
    fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
        Ok(RescueRef {
            ref_: "pass-two@beef".into(),
            head: Some("pass-two".into()),
            id: Some("2".repeat(64)),
            digests: Some(checkpoint_restore::rescue::RescueDigests::scan(root)?),
        })
    }
}

fn plan() -> RestorePlan {
    RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    }
}

fn lineage() -> Lineage {
    Lineage {
        target: RestoreTarget {
            verb: "load".into(),
            target_id: "1".repeat(64),
            target_head: Some("main".into()),
            target_ref: "main".into(),
            scope: None,
        },
        rescue_id: Some("0".repeat(64)),
        later_rescues: vec![],
        attempt: 1,
    }
}

fn interrupted(t: &TempRoot, lineage: Option<Lineage>) -> RestoreIntent {
    RestoreIntent {
        phase: RestorePhase::Writing,
        root: t.0.to_string_lossy().to_string(),
        root_id: authority(&t.0).identity_summary(),
        rescue_ref: "original@aaaa".into(),
        rescue_head: Some("original".into()),
        announced: Default::default(),
        confirmed_unusual: false,
        unusual_reasons: vec![],
        planned_deletes: vec![],
        planned_writes: vec![],
        plan_digest: Some("not the plan we are about to run".into()),
        started_at: "t0".into(),
        finished_at: None,
        lineage,
    }
}

fn exec(
    t: &TempRoot,
    control: &Path,
    ctx: &RestoreContext,
    consent: bool,
    dry_run: bool,
    resume: bool,
) -> Result<checkpoint_restore::execute::ExecuteOutcome, CheckpointError> {
    let auth = authority(&t.0);
    let plan = plan();
    let token = confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    execute_restore_with::<Sink>(
        &auth,
        &plan,
        &ExecuteArgs {
            control_dir: control.to_path_buf(),
            resume,
            dry_run,
        },
        consent.then_some(&token),
        Some(&Sink),
        None,
        None,
        DEFAULT_DELETE_THRESHOLDS,
        ctx,
    )
}

fn setup(tag: &str, lineage: Option<Lineage>) -> (TempRoot, std::path::PathBuf, RestoreIntent) {
    let t = TempRoot::new(tag);
    std::fs::write(t.0.join("f.txt"), b"data").unwrap();
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let prior = interrupted(&t, lineage);
    record_intent(&control, &prior).unwrap();
    (t, control, prior)
}

/// The intent record round-trips its lineage, and a lineage that is damaged
/// makes the whole record unreadable (it is never read as "no lineage").
#[test]
fn the_lineage_round_trips_and_a_damaged_one_makes_the_record_unreadable() {
    let (t, control, prior) = setup("lineage-roundtrip", Some(lineage()));
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(read) => assert_eq!(*read, prior),
        other => panic!("{other:?}"),
    }
    let file = control.join("restore-intent.json");
    let good = std::fs::read_to_string(&file).unwrap();
    for (from, to) in [
        ("\"verb\": \"load\"", "\"verb\": \"bogus\""),
        ("\"attempt\": 1", "\"attempt\": 0"),
        ("\"scope\": null", "\"scope\": [\"a.txt\"]"),
        ("\"target_id\"", "\"target_idx\""),
    ] {
        assert!(good.contains(from), "{from}");
        std::fs::write(&file, good.replace(from, to)).unwrap();
        assert!(
            matches!(
                inspect_intent(&control).unwrap(),
                RestoreInspection::Unreadable { .. }
            ),
            "{to} must make the record unreadable"
        );
    }
    drop(t);
}

#[test]
fn superseding_the_exact_record_is_a_fresh_run_that_keeps_the_origin() {
    let (t, control, prior) = setup("supersede-ok", Some(lineage()));
    let ctx = RestoreContext {
        target: None,
        supersede: Some(prior.clone()),
    };

    // Not a consent bypass.
    let err = exec(&t, &control, &ctx, false, false, false).unwrap_err();
    assert_eq!(err.code, "restore/no-confirmation");
    assert!(t.0.join("f.txt").exists());

    // The rehearsal stands behind the same record, and changes nothing.
    exec(&t, &control, &ctx, false, true, false).unwrap();
    assert!(t.0.join("f.txt").exists());

    let outcome = exec(&t, &control, &ctx, true, false, false).unwrap();
    assert!(!outcome.resumed, "a supersede is not a resume");
    assert_eq!(outcome.rescue_ref.as_deref(), Some("pass-two@beef"));
    assert!(!t.0.join("f.txt").exists());
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Complete(done) => {
            // The ORIGINAL rescue is what the record still names.
            assert_eq!(done.rescue_ref, "original@aaaa");
            assert_eq!(done.rescue_head.as_deref(), Some("original"));
            let l = done.lineage.unwrap();
            assert_eq!(l.attempt, 2);
            assert_eq!(l.rescue_id, Some("0".repeat(64)));
            assert_eq!(l.later_rescues.len(), 1);
            assert_eq!(l.later_rescues[0].rescue_ref, "pass-two@beef");
            assert_eq!(l.later_rescues[0].rescue_id, Some("2".repeat(64)));
            assert_eq!(l.target.target_id, "1".repeat(64));
            // The plan digest is this run's own, not the old record's.
            assert_ne!(
                done.plan_digest.as_deref(),
                Some("not the plan we are about to run")
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_record_other_than_the_one_given_is_refused_and_nothing_changes() {
    let (t, control, prior) = setup("supersede-changed", Some(lineage()));
    let mut other = prior.clone();
    other.started_at = "t1".into();
    for (ctx, label) in [
        (
            RestoreContext {
                target: None,
                supersede: Some(other),
            },
            "a record that differs",
        ),
        (
            RestoreContext {
                target: None,
                supersede: Some(prior.clone()),
            },
            "the record gone",
        ),
    ] {
        if label == "the record gone" {
            std::fs::remove_file(control.join("restore-intent.json")).unwrap();
        }
        for dry_run in [true, false] {
            let err = exec(&t, &control, &ctx, true, dry_run, false).unwrap_err();
            assert_eq!(err.code, "restore/record-changed", "{label} dry={dry_run}");
            assert!(t.0.join("f.txt").exists(), "{label}");
        }
    }
}

#[test]
fn a_supersede_cannot_also_resume_and_needs_a_lineage() {
    let (t, control, prior) = setup("supersede-misuse", Some(lineage()));
    let ctx = RestoreContext {
        target: None,
        supersede: Some(prior),
    };
    let err = exec(&t, &control, &ctx, true, false, true).unwrap_err();
    assert_eq!(err.code, "restore/supersede-with-resume");
    assert!(t.0.join("f.txt").exists());

    let (t, control, prior) = setup("supersede-no-lineage", None);
    let ctx = RestoreContext {
        target: None,
        supersede: Some(prior),
    };
    let err = exec(&t, &control, &ctx, true, false, false).unwrap_err();
    assert_eq!(err.code, "restore/no-lineage");
    assert!(t.0.join("f.txt").exists(), "nothing was deleted");
}

/// Without a context, an interrupted record still refuses, dry run included.
#[test]
fn an_ordinary_run_is_still_refused_by_the_record() {
    let (t, control, _prior) = setup("supersede-none", Some(lineage()));
    for dry_run in [true, false] {
        let err = exec(
            &t,
            &control,
            &RestoreContext::default(),
            true,
            dry_run,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, "restore/incomplete-restore-present");
    }
    assert!(t.0.join("f.txt").exists());
}

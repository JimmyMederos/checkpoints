//! Kill + recovery proof for Phase 4b (`restore:abort-dir-removed`): a
//! whole-tree `--abort` removes blocking subdirectories deepest-first between
//! `delete_pass` and `write_pass`.

use std::path::Path;

use checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_reconcile::describe::{
    inspect_intent, record_intent, AnnouncedTotals, Lineage, RestoreInspection, RestoreIntent,
    RestorePhase, RestoreTarget, VERB_RESTORE_FILES,
};
use checkpoint_reconcile::execute::{
    confirm_plan_abort, execute_restore_abort, RestoreContext, RestorePlan,
};

use super::common::FixtureControl;
use super::{
    authority, blob_store, proven, put_blob, spawn, written_as_planned, written_entry, FakeRescue,
    TempRoot, RECOVERY_RESCUE_REF, RESCUE_REF, WRITTEN_BODY,
};

/// The rescue taken by a second abort recovery pass after a mid-abort kill.
const SECOND_RECOVERY_RESCUE_REF: &str = "restore-rescue@cafebabe";

pub(super) fn seam_abort_dir_removed_stops_between_blocking_rmdirs() -> Result<(), String> {
    // Whole-tree `--abort` Phase 4b: an interrupted restore created `a/sub/c.txt`
    // and `a/b.txt` where the original tree held regular file `a`. Killing at
    // `restore:abort-dir-removed` stops right after removing `a/sub` while `a`
    // still stands empty and the intent remains incomplete; the follow-up abort
    // removes `a`, writes original file `a` back, and completes.
    let t = TempRoot::new("abortdir");
    std::fs::create_dir_all(t.0.join("a/sub")).unwrap();
    std::fs::write(t.0.join("a/sub/c.txt"), b"written-c").unwrap();
    std::fs::write(t.0.join("a/b.txt"), b"written-b").unwrap();
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    put_blob(&blob_store(&t.0), WRITTEN_BODY);

    let auth = authority(&t.0);
    let prior = RestoreIntent {
        phase: RestorePhase::Writing,
        root: auth.root_real().to_string_lossy().into_owned(),
        root_id: auth.identity_summary(),
        rescue_ref: RESCUE_REF.to_string(),
        rescue_head: Some("restore-rescue".to_string()),
        announced: AnnouncedTotals::default(),
        confirmed_unusual: true,
        unusual_reasons: vec![],
        planned_deletes: vec!["a".to_string()],
        planned_writes: vec!["a/b.txt".to_string(), "a/sub/c.txt".to_string()],
        plan_digest: None,
        started_at: "2026-01-01T00:00:00.000Z".to_string(),
        finished_at: None,
        lineage: Some(Lineage {
            target: RestoreTarget {
                verb: VERB_RESTORE_FILES.to_string(),
                target_id: "1".repeat(64),
                target_head: None,
                target_ref: "main".to_string(),
                scope: None,
                resolved_scope: None,
            },
            rescue_id: None,
            later_rescues: vec![],
            attempt: 1,
            durability_unconfirmed: false,
            durability_dirs: None,
            resolved_planned_paths: false,
            current_ignore: Default::default(),
        }),
    };
    record_intent(&control, &prior).unwrap();

    assert_eq!(
        spawn(
            "--restore-crash-probe-abort-dir",
            &t.0,
            &control,
            Some("restore:abort-dir-removed"),
        ),
        -1
    );
    if t.0.join("a/sub").exists() {
        return Err("inner blocking dir a/sub should be removed before the kill".into());
    }
    if !t.0.join("a").is_dir() {
        return Err("outer blocking dir a must survive the kill".into());
    }
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            if intent.phase.as_str() != "deleting" {
                return Err(format!(
                    "expected deleting phase during Phase 4b, got {}",
                    intent.phase.as_str()
                ));
            }
        }
        other => return Err(format!("expected incomplete intent, got {other:?}")),
    }

    assert_eq!(
        spawn("--restore-recover-probe-abort-dir", &t.0, &control, None),
        0
    );
    written_as_planned(&t.0, "a")?;
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Complete(intent) => {
            if intent.rescue_ref != RESCUE_REF {
                return Err(format!("original rescue ref lost: {}", intent.rescue_ref));
            }
            let later: Vec<String> = intent
                .lineage
                .map(|l| l.later_rescues.into_iter().map(|r| r.rescue_ref).collect())
                .unwrap_or_default();
            if later != [RECOVERY_RESCUE_REF, SECOND_RECOVERY_RESCUE_REF] {
                return Err(format!("unexpected later_rescues: {later:?}"));
            }
        }
        other => {
            return Err(format!(
                "expected complete intent after abort, got {other:?}"
            ))
        }
    }
    proven()
        .lock()
        .unwrap()
        .push("restore:abort-dir-removed".to_string());
    Ok(())
}

pub(super) fn run_abort_dir_executor(root: &Path, control: &Path, second_pass: bool) {
    let auth = authority(root);
    let delete_paths = if second_pass {
        vec![]
    } else {
        vec!["a/b.txt".to_string(), "a/sub/c.txt".to_string()]
    };
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths,
        entries: vec![written_entry(root, "a")],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let prior = match inspect_intent(control).unwrap() {
        RestoreInspection::Incomplete(prior) => *prior,
        other => {
            eprintln!("FAILED: abort-dir probe found no interrupted record: {other:?}");
            std::process::exit(5);
        }
    };
    let ctx = RestoreContext {
        target: None,
        supersede: Some(prior),
    };
    let token =
        confirm_plan_abort(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true, &ctx).unwrap();
    let access = FixtureControl::new(control);
    let args = access.args(false);
    let sink = FakeRescue {
        ref_: if second_pass {
            SECOND_RECOVERY_RESCUE_REF
        } else {
            RECOVERY_RESCUE_REF
        },
        nothing_to_rescue: false,
    };
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(blob_store(root)));
    if let Err(e) = execute_restore_abort::<FakeRescue>(
        &auth,
        &plan,
        &args,
        Some(&token),
        Some(&sink),
        Some(&blobs),
        None,
        DEFAULT_DELETE_THRESHOLDS,
        &ctx,
    ) {
        eprintln!("child abort executor refused: {} ({})", e.code, e.message);
        std::process::exit(4);
    }
}

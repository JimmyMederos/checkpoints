use std::path::{Path, PathBuf};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_reconcile::announce::Announcement;
use checkpoint_reconcile::describe::{
    inspect_intent, record_intent, RestoreInspection, RestoreIntent, RestorePhase,
};
use checkpoint_reconcile::execute::{confirm_plan, execute_restore, RestorePlan};

use super::support::{authority, FakeRescue, FixtureControl, TempRoot};

#[test]
fn root_override_renders_in_dry_run_and_real_run_lines() {
    // OUTCOME-LEVEL PROOF: the confirmed different-root
    // fact is VISIBLE in both the dry run and the destructive run.
    let t = TempRoot::new("override");
    std::fs::write(t.0.join("f.txt"), b"x").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        delete_paths: vec!["f.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        root_override: Some(checkpoint_reconcile::execute::RootOverrideEvidence {
            expected_root_id: "captured-root-identity-1234".into(),
            actual_root_id: "live-root-identity-5678".into(),
        }),
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    // Dry run renders it.
    let dry = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(true),
        None,
        Some(&FakeRescue {
            panic_if_called: true,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    let diff_root = dry
        .lines
        .iter()
        .find(|l| l.contains("!! DIFFERENT ROOT"))
        .expect("dry run must render DIFFERENT ROOT");
    // The renderer shows 12-char identity prefixes.
    assert!(diff_root.contains(&"captured-root-identity-1234"[..12]));
    assert!(diff_root.contains(&"live-root-identity-5678"[..12]));

    // Real run renders it too (before any consent refusal we confirm).
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let outcome = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue {
            panic_if_called: false,
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    assert!(outcome
        .lines
        .iter()
        .any(|l| l.contains("!! DIFFERENT ROOT")));
}

#[test]
fn cannot_tell_error_detail_changes_the_consequence_receipt() {
    // DIRECT PROJECTION TEST: two cannot-tell deletes with identical
    // path/code/message but DIFFERENT canonical detail must produce
    // different consequence digests — and a receipt minted for one must
    // stale when only the detail changes.
    use checkpoint_format::{error::refusal, JsonObject, JsonValue};
    let err_a = refusal(
        "fs/type-mismatch",
        "ancestor is a symlink",
        JsonObject::from([("path", JsonValue::from("swap/deep.txt"))]),
    );
    let err_b = refusal(
        "fs/type-mismatch",
        "ancestor is a symlink",
        JsonObject::from([("path", JsonValue::from("swap/OTHER.txt"))]),
    );
    let mk = |e: &checkpoint_format::CheckpointError| {
        let mut a = Announcement {
            root: "/w".into(),
            ..Announcement::default()
        };
        a.cannot_tell_deletes
            .push(("swap/deep.txt".into(), e.clone()));
        let assessment = checkpoint_reconcile::announce::assess_delete_set(
            &a,
            None,
            checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        );
        RestorePlan::consequence_digest(&a, &assessment).unwrap()
    };
    assert_ne!(
        mk(&err_a),
        mk(&err_b),
        "detail must participate in the receipt"
    );
}

#[test]
fn out_of_range_announced_total_refuses_with_typed_code() {
    // PUBLIC RESULT PIN: the numeric refusal code
    // survives record_intent — it is NOT flattened into an opaque error.
    let dir = std::env::temp_dir().join(format!("ckpt-oob-intent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _cleanup = checkpoint_testdir::TestDir::adopt(dir.clone());
    let auth_root = dir.join("root");
    std::fs::create_dir_all(&auth_root).unwrap();
    let auth = authority(&auth_root);
    let intent = RestoreIntent {
        phase: RestorePhase::Rescued,
        root: auth_root.to_string_lossy().to_string(),
        root_id: auth.identity_summary(),
        rescue_ref: "r".into(),
        rescue_head: None,
        announced: checkpoint_reconcile::describe::AnnouncedTotals {
            count: 0,
            total_bytes: u64::MAX, // <- wraps i64 if cast unchecked
            overwrite_count: 0,
            overwrite_bytes: 0,
        },
        confirmed_unusual: false,
        unusual_reasons: vec![],
        planned_deletes: vec![],
        planned_writes: vec![],
        plan_digest: None,
        started_at: "t".into(),
        finished_at: None,
        lineage: None,
    };
    let err = record_intent(&dir, &intent).unwrap_err();
    assert_eq!(err.code, "restore/consequence-out-of-range");
    assert!(!dir.join("restore-intent.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn canonical_announcement_serialization_is_mutation_complete() {
    // FIELD-ENUMERATION EVIDENCE: mutating ANY
    // typed field of the announcement changes the canonical JSON. A
    // second projection that drops a field would show up here as an
    // unchanged digest.
    use checkpoint_reconcile::announce::{
        Announcement, BlockedWrite, DeleteRow, ModeChange, OverwriteRow, RefusalKind, RefusedWrite,
        RootOverride,
    };
    let err = || {
        checkpoint_format::error::refusal(
            "restore/probe",
            "probe message",
            JsonObject::from([("k", JsonValue::from("v"))]),
        )
    };
    // Variant builders for the discriminator subfield mutants.
    let refusal_with = |code: &'static str| {
        checkpoint_format::error::refusal(
            code,
            "probe message",
            JsonObject::from([("k", JsonValue::from("v"))]),
        )
    };
    let refusal_with_msg = |msg: &str| {
        checkpoint_format::error::refusal(
            "restore/probe",
            msg,
            JsonObject::from([("k", JsonValue::from("v"))]),
        )
    };
    let base = || Announcement {
        root: "/r".into(),
        deletes: vec![DeleteRow {
            resolved: PathBuf::from("/r/d"),
            path: "d".into(),
            size: 5,
            is_link: false,
        }],
        overwrites: vec![OverwriteRow {
            path: "o".into(),
            bytes_at_risk: 7,
            new_size: Some(9),
            is_link: false,
        }],
        creates: vec!["c".into()],
        relinks: vec!["l".into()],
        verified_count: 1,
        mode_changes: vec![ModeChange {
            path: "m".into(),
            from: 0o644,
            to: 0o755,
        }],
        emptied_dirs: vec!["e".into()],
        kept_dirs: vec![("k".into(), 2)],
        gone_deletes: vec!["g".into()],
        escaped_deletes: vec![("x".into(), PathBuf::from("/esc"))],
        boundary_escaped_deletes: vec![("b".into(), ".git".into(), PathBuf::from("/bg"))],
        directory_collisions: vec!["dc".into()],
        cannot_tell_deletes: vec![("u".into(), err())],
        orphan_staging: vec!["tmp/ours".into()],
        protected_by_boundary: vec![("p".into(), ".git".into())],
        inert_by_boundary: vec![("i".into(), "floor".into())],
        blocked_writes: vec![BlockedWrite {
            path: "bw".into(),
            resolved: PathBuf::from("/bw"),
        }],
        write_refused: vec![RefusedWrite {
            path: "wr".into(),
            kind: RefusalKind::OutsideRoot(PathBuf::from("/out")),
        }],
        root_override: Some(RootOverride {
            expected_root_id: "e1".into(),
            actual_root_id: "a1".into(),
        }),
        left_by_current_ignore: 1,
        replaces_ignored: vec![("o".into(), "o*".into())],
    };
    let json_of = |a: &Announcement| {
        checkpoint_format::stringify_json(
            &checkpoint_reconcile::consequence_json::announcement_json(a).unwrap(),
        )
        .unwrap()
    };
    let baseline = json_of(&base());
    let mut mutated = base();
    mutated.root = "/OTHER".into();
    assert_ne!(baseline, json_of(&mutated), "root");
    for case in [
        ("delete path", {
            let mut m = base();
            m.deletes[0].path = "d2".into();
            m
        }),
        ("delete resolved", {
            let mut m = base();
            m.deletes[0].resolved = PathBuf::from("/r/d2");
            m
        }),
        ("delete size", {
            let mut m = base();
            m.deletes[0].size = 6;
            m
        }),
        ("delete is_link", {
            let mut m = base();
            m.deletes[0].is_link = true;
            m
        }),
        ("overwrite path", {
            let mut m = base();
            m.overwrites[0].path = "o2".into();
            m
        }),
        ("overwrite new_size", {
            let mut m = base();
            m.overwrites[0].new_size = Some(11);
            m
        }),
        ("overwrite new_size null", {
            let mut m = base();
            m.overwrites[0].new_size = None;
            m
        }),
        ("overwrite is_link", {
            let mut m = base();
            m.overwrites[0].is_link = true;
            m
        }),
        ("overwrites", {
            let mut m = base();
            m.overwrites[0].bytes_at_risk = 8;
            m
        }),
        ("creates", {
            let mut m = base();
            m.creates.push("c2".into());
            m
        }),
        ("relinks", {
            let mut m = base();
            m.relinks.clear();
            m
        }),
        ("verified_count", {
            let mut m = base();
            m.verified_count = 2;
            m
        }),
        ("left_by_current_ignore", {
            let mut m = base();
            m.left_by_current_ignore = 2;
            m
        }),
        ("replaces_ignored", {
            let mut m = base();
            m.replaces_ignored[0].1 = "*".into();
            m
        }),
        ("mode_changes", {
            let mut m = base();
            m.mode_changes[0].from = 0o600;
            m
        }),
        ("emptied_dirs", {
            let mut m = base();
            m.emptied_dirs.push("e2".into());
            m
        }),
        ("kept_dirs", {
            let mut m = base();
            m.kept_dirs[0].1 = 3;
            m
        }),
        ("gone_deletes", {
            let mut m = base();
            m.gone_deletes.push("g2".into());
            m
        }),
        ("escaped_deletes", {
            let mut m = base();
            m.escaped_deletes[0].1 = PathBuf::from("/esc2");
            m
        }),
        ("boundary_escaped path", {
            let mut m = base();
            m.boundary_escaped_deletes[0].0 = "b2".into();
            m
        }),
        ("boundary_escaped boundary", {
            let mut m = base();
            m.boundary_escaped_deletes[0].1 = "store".into();
            m
        }),
        ("boundary_escaped resolved", {
            let mut m = base();
            m.boundary_escaped_deletes[0].2 = PathBuf::from("/bg2");
            m
        }),
        ("directory_collisions", {
            let mut m = base();
            m.directory_collisions.push("dc2".into());
            m
        }),
        ("cannot_tell_code", {
            let mut m = base();
            m.cannot_tell_deletes[0].1.code = "restore/other";
            m
        }),
        ("cannot_tell_message", {
            let mut m = base();
            m.cannot_tell_deletes[0].1.message = "DIFFERENT".into();
            m
        }),
        ("cannot_tell_detail", {
            let mut m = base();
            m.cannot_tell_deletes[0]
                .1
                .detail
                .set("k", JsonValue::from("v2"));
            m
        }),
        ("orphan_staging", {
            let mut m = base();
            m.orphan_staging.push("tmp/more".into());
            m
        }),
        ("protected_by_boundary", {
            let mut m = base();
            m.protected_by_boundary[0].1 = "floor".into();
            m
        }),
        ("inert_by_boundary", {
            let mut m = base();
            m.inert_by_boundary[0].0 = "i2".into();
            m
        }),
        ("blocked_writes", {
            let mut m = base();
            m.blocked_writes[0].resolved = PathBuf::from("/bw2");
            m
        }),
        ("write_refused", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::StructuralRefusal(err());
            m
        }),
        // EVERY DISCRIMINATOR SUBFIELD, independently (round-5 review):
        ("refusal row path", {
            let mut m = base();
            m.write_refused[0].path = "wr2".into();
            m
        }),
        ("outside-root resolved", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::OutsideRoot(PathBuf::from("/out2"));
            m
        }),
        ("boundary name", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::Boundary {
                boundary: "store".into(),
                resolved: PathBuf::from("/bg"),
            };
            m
        }),
        ("boundary resolved", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::Boundary {
                boundary: ".git".into(),
                resolved: PathBuf::from("/bg2"),
            };
            m
        }),
        ("structural error code", {
            let mut m = base();
            m.write_refused[0].kind =
                RefusalKind::StructuralRefusal(refusal_with("restore/other-code"));
            m
        }),
        ("structural error message", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::StructuralRefusal(refusal_with_msg("DIFFERENT"));
            m
        }),
        ("structural error detail", {
            let mut m = base();
            let mut e = err();
            e.detail.set("k", JsonValue::from("v2"));
            m.write_refused[0].kind = RefusalKind::StructuralRefusal(e);
            m
        }),
        ("content-unmeasurable error code", {
            let mut m = base();
            m.write_refused[0].kind =
                RefusalKind::ContentUnmeasurableButWritable(refusal_with("restore/cu-code"));
            m
        }),
        ("write_refused_error_message", {
            let mut m = base();
            m.write_refused[0].kind = RefusalKind::ContentUnmeasurableButWritable({
                let e = err();
                checkpoint_format::error::refusal(
                    e.code,
                    format!("{}!", e.message),
                    e.detail.clone(),
                )
            });
            m
        }),
        ("root_override", {
            let mut m = base();
            m.root_override = None;
            m
        }),
    ] {
        assert_ne!(
            baseline,
            json_of(&case.1),
            "field {} must mutate the canonical JSON",
            case.0
        );
    }
}

#[test]
fn assessment_serialization_matches_frozen_never_captured_semantics() {
    // never_captured is
    // the delete targets ABSENT from the captured set — never the whole
    // set, and [] whenever there are no delete targets even when the set
    // could not be read.
    use checkpoint_reconcile::announce::{
        assess_delete_set, Announcement, CapturedPaths, DeleteRow, DeleteThresholds,
    };
    let thresholds = DeleteThresholds {
        max_deletes: 100,
        max_bytes: 50 * 1024 * 1024,
    };
    let row = |path: &str| DeleteRow {
        path: path.into(),
        resolved: PathBuf::from(format!("/r/{path}")),
        size: 1,
        is_link: false,
    };
    let announcement = |paths: &[&str]| Announcement {
        root: String::new(),
        deletes: paths.iter().map(|p| row(p)).collect(),
        ..Announcement::default()
    };
    let enumerated =
        |paths: &[&str]| CapturedPaths::Enumerated(paths.iter().map(|p| p.to_string()).collect());
    let js = |a: &Announcement, c: Option<&CapturedPaths>| {
        let assessed = assess_delete_set(a, c, thresholds);
        checkpoint_reconcile::consequence_json::assessment_json(&assessed).unwrap()
    };
    let never = |v: &JsonValue| -> Vec<String> {
        match v.as_object().and_then(|o| o.get("never_captured")) {
            Some(JsonValue::Array(rows)) => rows
                .iter()
                .filter_map(|r| r.as_str().map(str::to_string))
                .collect(),
            _ => panic!("never_captured must be an array here"),
        }
    };

    // captured "d", deleting "d" -> []  (the case my old test pinned WRONG)
    let out = js(&announcement(&["d"]), Some(&enumerated(&["d"])));
    assert_eq!(never(&out), Vec::<String>::new());
    // deleting "d", captured only "other" -> ["d"]
    let out = js(&announcement(&["d"]), Some(&enumerated(&["other"])));
    assert_eq!(never(&out), vec!["d".to_string()]);
    // deleting two, neither captured -> both named
    let out = js(&announcement(&["a", "b"]), Some(&enumerated(&[])));
    assert_eq!(never(&out), vec!["a".to_string(), "b".to_string()]);
    // EMPTY DELETE SET + cannot-enumerate -> [] (take's law), NOT null
    let cannot = CapturedPaths::CannotTell {
        reason: "boom".into(),
    };
    let out = js(&announcement(&[]), Some(&cannot));
    assert_eq!(never(&out), Vec::<String>::new());
    assert_eq!(
        out.as_object().unwrap().get("cannot_tell"),
        Some(&JsonValue::Bool(false)),
        "an empty delete set has nothing to be unsure about"
    );
    // NON-EMPTY deletes + cannot-enumerate -> null (an absent answer is
    // not an empty one)
    let out = js(&announcement(&["d"]), Some(&cannot));
    assert_eq!(
        out.as_object().unwrap().get("never_captured"),
        Some(&JsonValue::Null)
    );
    assert_eq!(
        out.as_object().unwrap().get("cannot_tell"),
        Some(&JsonValue::Bool(true))
    );
}

#[test]
fn execute_outcome_carries_the_durable_intents_rescue_head() {
    // READ-BACK: ExecuteOutcome.rescue_head equals
    // the rescue identity durably recorded in the intent — one rescue,
    // two discoverable spellings.
    let dir = std::env::temp_dir().join(format!("ckpt-outcome-head-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let control = dir.join("control");
    std::fs::create_dir_all(&control).unwrap();
    std::fs::write(dir.join("doomed.txt"), b"bye").unwrap();
    let t = TempDirGuard(dir);
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["doomed.txt".into()],
        entries: vec![checkpoint_reconcile::announce::ManifestEntry::Link {
            path: "link.txt".into(),
            target: "../elsewhere".into(),
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let authority = authority(&t.0);
    let token = confirm_plan(
        &authority,
        &plan,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let outcome = execute_restore(
        &authority,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&RescueProbe {
            head: Some("pre-load-0801".to_string()),
        }),
        None,
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Complete(intent) => {
            assert_eq!(
                outcome.rescue_ref.as_deref(),
                Some(intent.rescue_ref.as_str())
            );
            assert_eq!(
                outcome.rescue_head.as_deref(),
                intent.rescue_head.as_deref()
            );
        }
        other => panic!("expected complete intent, got {other:?}"),
    }
}

struct TempDirGuard(std::path::PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

struct RescueProbe {
    head: Option<String>,
}
impl checkpoint_reconcile::RescueSink for RescueProbe {
    fn capture(&self, root: &Path) -> Result<checkpoint_reconcile::RescueRef, CheckpointError> {
        Ok(checkpoint_reconcile::RescueRef {
            ref_: "outcome-head-rescue".to_string(),
            head: self.head.clone(),
            id: None,
            digests: Some(checkpoint_reconcile::RescueDigests::scan(root)?),
        })
    }
}

#[test]
fn describe_delete_set_measures_the_real_resolved_landing_place() {
    // END-TO-END VALUE: the resolved
    // path in targets[] must be the ABSOLUTE handle-observed landing
    // place of a real file, not a hand-built literal.
    use checkpoint_reconcile::describe::describe_delete_set;
    let dir = std::env::temp_dir().join(format!("ckpt-resolved-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _cleanup = checkpoint_testdir::TestDir::adopt(dir.clone());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("doomed.txt"), b"bye").unwrap();
    let authority = authority(&dir);
    let announcement = describe_delete_set(
        &authority,
        &dir.display().to_string(),
        &["doomed.txt".to_string()],
        None,
        &[],
    );
    assert_eq!(announcement.deletes.len(), 1);
    let row = &announcement.deletes[0];
    assert_eq!(row.path, "doomed.txt");
    assert_eq!(
        row.resolved,
        // The real path: on Windows the verbatim \?\ form of the directory.
        std::fs::canonicalize(&dir).unwrap().join("doomed.txt"),
        "resolved must be the real absolute landing place"
    );
}

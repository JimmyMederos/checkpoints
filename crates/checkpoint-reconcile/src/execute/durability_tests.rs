//! HAZARDS H132, second review: `--continue` after a failed durability
//! barrier. The first `syncfs` reported the writeback error and marked it
//! seen, so the next pass's `syncfs` returns 0; and the replan reads the
//! page cache, where the restored bytes look right, so it plans nothing and
//! records `complete` over data that never reached the disk. The record now
//! says the barrier failed, and the pass that finishes the restore rewrites
//! every file from the checkpoint. The fault is the barrier's test-only seam
//! (`FAIL_NEXT_BARRIER`); a real writeback error needs a failing device.

use std::path::{Path, PathBuf};

use checkpoint_format::CheckpointError;

use super::husk_finalize::FAIL_NEXT_BARRIER;
use super::{confirm_plan, execute_restore_with, ExecuteArgs, RestoreContext, RestorePlan};
use crate::announce::{ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use crate::describe::{inspect_intent, RestoreInspection, RestoreTarget, VERB_RESTORE_FILES};
use crate::{LiveTreeAuthority, RescueDigests, RescueRef, RescueSink};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

struct ScanRescue;
impl RescueSink for ScanRescue {
    fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
        Ok(RescueRef {
            ref_: "pre-restore@1".to_string(),
            head: Some("pre-restore".to_string()),
            id: None,
            digests: Some(RescueDigests::scan(root)?),
        })
    }
}

fn authority(root: &Path) -> LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

#[test]
fn a_pass_after_a_failed_barrier_rewrites_every_file_and_then_completes() {
    let base = std::env::temp_dir().join(format!("ckpt-durability-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let scratch = Scratch(base.clone());
    let tree = base.join("tree");
    let store = base.join("store");
    let control = store.join("restore");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::create_dir_all(&control).unwrap();
    std::fs::write(tree.join("a.txt"), b"old\n").unwrap();

    // The checkpoint's bytes, as a loose object in a store outside the tree.
    let bytes = b"restored\n";
    let digest = checkpoint_format::sha256_hex(bytes);
    let shard = store.join("objects").join(&digest[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&digest), bytes).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store));

    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "a.txt".into(),
            digest: digest.clone(),
            size: bytes.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    #[cfg(target_os = "macos")]
    let store_root = checkpoint_fs::PlatformRootedDir::open(&store).unwrap();
    #[cfg(target_os = "macos")]
    let args = ExecuteArgs::in_store(&store_root, "restore", control.clone(), false);
    #[cfg(not(target_os = "macos"))]
    let args = ExecuteArgs {
        control_dir: control.clone(),
        control: None,
        dry_run: false,
    };
    let run = |ctx: &RestoreContext| {
        let auth = authority(&tree);
        let token = confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
        execute_restore_with(
            &auth,
            &plan,
            &args,
            Some(&token),
            Some(&ScanRescue),
            Some(&blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
            ctx,
        )
    };

    // Pass 1: the bytes are written, the barrier reports a writeback error.
    FAIL_NEXT_BARRIER.with(|fail| fail.set(true));
    let first = RestoreContext {
        target: Some(RestoreTarget {
            verb: VERB_RESTORE_FILES.to_string(),
            target_id: "1".repeat(64),
            target_head: None,
            target_ref: "main".to_string(),
            scope: None,
            resolved_scope: None,
        }),
        supersede: None,
    };
    let err = run(&first).unwrap_err();
    assert_eq!(err.code, "restore/not-durable", "{}", err.message);
    assert_eq!(
        std::fs::read(tree.join("a.txt")).unwrap(),
        bytes,
        "cache reads right"
    );
    let prior = match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(prior) => *prior,
        other => panic!("a failed barrier must leave an interrupted restore, got {other:?}"),
    };
    assert!(
        prior
            .lineage
            .as_ref()
            .is_some_and(|l| l.durability_unconfirmed),
        "the record says the barrier failed"
    );

    // Pass 2 (`--continue`): the bytes READ correctly, and are written anyway.
    let second = RestoreContext {
        target: None,
        supersede: Some(prior),
    };
    let outcome = run(&second).unwrap();
    assert_eq!(
        outcome.written,
        vec!["a.txt".to_string()],
        "rewritten, not trusted"
    );
    assert!(outcome.verified.is_empty(), "{:?}", outcome.verified);
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Complete(done) => {
            assert!(!done.lineage.unwrap().durability_unconfirmed);
        }
        other => panic!("expected complete, got {other:?}"),
    }

    // Control: an ordinary pass over the same tree trusts matching bytes.
    let third = RestoreContext::default();
    let outcome = run(&third).unwrap();
    assert!(outcome.written.is_empty(), "{:?}", outcome.written);
    assert_eq!(outcome.verified, vec!["a.txt".to_string()]);
    drop(scratch);
}

#[test]
fn an_oversized_planned_intent_refuses_before_rescue_and_changes_nothing() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use checkpoint_format::JsonValue;
    use checkpoint_fs::ByteBudget;

    struct CountingRescue<'a> {
        called: &'a AtomicBool,
    }

    impl RescueSink for CountingRescue<'_> {
        fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
            self.called.store(true, Ordering::SeqCst);
            ScanRescue.capture(root)
        }

        fn intent_identity_budget(&self) -> crate::RescueIdentityBudget {
            crate::RescueIdentityBudget {
                reference: "pre-restore@1".len() + 2,
                head: "pre-restore".len() + 2,
                id: 4,
            }
        }
    }

    let base = std::env::temp_dir().join(format!("ckpt-intent-preflight-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let scratch = Scratch(base.clone());
    let tree = base.join("tree");
    let store = base.join("store");
    let control = store.join("restore");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(tree.join("live.txt"), b"keep untouched\n").unwrap();

    let bytes = b"restored\n";
    let digest = checkpoint_format::sha256_hex(bytes);
    let shard = store.join("objects").join(&digest[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&digest), bytes).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store));

    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["live.txt".into()],
        entries: vec![ManifestEntry::File {
            path: "a.txt".into(),
            digest,
            size: bytes.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };

    #[cfg(target_os = "macos")]
    let store_root = checkpoint_fs::PlatformRootedDir::open(&store).unwrap();
    #[cfg(target_os = "macos")]
    let args = ExecuteArgs::in_store(&store_root, "restore", control.clone(), false);
    #[cfg(not(target_os = "macos"))]
    let args = ExecuteArgs {
        control_dir: control.clone(),
        control: None,
        dry_run: false,
    };

    let limit = ByteBudget::RESTORE_INTENT.bytes as usize;
    let auth = authority(&tree);
    let token = confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();

    // Case 1: Rescued itself fits just below the 64 MiB limit, while Complete
    // (or Writing+pending) exceeds it. Must still refuse before rescue.
    // Measure an unpadded Rescued intent for this exact plan so we pad right to
    // the boundary.
    let base_ref = "main".to_string();
    let sample_ctx = RestoreContext {
        target: Some(RestoreTarget {
            verb: VERB_RESTORE_FILES.to_string(),
            target_id: "1".repeat(64),
            target_head: None,
            target_ref: base_ref.clone(),
            scope: None,
            resolved_scope: None,
        }),
        supersede: None,
    };
    let sample_len = {
        let skipped = plan.skipped_writes();
        let (announcement, _apfs, _blocking) =
            super::build_announcement(&auth, &plan, &skipped, false, true).unwrap();
        let assessment =
            crate::announce::assess_delete_set(&announcement, None, DEFAULT_DELETE_THRESHOLDS);
        let verified = super::admission::verify_consent(
            &auth,
            &plan,
            Some(&token),
            &announcement,
            &assessment,
        )
        .unwrap();
        let rescue_called = AtomicBool::new(false);
        let sink = CountingRescue {
            called: &rescue_called,
        };
        let mut names = crate::restore_names::NameResolver::new(&auth);
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut intent = super::rescue_intent::mint_intent(
            &verified,
            &auth,
            &plan,
            _apfs.as_ref(),
            &mut names,
            &sink.intent_identity_budget().largest_note(),
            &announcement,
            &assessment,
            &sample_ctx,
        )
        .unwrap();
        #[cfg(target_os = "macos")]
        if let Some(lineage) = intent.lineage.as_mut() {
            let dirs =
                super::husk_finalize::durability_dirs(&auth, &plan, &skipped, _apfs.as_ref(), None)
                    .unwrap();
            lineage.durability_dirs = Some(dirs);
        }
        let measure_dir = base.join("measure");
        crate::describe::record_intent(&measure_dir, &intent).unwrap();
        let len = std::fs::metadata(measure_dir.join(crate::describe::RESTORE_INTENT_FILE))
            .unwrap()
            .len() as usize;
        std::fs::remove_dir_all(&measure_dir).unwrap();
        len
    };

    for padding in [limit - sample_len - 10, limit - sample_len + 1024] {
        let called = AtomicBool::new(false);
        let rescue = CountingRescue { called: &called };
        let ctx = RestoreContext {
            target: Some(RestoreTarget {
                verb: VERB_RESTORE_FILES.to_string(),
                target_id: "1".repeat(64),
                target_head: None,
                target_ref: format!("{base_ref}{}", "x".repeat(padding)),
                scope: None,
                resolved_scope: None,
            }),
            supersede: None,
        };
        let err = execute_restore_with(
            &auth,
            &plan,
            &args,
            Some(&token),
            Some(&rescue),
            Some(&blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
            &ctx,
        )
        .unwrap_err();
        assert_eq!(err.code, "restore/intent-too-large", "{err}");
        assert_eq!(err.detail.get("limit"), Some(&JsonValue::Int(limit as i64)));
        let reported = err
            .detail
            .get("bytes")
            .and_then(JsonValue::as_int)
            .expect("bytes detail");
        assert!(reported > limit as i64, "reported {reported} <= {limit}");
        assert!(
            !called.load(Ordering::SeqCst),
            "oversized restore must refuse BEFORE calling rescue"
        );
        assert!(
            !control.exists(),
            "oversized restore must not create control dir or write an intent"
        );
        assert_eq!(
            std::fs::read(tree.join("live.txt")).unwrap(),
            b"keep untouched\n"
        );
        assert!(!tree.join("a.txt").exists());
    }

    drop(scratch);
}

#[test]
fn a_rescue_sink_exceeding_its_declared_identity_budget_refuses_before_writing_intent() {
    struct OvershootingRescue;

    impl RescueSink for OvershootingRescue {
        fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
            Ok(RescueRef {
                ref_: "much-longer-than-declared@12345678".to_string(),
                head: Some("pre-restore".to_string()),
                id: None,
                digests: Some(RescueDigests::scan(root)?),
            })
        }

        fn intent_identity_budget(&self) -> crate::RescueIdentityBudget {
            crate::RescueIdentityBudget {
                reference: 10,
                head: 4,
                id: 4,
            }
        }
    }

    let base = std::env::temp_dir().join(format!(
        "ckpt-rescue-identity-budget-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let scratch = Scratch(base.clone());
    let tree = base.join("tree");
    let store = base.join("store");
    let control = store.join("restore");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(tree.join("live.txt"), b"keep\n").unwrap();

    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["live.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    #[cfg(target_os = "macos")]
    let store_root = checkpoint_fs::PlatformRootedDir::open(&store).unwrap();
    #[cfg(target_os = "macos")]
    let args = ExecuteArgs::in_store(&store_root, "restore", control.clone(), false);
    #[cfg(not(target_os = "macos"))]
    let args = ExecuteArgs {
        control_dir: control.clone(),
        control: None,
        dry_run: false,
    };

    let auth = authority(&tree);
    let token = confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let err = execute_restore_with(
        &auth,
        &plan,
        &args,
        Some(&token),
        Some(&OvershootingRescue),
        None,
        None,
        DEFAULT_DELETE_THRESHOLDS,
        &RestoreContext::default(),
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/rescue-identity-out-of-budget", "{err}");
    assert!(
        !control.join(crate::describe::RESTORE_INTENT_FILE).exists(),
        "intent must not be written when rescue identity overflows its bound"
    );
    assert_eq!(std::fs::read(tree.join("live.txt")).unwrap(), b"keep\n");
    drop(scratch);
}

#[cfg(target_os = "linux")]
#[test]
fn phase_rescue_clears_stale_name_resolver_after_pre_rescue_pause() {
    let base = std::env::temp_dir().join(format!(
        "ckpt-phase-rescue-clear-names-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let scratch = Scratch(base.clone());
    let tree = base.join("tree");
    let control_dir = base.join("control");
    std::fs::create_dir_all(tree.join("box/Dir")).unwrap();
    std::fs::create_dir_all(&control_dir).unwrap();
    // Before preflight `mint_intent`, only `box/Dir/a.txt` exists.
    std::fs::write(tree.join("box/Dir/a.txt"), b"local upper\n").unwrap();

    // A whole volume proven to fold case (the resolver's folding branch).
    let mut auth = authority(&tree);
    auth.names.case_insensitive = true;
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "box/dir/a.txt".into(),
            digest: checkpoint_format::sha256_hex(b"ckpt lower\n"),
            size: 11,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let skipped = plan.skipped_writes();
    let (announcement, apfs, _) =
        super::build_announcement(&auth, &plan, &skipped, false, false).unwrap();
    let assessment =
        crate::announce::assess_delete_set(&announcement, None, DEFAULT_DELETE_THRESHOLDS);
    let token = confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let verified =
        super::admission::verify_consent(&auth, &plan, Some(&token), &announcement, &assessment)
            .unwrap();

    // Preflight mint_intent resolves parent `box/dir` inside `box/` and
    // caches `names.listings["box"] = ["Dir"]`.
    let mut names = crate::restore_names::NameResolver::new(&auth);
    let _ = super::rescue_intent::mint_intent(
        &verified,
        &auth,
        &plan,
        apfs.as_ref(),
        &mut names,
        &crate::describe::RescueNote {
            rescue_ref: "pre-restore@00000000".into(),
            rescue_head: Some("pre-restore".into()),
            rescue_id: None,
        },
        &announcement,
        &assessment,
        &RestoreContext::default(),
    )
    .unwrap();

    // Mutate `box/` before `phase_rescue` (simulating a change at the
    // `restore:root-checked-before-rescue` pause): `box/dir/a.txt` now exists as
    // its own exact directory while `box/Dir` is also still present. Without
    // `names.clear()`, stale `names.listings["box"] = ["Dir"]` misses exact
    // `dir`, compares inodes against `Dir`, and refuses
    // `restore/rescue-name-unproven`.
    std::fs::create_dir_all(tree.join("box/dir")).unwrap();
    std::fs::write(tree.join("box/dir/a.txt"), b"local lower\n").unwrap();

    struct LiveScanRescue;
    impl RescueSink for LiveScanRescue {
        fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
            Ok(RescueRef {
                ref_: "pre-restore@12345678".into(),
                head: Some("pre-restore".into()),
                id: None,
                digests: Some(RescueDigests::scan(root)?),
            })
        }
    }

    let control = checkpoint_fs::PlatformRootedDir::open(&control_dir).unwrap();
    let site = super::Site {
        authority: &auth,
        rooted: auth.rooted(),
        plan: &plan,
        skipped_writes: &skipped,
        apfs: apfs.as_ref(),
        control: &control,
        control_dir: &control_dir,
        root_real: auth.root_real().to_path_buf(),
        rescued: None,
        resolve_with: String::new(),
        rewrite_files: false,
    };
    let witnessed =
        super::rescue_intent::phase_rescue(&site, &announcement, &mut names, Some(&LiveScanRescue))
            .expect("phase_rescue must clear stale NameResolver listings after pre-rescue pause");
    assert!(
        witnessed
            .extra_required_paths
            .iter()
            .any(|p| p == "box/dir/a.txt"),
        "fresh NameResolver must witness exact box/dir/a.txt, got {:?}",
        witnessed.extra_required_paths
    );
    drop(scratch);
}

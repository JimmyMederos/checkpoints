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
        let _ = std::fs::remove_dir_all(&self.0);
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

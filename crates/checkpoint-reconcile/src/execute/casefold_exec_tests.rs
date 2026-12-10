//! The case-rule guard inside the executor (W24): a library caller, or a
//! file edited after planning, reaches `execute_restore_with` without the
//! planner's check having seen what will change, and a directory flipped to
//! `+F` during the run must stop the delete pass before it unlinks. The
//! per-directory filesystem is simulated with the authority's probe seams.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use checkpoint_format::CheckpointError;

use super::{confirm_plan, execute_restore_with, ExecuteArgs, RestoreContext, RestorePlan};
use crate::announce::{ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use crate::casefold_guard::CODE;
use crate::describe::{inspect_intent, RestoreInspection};
use crate::{LiveTreeAuthority, RescueDigests, RescueRef, RescueSink};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> (Scratch, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!(
        "ckpt-casefold-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let tree = base.join("tree");
    let control = base.join("store").join("restore");
    std::fs::create_dir_all(tree.join("box")).unwrap();
    std::fs::create_dir_all(&control).unwrap();
    (Scratch(base), tree, control)
}

fn per_directory_authority(root: &Path) -> LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    let mut authority = LiveTreeAuthority::from_rooted(rooted, root).unwrap();
    if !authority.supports_per_dir_casefold() {
        authority.set_per_dir_casefold_root_for_test(false);
    }
    authority
}

fn args(control: &Path) -> ExecuteArgs<'static> {
    ExecuteArgs {
        control_dir: control.to_path_buf(),
        control: None,
        dry_run: false,
    }
}

/// Scans the tree as the rescue, and optionally flips `box` to `+F` for
/// every probe after the next `after` ones.
struct Rescue<'a> {
    captured: Cell<bool>,
    flip: Option<(&'a LiveTreeAuthority, usize)>,
}
impl RescueSink for Rescue<'_> {
    fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
        self.captured.set(true);
        let digests = RescueDigests::scan(root)?;
        if let Some((authority, after)) = self.flip {
            authority.set_dir_folds_after_probes_for_test("box", true, after);
        }
        Ok(RescueRef {
            ref_: "pre-restore@1".to_string(),
            head: Some("pre-restore".to_string()),
            id: None,
            digests: Some(digests),
        })
    }
}

#[test]
fn the_executor_refuses_a_folding_directory_before_rescue_or_any_change() {
    let (_scratch, tree, control) = scratch("exec");
    // The plan was made when `box/a.txt` matched; it was edited since, so
    // only the execute-time announcement sees the overwrite.
    std::fs::write(tree.join("box/a.txt"), b"edited\n").unwrap();
    let bytes = b"restored\n";
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "box/a.txt".into(),
            digest: checkpoint_format::sha256_hex(bytes),
            size: bytes.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let authority = per_directory_authority(&tree);
    authority.set_dir_folds_for_test("box", true);
    let rescue = Rescue {
        captured: Cell::new(false),
        flip: None,
    };
    let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let run = |args: &ExecuteArgs<'_>| {
        execute_restore_with(
            &authority,
            &plan,
            args,
            Some(&token),
            Some(&rescue),
            None,
            None,
            DEFAULT_DELETE_THRESHOLDS,
            &RestoreContext::default(),
        )
    };

    // The rehearsal refuses what the real run would.
    let mut dry = args(&control);
    dry.dry_run = true;
    let refused = run(&dry).unwrap_err();
    assert_eq!(refused.code, CODE, "{}", refused.message);

    let refused = run(&args(&control)).unwrap_err();
    assert_eq!(refused.code, CODE, "{}", refused.message);
    assert_eq!(
        refused
            .detail
            .get("directory")
            .and_then(checkpoint_format::JsonValue::as_str),
        Some("box")
    );
    assert!(!rescue.captured.get(), "refused before the rescue");
    assert_eq!(std::fs::read(tree.join("box/a.txt")).unwrap(), b"edited\n");
    assert!(matches!(
        inspect_intent(&control).unwrap(),
        RestoreInspection::None
    ));
}

#[test]
fn the_delete_pass_refuses_when_a_directory_starts_folding_during_the_run() {
    let (_scratch, tree, control) = scratch("delete");
    std::fs::write(tree.join("box/old.txt"), b"old\n").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["box/old.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let authority = per_directory_authority(&tree);
    // `box` compares exactly through planning, the execute-time check and
    // the re-check after the rescue (two probes: the root and `box`), and
    // folds from the delete pass on.
    let rescue = Rescue {
        captured: Cell::new(false),
        flip: Some((&authority, 2)),
    };
    let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let refused = execute_restore_with(
        &authority,
        &plan,
        &args(&control),
        Some(&token),
        Some(&rescue),
        None,
        None,
        DEFAULT_DELETE_THRESHOLDS,
        &RestoreContext::default(),
    )
    .unwrap_err();
    assert!(rescue.captured.get());
    assert_eq!(refused.code, CODE, "{}", refused.message);
    assert!(
        tree.join("box/old.txt").exists(),
        "nothing is unlinked once the directory folds"
    );
    // The refusal came from the delete pass: the intent was recorded.
    assert!(matches!(
        inspect_intent(&control).unwrap(),
        RestoreInspection::Incomplete(_)
    ));
}

/// A mount that appears on the way to a delete target is not a case rule:
/// the delete pass's re-check stops at it and leaves the refusal to the
/// unlink, which never crosses a mount (`ws_reclaim_mounts.rs` runs this
/// with a real bind mount). Here the mount is simulated, so the unlink goes
/// ahead; what matters is that no casefold refusal is made up.
#[test]
fn a_mount_on_the_way_to_a_delete_is_not_reported_as_case_folding() {
    let (_scratch, tree, control) = scratch("delete-mount");
    std::fs::write(tree.join("box/old.txt"), b"old\n").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["box/old.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let authority = per_directory_authority(&tree);
    struct MountAfterRescue<'a>(&'a LiveTreeAuthority);
    impl RescueSink for MountAfterRescue<'_> {
        fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
            let digests = RescueDigests::scan(root)?;
            self.0.set_dir_probe_after_probes_for_test(
                "box",
                checkpoint_fs::DirSemanticsProbe::MountBoundary,
                2,
            );
            Ok(RescueRef {
                ref_: "pre-restore@1".to_string(),
                head: Some("pre-restore".to_string()),
                id: None,
                digests: Some(digests),
            })
        }
    }
    let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let outcome = execute_restore_with(
        &authority,
        &plan,
        &args(&control),
        Some(&token),
        Some(&MountAfterRescue(&authority)),
        None,
        None,
        DEFAULT_DELETE_THRESHOLDS,
        &RestoreContext::default(),
    );
    if let Err(error) = &outcome {
        assert_ne!(error.code, CODE, "{}", error.message);
    }
    assert!(authority.dir_probe_count() > 2);
}

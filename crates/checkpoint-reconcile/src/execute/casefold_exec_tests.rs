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
    // Part way, and said so: not "nothing was changed".
    assert!(
        refused.message.contains("stopped part way"),
        "{}",
        refused.message
    );
    assert!(
        !refused.message.contains("Nothing was changed"),
        "{}",
        refused.message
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

fn one_file_plan(path: &str, bytes: &[u8], mode: Option<u32>) -> RestorePlan {
    RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: path.into(),
            digest: checkpoint_format::sha256_hex(bytes),
            size: bytes.len() as u64,
            mode,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    }
}

/// A byte-identical file whose mode differs is changed too (chmod): the
/// execute-time check counts it, before the rescue.
#[test]
fn a_mode_only_repair_in_a_folding_directory_is_refused_before_rescue() {
    use std::os::unix::fs::PermissionsExt;
    let (_scratch, tree, control) = scratch("chmod");
    let bytes = b"same\n";
    std::fs::write(tree.join("box/a.txt"), bytes).unwrap();
    std::fs::set_permissions(
        tree.join("box/a.txt"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let plan = one_file_plan("box/a.txt", bytes, Some(0o755));
    let authority = per_directory_authority(&tree);
    authority.set_dir_folds_for_test("box", true);
    let rescue = Rescue {
        captured: Cell::new(false),
        flip: None,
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
    assert_eq!(refused.code, CODE, "{}", refused.message);
    assert!(!rescue.captured.get(), "refused before the rescue");
    let mode = std::fs::metadata(tree.join("box/a.txt"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o644, "the mode was not changed");
}

/// The file matched when the run measured it, was edited before the rescue
/// (which holds the edit), and its directory folds by the time it is
/// written: the write pass asks the directory live and stops before the
/// write, part way, with the rescue named.
#[test]
fn the_write_pass_refuses_a_directory_that_folds_when_it_writes() {
    let (_scratch, tree, control) = scratch("write");
    let bytes = b"restored\n";
    std::fs::write(tree.join("box/a.txt"), bytes).unwrap();
    let plan = one_file_plan("box/a.txt", bytes, None);
    let authority = per_directory_authority(&tree);
    struct EditThenFold<'a>(&'a LiveTreeAuthority);
    impl RescueSink for EditThenFold<'_> {
        fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
            std::fs::write(root.join("box/a.txt"), b"edited\n").unwrap();
            let digests = RescueDigests::scan(root)?;
            self.0.set_dir_folds_for_test("box", true);
            Ok(RescueRef {
                ref_: "pre-restore@1".to_string(),
                head: Some("pre-restore".to_string()),
                id: None,
                digests: Some(digests),
            })
        }
    }
    let blob_store = tree.parent().unwrap().join("store");
    let digest = checkpoint_format::sha256_hex(bytes);
    let shard = blob_store.join("objects").join(&digest[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&digest), bytes).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&blob_store));
    let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let refused = execute_restore_with(
        &authority,
        &plan,
        &args(&control),
        Some(&token),
        Some(&EditThenFold(&authority)),
        Some(&blobs),
        None,
        DEFAULT_DELETE_THRESHOLDS,
        &RestoreContext::default(),
    )
    .unwrap_err();
    assert_eq!(refused.code, CODE, "{}", refused.message);
    assert_eq!(
        std::fs::read(tree.join("box/a.txt")).unwrap(),
        b"edited\n",
        "nothing was written into the folding directory"
    );
    assert!(
        refused.message.contains("stopped part way"),
        "{}",
        refused.message
    );
    assert!(
        !refused.message.contains("Nothing was changed"),
        "{}",
        refused.message
    );
    assert!(matches!(
        inspect_intent(&control).unwrap(),
        RestoreInspection::Incomplete(_)
    ));
}

/// A file that already matches in a folding directory is never written, so
/// it is never refused: the restore of a change elsewhere goes ahead.
#[test]
fn an_unchanged_file_in_a_folding_directory_does_not_block_a_change_elsewhere() {
    let (_scratch, tree, control) = scratch("untouched");
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(tree.join("box/x.txt"), b"same\n").unwrap();
    std::fs::write(tree.join("src/a.txt"), b"edited\n").unwrap();
    let restored = b"v1\n";
    let mut plan = one_file_plan("src/a.txt", restored, None);
    plan.entries.insert(
        0,
        ManifestEntry::File {
            path: "box/x.txt".into(),
            digest: checkpoint_format::sha256_hex(b"same\n"),
            size: 5,
            mode: None,
        },
    );
    let blob_store = tree.parent().unwrap().join("store");
    let digest = checkpoint_format::sha256_hex(restored);
    let shard = blob_store.join("objects").join(&digest[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&digest), restored).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&blob_store));
    let authority = per_directory_authority(&tree);
    authority.set_dir_folds_for_test("box", true);
    let rescue = Rescue {
        captured: Cell::new(false),
        flip: None,
    };
    let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let outcome = execute_restore_with(
        &authority,
        &plan,
        &args(&control),
        Some(&token),
        Some(&rescue),
        Some(&blobs),
        None,
        DEFAULT_DELETE_THRESHOLDS,
        &RestoreContext::default(),
    )
    .unwrap();
    assert_eq!(outcome.written, ["src/a.txt"]);
    assert_eq!(std::fs::read(tree.join("src/a.txt")).unwrap(), restored);
}

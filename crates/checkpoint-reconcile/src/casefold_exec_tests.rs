use super::*;
use crate::casefold_guard::CODE;
use checkpoint_format::JsonValue;

const MAY_FOLD: NameSemantics = NameSemantics {
    case_insensitive: false,
    ntfs_names: false,
    uncertain: false,
    may_fold_case: true,
};

struct Scratch(std::path::PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.0)
            .status();
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn scratch(tag: &str, dirs: &[&str]) -> (Scratch, std::path::PathBuf) {
    let base = std::env::temp_dir().join(format!(
        "ckpt-casefold-exec-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let scratch = Scratch(base.clone());
    for dir in dirs {
        std::fs::create_dir_all(base.join(dir)).unwrap();
    }
    std::fs::create_dir_all(&base).unwrap();
    (scratch, base)
}

fn authority(root: &std::path::Path) -> LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

/// A per-directory filesystem (real on tmpfs/ext4, simulated elsewhere).
#[cfg(target_os = "linux")]
fn per_directory(root: &std::path::Path) -> LiveTreeAuthority {
    let mut authority = authority(root);
    if !authority.supports_per_dir_casefold() {
        authority.set_per_dir_casefold_root_for_test(false);
    }
    authority
}

/// An unproven root (an xfs or overlay with nothing to probe, or NFS).
fn unproven(root: &std::path::Path) -> Option<LiveTreeAuthority> {
    let mut authority = authority(root);
    authority.per_dir_casefold = false;
    authority.names = MAY_FOLD;
    authority.apfs_names().is_none().then_some(authority)
}

fn file(path: &str) -> ManifestEntry {
    ManifestEntry::File {
        path: path.into(),
        digest: "0".repeat(64),
        size: 1,
        mode: None,
    }
}

fn overwrite(path: &str) -> crate::announce::OverwriteRow {
    crate::announce::OverwriteRow {
        path: path.into(),
        bytes_at_risk: 1,
        new_size: Some(1),
        is_link: false,
    }
}

fn check(
    authority: &LiveTreeAuthority,
    entries: &[ManifestEntry],
    delete_paths: &[String],
    announcement: &Announcement,
    mode_repairs: &[String],
    rewrite_files: bool,
    skipped: &HashSet<&str>,
) -> Result<(), CheckpointError> {
    refuse_for_execution(
        authority,
        &PlannedChanges {
            entries,
            delete_paths,
            announcement,
            mode_repairs,
            blocking_dirs: &[],
            rewrite_files,
            skipped_writes: skipped,
        },
        None,
    )
}

/// On an unproven root (plain case-sensitive xfs or overlay with caseless
/// top-level names, every NFS/9p/virtiofs mount) only paths that change are
/// judged: two untouched spellings in the checkpoint never refuse a plan
/// that changes nothing, or one that changes something else.
#[test]
fn an_unproven_root_judges_only_paths_that_change() {
    let (_scratch, base) = scratch("unproven-only", &["2026/vendor"]);
    let Some(authority) = unproven(&base) else {
        return;
    };
    let entries = vec![
        file("2026/vendor/xt_DSCP.h"),
        file("2026/vendor/xt_dscp.h"),
        file("2026/other.txt"),
    ];
    let none = HashSet::new();
    let quiet = Announcement::default();
    assert!(check(&authority, &entries, &[], &quiet, &[], false, &none).is_ok());
    let elsewhere = Announcement {
        overwrites: vec![overwrite("2026/other.txt")],
        ..Announcement::default()
    };
    assert!(check(&authority, &entries, &[], &elsewhere, &[], false, &none).is_ok());
    // Changing one of the two spellings is judged, and refused.
    let variant = Announcement {
        overwrites: vec![overwrite("2026/vendor/xt_dscp.h")],
        ..Announcement::default()
    };
    assert_eq!(
        check(&authority, &entries, &[], &variant, &[], false, &none)
            .unwrap_err()
            .code,
        CODE
    );
}

/// Everything the executor will change counts: rewrites after an
/// unconfirmed barrier, overwrites the announcement measured, mode repairs,
/// writes it could not place, and planned deletes already gone (whose
/// emptied parents the husk pass still removes).
#[cfg(target_os = "linux")]
#[test]
fn the_execute_time_check_counts_everything_the_executor_changes() {
    let (_scratch, base) = scratch("counts", &["box"]);
    let authority = per_directory(&base);
    authority.set_dir_folds_for_test("box", true);
    let entries = vec![file("box/a.txt")];
    let none = HashSet::new();
    let quiet = Announcement::default();
    let refused = |result: Result<(), CheckpointError>| {
        let error = result.unwrap_err();
        assert_eq!(error.code, CODE, "{}", error.message);
        assert_eq!(
            error.detail.get("directory").and_then(JsonValue::as_str),
            Some("box")
        );
    };
    assert!(check(&authority, &entries, &[], &quiet, &[], false, &none).is_ok());
    refused(check(&authority, &entries, &[], &quiet, &[], true, &none));
    let skipped: HashSet<&str> = ["box/a.txt"].into();
    assert!(check(&authority, &entries, &[], &quiet, &[], true, &skipped).is_ok());
    let edited = Announcement {
        overwrites: vec![overwrite("box/a.txt")],
        ..Announcement::default()
    };
    refused(check(&authority, &entries, &[], &edited, &[], false, &none));
    refused(check(
        &authority,
        &entries,
        &[],
        &quiet,
        &["box/a.txt".to_string()],
        false,
        &none,
    ));
    let unplaced = Announcement {
        write_refused: vec![crate::announce::RefusedWrite {
            path: "box/sub/b.txt".into(),
            kind: crate::announce::RefusalKind::OutsideRoot(std::path::PathBuf::from("/x")),
        }],
        ..Announcement::default()
    };
    refused(check(
        &authority,
        &entries,
        &[],
        &unplaced,
        &[],
        false,
        &none,
    ));
    // A planned delete whose target is already gone: no delete row, no
    // emptied directory measured, and `box/Sub` is still removed as a husk.
    refused(check(
        &authority,
        &entries,
        &["box/Sub/stray.txt".to_string()],
        &quiet,
        &[],
        false,
        &none,
    ));
}

fn live(
    authority: &LiveTreeAuthority,
    rel: &str,
    point: LivePoint<'_>,
) -> Result<(), CheckpointError> {
    refuse_live(
        &LiveSite {
            authority,
            resolve_with: "Run it again.",
            recover: None,
        },
        rel,
        point,
        &|| "nothing was written".to_string(),
    )
}

fn reason(error: &CheckpointError) -> Option<&str> {
    error.detail.get("reason").and_then(JsonValue::as_str)
}

/// The live check at each effect on an unproven root lists the parent for
/// another spelling of the name, as it is now.
#[test]
fn the_live_check_finds_another_spelling_beside_the_target_on_an_unproven_root() {
    let (_scratch, base) = scratch("live-unproven", &["2026"]);
    let Some(authority) = unproven(&base) else {
        return;
    };
    std::fs::write(base.join("2026/b.txt"), b"x").unwrap();
    assert!(live(&authority, "2026/a.txt", LivePoint::Path).is_ok());
    assert!(live(&authority, "new/a.txt", LivePoint::Path).is_ok());
    // A two-step rename (`a.txt` -> tmp -> `A.txt`) after planning.
    std::fs::write(base.join("2026/A.txt"), b"x").unwrap();
    let error = live(&authority, "2026/a.txt", LivePoint::Path).unwrap_err();
    assert_eq!(error.code, CODE);
    assert_eq!(reason(&error), Some("case-folding-unproven"));
    assert!(
        error.message.contains("stopped part way"),
        "{}",
        error.message
    );
    // The exact name itself is no variant; a Unicode variant is.
    assert!(live(&authority, "2026/A.txt", LivePoint::Path).is_ok());
    std::fs::write(base.join("2026/Stra\u{df}e"), b"x").unwrap();
    assert!(live(&authority, "2026/STRASSE", LivePoint::Path).is_err());
}

/// Every directory on the way is asked, not only the leaf's: an ancestor
/// renamed in two steps after planning (`2026/sub` -> tmp -> `2026/Sub`),
/// which a folding lookup would silently open, refuses each effect under it;
/// and a parent about to be made (`2026/newdir`) refuses when another
/// spelling of it (`2026/NewDir`) exists, the nearest existing directory
/// being listed for it.
#[test]
fn the_unproven_live_check_walks_every_ancestor_and_the_parents_it_makes() {
    let (_scratch, base) = scratch("live-ancestors", &["2026/sub/deep"]);
    let Some(authority) = unproven(&base) else {
        return;
    };
    std::fs::write(base.join("2026/sub/deep/a.txt"), b"x").unwrap();
    assert!(live(&authority, "2026/sub/deep/a.txt", LivePoint::Path).is_ok());
    assert!(live(&authority, "2026/sub/deep", LivePoint::Path).is_ok());
    std::fs::rename(base.join("2026/sub"), base.join("2026/tmp")).unwrap();
    std::fs::rename(base.join("2026/tmp"), base.join("2026/Sub")).unwrap();
    for rel in [
        "2026/sub/deep/a.txt",
        "2026/sub/deep",
        "2026/sub/deep/new.txt",
    ] {
        let error = live(&authority, rel, LivePoint::Path).unwrap_err();
        assert_eq!(error.code, CODE, "{rel}: {}", error.message);
        assert_eq!(
            error.detail.get("directory").and_then(JsonValue::as_str),
            Some("2026"),
            "{rel}"
        );
    }
    // A missing parent: the nearest existing directory is listed for it.
    std::fs::create_dir(base.join("2026/NewDir")).unwrap();
    let error = live(&authority, "2026/newdir/inner/a.txt", LivePoint::Path).unwrap_err();
    assert_eq!(error.code, CODE, "{}", error.message);
    assert!(live(&authority, "2026/other/inner/a.txt", LivePoint::Path).is_ok());
}

/// A file's leaf is listed once, at the last staging point, in the very
/// directory the publish renames into; earlier points list nothing. If that
/// directory is no longer the one at the path, the publish is refused as a
/// write failure, not a case rule.
#[test]
fn a_staged_file_is_checked_once_in_the_held_parent() {
    let (_scratch, base) = scratch("live-staged", &["2026/sub", "2026/elsewhere"]);
    let Some(authority) = unproven(&base) else {
        return;
    };
    let rooted = authority.rooted();
    let top = rooted.walk_root().unwrap();
    let year = rooted.walk_open_dir(&top, "2026", "2026").unwrap().unwrap();
    let held = rooted
        .walk_open_dir(&year, "sub", "2026/sub")
        .unwrap()
        .unwrap();
    std::fs::write(base.join("2026/sub/A.txt"), b"x").unwrap();
    let staged = |last| LivePoint::Staged {
        parent: &held,
        last,
    };
    // Before staging (nothing made yet) and at the last point; not between.
    let error = live(&authority, "2026/sub/a.txt", LivePoint::BeforeStaging).unwrap_err();
    assert_eq!(error.code, CODE);
    assert!(live(&authority, "2026/sub/a.txt", staged(false)).is_ok());
    let error = live(&authority, "2026/sub/a.txt", staged(true)).unwrap_err();
    assert_eq!(error.code, CODE);
    std::fs::remove_file(base.join("2026/sub/A.txt")).unwrap();
    assert!(live(&authority, "2026/sub/a.txt", staged(true)).is_ok());
    // The held parent moved aside, another directory put at its path.
    std::fs::rename(base.join("2026/sub"), base.join("2026/moved")).unwrap();
    std::fs::rename(base.join("2026/elsewhere"), base.join("2026/sub")).unwrap();
    let error = live(&authority, "2026/sub/a.txt", staged(true)).unwrap_err();
    assert_eq!(error.code, "restore/write-failed", "{}", error.message);
}

/// Before a file is staged on an unproven root, the whole path is walked:
/// the engine makes missing parents and stages by path, so an ancestor that
/// is another spelling now (`2026/sub` removed, `2026/Sub` made) refuses
/// before any directory or staging file is made in it.
#[test]
fn an_unproven_publish_is_walked_before_it_makes_or_stages_anything() {
    let (_scratch, base) = scratch("live-before-staging", &["2026/Sub", "2026/NewDir"]);
    let Some(authority) = unproven(&base) else {
        return;
    };
    for rel in ["2026/sub/inner/a.txt", "2026/newdir/a.txt"] {
        let error = live(&authority, rel, LivePoint::BeforeStaging).unwrap_err();
        assert_eq!(error.code, CODE, "{rel}: {}", error.message);
        assert!(
            error.message.contains("nothing was written"),
            "{}",
            error.message
        );
    }
    assert!(live(&authority, "2026/Sub/inner/a.txt", LivePoint::BeforeStaging).is_ok());
}

/// The rename into a held parent goes by that handle, not by path, so on an
/// unproven root the walk at the last staging point must reach the held
/// directory at its path and list it. Anything short of that refuses: the
/// directory moved away with nothing (or a file, or a link) at its path,
/// or a directory on the way that cannot be opened.
#[test]
fn a_held_parent_the_walk_cannot_reach_again_refuses() {
    use std::os::unix::fs::PermissionsExt;
    let (_scratch, base) = scratch("live-held-unreached", &["2026/sub"]);
    let Some(authority) = unproven(&base) else {
        return;
    };
    let rooted = authority.rooted();
    let held = || {
        let top = rooted.walk_root().unwrap();
        let year = rooted.walk_open_dir(&top, "2026", "2026").unwrap().unwrap();
        rooted
            .walk_open_dir(&year, "sub", "2026/sub")
            .unwrap()
            .unwrap()
    };
    let staged = |held: &PlatformDir| {
        live(
            &authority,
            "2026/sub/a.txt",
            LivePoint::Staged {
                parent: held,
                last: true,
            },
        )
    };
    let refused = |result: Result<(), CheckpointError>, case: &str| {
        let error = result.expect_err(case);
        assert_eq!(
            error.code, "restore/write-failed",
            "{case}: {}",
            error.message
        );
        assert_eq!(
            error.detail.get("directory").and_then(JsonValue::as_str),
            Some("2026/sub"),
            "{case}"
        );
        assert!(
            crate::casefold_exec::is_staged_parent_refusal(&error),
            "{case}"
        );
    };
    let sub = base.join("2026/sub");
    let moved = base.join("2026/moved");
    // Moved away, nothing at its path.
    let parent = held();
    std::fs::rename(&sub, &moved).unwrap();
    refused(staged(&parent), "moved");
    // A file, then a link, at its path.
    std::fs::write(&sub, b"x").unwrap();
    refused(staged(&parent), "a file at its path");
    std::fs::remove_file(&sub).unwrap();
    std::os::unix::fs::symlink("moved", &sub).unwrap();
    refused(staged(&parent), "a link at its path");
    std::fs::remove_file(&sub).unwrap();
    std::fs::rename(&moved, &sub).unwrap();
    assert!(staged(&parent).is_ok());
    // A directory on the way that cannot be opened.
    let year = base.join("2026");
    std::fs::set_permissions(&year, std::fs::Permissions::from_mode(0o000)).unwrap();
    let locked = std::fs::read_dir(&year).is_err();
    let result = staged(&parent);
    std::fs::set_permissions(&year, std::fs::Permissions::from_mode(0o755)).unwrap();
    if locked {
        refused(result, "an ancestor that cannot be opened");
    }
    // By path (no held parent) the same states are the effect's own.
    std::fs::rename(&sub, &moved).unwrap();
    assert!(live(&authority, "2026/sub/a.txt", LivePoint::Path).is_ok());
}

/// A directory that cannot be listed or opened on an unproven root is not a
/// case rule either, at the effect or before consent: the effect meets the
/// same error. Only a listing past its budget is refused, as too large to
/// check, and never as a flag query that failed.
#[test]
fn an_unproven_root_maps_listing_errors_like_every_other_check() {
    use std::os::unix::fs::PermissionsExt;
    let (_scratch, base) = scratch("unproven-locked", &["2026/locked/inner"]);
    let Some(authority) = unproven(&base) else {
        return;
    };
    std::fs::set_permissions(
        base.join("2026/locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    if std::fs::read_dir(base.join("2026/locked")).is_ok() {
        return; // root reads through any mode
    }
    let at_effect = live(&authority, "2026/locked/inner/a.txt", LivePoint::Path);
    let before_consent = check_live(&authority, &["2026/locked/inner/a.txt"], &[], vec![]);
    std::fs::set_permissions(
        base.join("2026/locked"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert!(at_effect.is_ok(), "{at_effect:?}");
    assert!(before_consent.is_ok(), "{before_consent:?}");
    let budget = checkpoint_format::error::refusal(
        "fs/budget-exceeded",
        "too many entries",
        checkpoint_format::JsonObject::new(),
    );
    let refused = case_refusal_of(&budget, "2026/big").expect("a budget refuses");
    let error = refused.to_error(std::path::Path::new("/root"));
    assert_eq!(reason(&error), Some("directory-too-large"));
    assert!(!error.message.contains("flag"), "{}", error.message);
    let denied = checkpoint_format::error::refusal(
        "EACCES",
        "permission denied",
        checkpoint_format::JsonObject::new(),
    );
    assert!(case_refusal_of(&denied, "2026/locked").is_none());
}

/// A directory that cannot be opened (permissions) on the way to an effect
/// is not a case rule: the effect meets the same error and reports it.
#[cfg(target_os = "linux")]
#[test]
fn a_permission_error_on_the_way_is_not_a_case_rule() {
    use std::os::unix::fs::PermissionsExt;
    let (_scratch, base) = scratch("locked", &["locked/inner"]);
    let authority = per_directory(&base);
    std::fs::set_permissions(base.join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(base.join("locked")).is_ok() {
        return; // root reads through any mode
    }
    let outcome = live(&authority, "locked/inner/a.txt", LivePoint::Path);
    std::fs::set_permissions(base.join("locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(outcome.is_ok(), "{outcome:?}");
}

/// A superseding run's refusal names the way out by hand, once, and only a
/// case-rule refusal does.
#[test]
fn the_by_hand_way_out_is_attached_once_and_only_to_case_refusals() {
    let refused =
        CaseRuleRefusal::FoldingDirectory("box".into()).to_error(std::path::Path::new("/r"));
    let attached = attach_by_hand(refused, Some("By hand: rename the record."));
    assert_eq!(
        attached.detail.get("recover").and_then(JsonValue::as_str),
        Some("By hand: rename the record.")
    );
    assert!(attached.message.contains("By hand"), "{}", attached.message);
    let twice = attach_by_hand(attached.clone(), Some("By hand: rename the record."));
    assert_eq!(twice.message, attached.message);
    let other = checkpoint_format::error::refusal(
        "restore/unlink-failed",
        "nope",
        checkpoint_format::JsonObject::new(),
    );
    assert!(attach_by_hand(other, Some("By hand"))
        .detail
        .get("recover")
        .is_none());
}

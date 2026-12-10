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
        let _ = std::fs::remove_dir_all(&self.0);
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
    for dir in dirs {
        std::fs::create_dir_all(base.join(dir)).unwrap();
    }
    std::fs::create_dir_all(&base).unwrap();
    (Scratch(base.clone()), base)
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

/// The live check at each effect on an unproven root lists the parent for
/// another spelling of the name, as it is now.
#[test]
fn the_live_check_finds_another_spelling_beside_the_target_on_an_unproven_root() {
    let (_scratch, base) = scratch("live-unproven", &["2026"]);
    let Some(authority) = unproven(&base) else {
        return;
    };
    std::fs::write(base.join("2026/b.txt"), b"x").unwrap();
    let done = || "nothing was written".to_string();
    assert!(refuse_live_effect(&authority, "2026/a.txt", &done, "Run it again.", None).is_ok());
    assert!(refuse_live_effect(&authority, "new/a.txt", &done, "Run it again.", None).is_ok());
    // A two-step rename (`a.txt` -> tmp -> `A.txt`) after planning.
    std::fs::write(base.join("2026/A.txt"), b"x").unwrap();
    let error =
        refuse_live_effect(&authority, "2026/a.txt", &done, "Run it again.", None).unwrap_err();
    assert_eq!(error.code, CODE);
    assert_eq!(
        error.detail.get("reason").and_then(JsonValue::as_str),
        Some("case-folding-unproven")
    );
    assert!(
        error.message.contains("stopped part way"),
        "{}",
        error.message
    );
    // The exact name itself is no variant; a Unicode variant is.
    assert!(refuse_live_effect(&authority, "2026/A.txt", &done, "x", None).is_ok());
    std::fs::write(base.join("2026/Stra\u{df}e"), b"x").unwrap();
    assert!(refuse_live_effect(&authority, "2026/STRASSE", &done, "x", None).is_err());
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
    let done = || "nothing was written".to_string();
    let outcome = refuse_live_effect(&authority, "locked/inner/a.txt", &done, "x", None);
    std::fs::set_permissions(base.join("locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(outcome.is_ok(), "{outcome:?}");
}

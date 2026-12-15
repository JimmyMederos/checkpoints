//! The legacy fallbacks of the Windows backend, tested (PR #3 review, mutation
//! gap 1). Unlink and replace ask for POSIX semantics first and fall back to
//! the legacy call ONLY when the volume or OS does not know the extended one
//! (Win32 codes 1, 50, 87). Nothing on a developer machine or a CI runner
//! lacks the extended call, so the fallback was never run, and a mutation that
//! made it fire on every error, or never, survived.
//!
//! The seam: `CHECKPOINT_RS_FORCE_WIN32_ERROR=<op>=<code>` forces the extended
//! call of `<op>` (`posix-unlink`, `posix-rename`) to fail with that code. It
//! is live only with `CHECKPOINT_ALLOW_TEST_HOOKS=1`. The environment is
//! process-wide, so every test here takes one lock and sets what it needs.

#![cfg(windows)]

use std::ffi::OsStr;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;

use checkpoint_fs::backend::windows_impl::WinDir;
use checkpoint_fs::backend::DirHandle;

mod support;
use support::TempDir;

static ENV: Mutex<()> = Mutex::new(());

/// Run `body` with the seam set (or cleared, for `None`), under the lock.
fn with_forced<T>(spec: Option<&str>, gate: bool, body: impl FnOnce() -> T) -> T {
    let _lock = ENV.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("CHECKPOINT_RS_FORCE_WIN32_ERROR");
    std::env::remove_var("CHECKPOINT_ALLOW_TEST_HOOKS");
    if let Some(spec) = spec {
        std::env::set_var("CHECKPOINT_RS_FORCE_WIN32_ERROR", spec);
    }
    if gate {
        std::env::set_var("CHECKPOINT_ALLOW_TEST_HOOKS", "1");
    }
    let out = body();
    std::env::remove_var("CHECKPOINT_RS_FORCE_WIN32_ERROR");
    std::env::remove_var("CHECKPOINT_ALLOW_TEST_HOOKS");
    out
}

fn open_share_all(path: &Path) -> std::fs::File {
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(7)
        .open(path)
        .unwrap()
}

/// What an unlink of a file that another program holds open (sharing delete)
/// does. POSIX semantics: the name is gone at once and can be recreated. Legacy
/// semantics: the name stays, delete pending, until the holder closes.
/// Returns (unlink result, name usable at once).
fn unlink_a_held_file(tag: &str) -> (std::io::Result<()>, bool) {
    let tmp = TempDir::new(tag);
    let root = tmp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("f.txt"), "bytes").unwrap();
    let dir = WinDir::open_root(&root).unwrap();
    let holder = open_share_all(&root.join("f.txt"));
    let result = dir.remove_file(OsStr::new("f.txt"));
    let recreated = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join("f.txt"))
        .is_ok();
    drop(holder);
    if result.is_err() {
        // A refused unlink leaves the file whole.
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "bytes"
        );
    }
    (result, recreated)
}

#[test]
fn unlink_uses_posix_semantics_when_nothing_is_forced() {
    let (result, recreated) = with_forced(None, true, || unlink_a_held_file("fb-unlink-posix"));
    result.unwrap();
    assert!(recreated, "POSIX semantics: the name is free at once");
}

#[test]
fn unlink_falls_back_to_the_legacy_disposition_on_exactly_the_unsupported_codes() {
    for code in [1, 50, 87] {
        let spec = format!("posix-unlink={code}");
        let (result, recreated) =
            with_forced(Some(&spec), true, || unlink_a_held_file("fb-unlink-legacy"));
        result.unwrap_or_else(|e| panic!("code {code}: the fallback must run and succeed: {e}"));
        assert!(
            !recreated,
            "code {code}: the legacy disposition leaves the name delete-pending while a handle is open"
        );
    }
}

#[test]
fn unlink_does_not_fall_back_on_any_other_error() {
    // Access denied, sharing violation, disk full, invalid name, not empty.
    for code in [5, 32, 112, 123, 145] {
        let spec = format!("posix-unlink={code}");
        let (result, recreated) = with_forced(Some(&spec), true, || {
            unlink_a_held_file("fb-unlink-nofallback")
        });
        let err = result.expect_err(&format!("code {code} must be returned, not retried"));
        assert_eq!(
            err.raw_os_error(),
            Some(code),
            "the forced error is the answer"
        );
        assert!(!recreated, "code {code}: the file is still there");
    }
}

#[test]
fn the_seam_is_inert_without_the_test_hook_gate() {
    let (result, recreated) = with_forced(Some("posix-unlink=5"), false, || {
        unlink_a_held_file("fb-unlink-ungated")
    });
    result.unwrap();
    assert!(recreated, "an ungated seam must not change the unlink");
}

/// Replace `to.txt` (held open by a program that shares delete, or not held)
/// with `from.txt`. Returns the rename result and `to.txt` afterwards.
fn replace_over(tag: &str, held: bool) -> (std::io::Result<()>, String) {
    let tmp = TempDir::new(tag);
    let root = tmp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("from.txt"), "NEW").unwrap();
    std::fs::write(root.join("to.txt"), "OLD").unwrap();
    let dir = WinDir::open_root(&root).unwrap();
    let holder = held.then(|| open_share_all(&root.join("to.txt")));
    let result = dir.rename(OsStr::new("from.txt"), &dir, OsStr::new("to.txt"));
    drop(holder);
    (
        result,
        std::fs::read_to_string(root.join("to.txt")).unwrap(),
    )
}

#[test]
fn replace_uses_posix_semantics_when_nothing_is_forced() {
    let (result, now) = with_forced(None, true, || replace_over("fb-rename-posix", true));
    result.unwrap();
    assert_eq!(now, "NEW");
}

#[test]
fn replace_falls_back_to_the_legacy_rename_on_exactly_the_unsupported_codes() {
    for code in [1, 50, 87] {
        let spec = format!("posix-rename={code}");
        // Nothing holds the target: the legacy rename replaces it.
        let (result, now) = with_forced(Some(&spec), true, || {
            replace_over("fb-rename-legacy", false)
        });
        result.unwrap_or_else(|e| panic!("code {code}: the fallback must run and succeed: {e}"));
        assert_eq!(now, "NEW", "code {code}");
        // A holder that shares delete: the legacy rename cannot replace (which
        // is how we know it, and not the POSIX one, ran).
        let (result, now) = with_forced(Some(&spec), true, || {
            replace_over("fb-rename-legacy-held", true)
        });
        let err = result.expect_err("the legacy rename fails for an open target");
        assert_eq!(err.raw_os_error(), Some(5), "code {code}");
        assert_eq!(now, "OLD", "nothing replaced");
    }
}

#[test]
fn replace_does_not_fall_back_on_any_other_error() {
    for code in [5, 32, 112, 123] {
        let spec = format!("posix-rename={code}");
        let (result, now) = with_forced(Some(&spec), true, || {
            replace_over("fb-rename-nofallback", false)
        });
        let err = result.expect_err(&format!("code {code} must be returned, not retried"));
        assert_eq!(
            err.raw_os_error(),
            Some(code),
            "the forced error is the answer"
        );
        assert_eq!(now, "OLD", "the target is untouched");
    }
}

/// B6a: a WORKSPACE removal never takes the legacy fallback. When the
/// extended call is unknown (1, 50, 87) it refuses
/// (`WorkspaceRefusal::DeleteSemantics`) and the file, read-only or not, is
/// left exactly as it was: the legacy path would have to clear the
/// read-only attribute first, which changes it for every hard link.
#[test]
fn a_workspace_unlink_refuses_instead_of_falling_back() {
    for code in [1, 50, 87] {
        for readonly in [false, true] {
            let spec = format!("posix-unlink={code}");
            let tmp = TempDir::new("fb-workspace");
            let root = tmp.path().join("root");
            std::fs::create_dir_all(&root).unwrap();
            let file = root.join("f.txt");
            std::fs::write(&file, "bytes").unwrap();
            if readonly {
                let mut permissions = std::fs::metadata(&file).unwrap().permissions();
                permissions.set_readonly(true);
                std::fs::set_permissions(&file, permissions).unwrap();
            }
            let dir = WinDir::open_root(&root).unwrap();
            let result = with_forced(Some(&spec), true, || {
                dir.remove_file_for_workspace(OsStr::new("f.txt"))
            });
            let err = result.expect_err(&format!("code {code}: must refuse, not fall back"));
            let marker = err
                .get_ref()
                .and_then(|e| e.downcast_ref::<checkpoint_fs::WorkspaceRefusal>());
            assert_eq!(
                marker,
                Some(&checkpoint_fs::WorkspaceRefusal::DeleteSemantics(code)),
                "{err}"
            );
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "bytes");
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().readonly(),
                readonly,
                "code {code}: the attribute is untouched"
            );
            // Unforced, the same call deletes it, read-only or not.
            with_forced(None, true, || {
                dir.remove_file_for_workspace(OsStr::new("f.txt"))
            })
            .unwrap();
            assert!(!file.exists(), "code {code}: deleted once unforced");
        }
    }
}

/// Which processes hold a tree is asked of the volume. One that does not know
/// the question (or a Windows before it) refuses it, and the tree is then
/// neither held nor free, with a holder in it or without.
#[test]
fn a_volume_that_cannot_name_holders_cannot_tell() {
    use checkpoint_fs::{HolderAnswer, HolderOptions, RemovalCheck, WinRootedDir};
    let tmp = TempDir::new("fb-holders");
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub").join("f.txt"), "bytes").unwrap();
    let options = HolderOptions {
        retry: std::time::Duration::ZERO,
        ..HolderOptions::default()
    };
    for code in [1, 50, 87] {
        let spec = format!("process-ids={code}");
        let (full, removal) = with_forced(Some(&spec), true, || {
            let rooted = WinRootedDir::open(&root).unwrap();
            (rooted.holders(options), rooted.removal_blockers(options))
        });
        // Every entry asked is an entry without an answer: the two folders
        // and the file, which the removal check does not have to ask.
        match full {
            HolderAnswer::CannotTell(why) => assert_eq!(why.entries, 3, "{why:?}"),
            other => panic!("code {code}: {other:?}"),
        }
        match removal {
            RemovalCheck::CannotTell(why) => assert_eq!(why.entries, 2, "{why:?}"),
            other => panic!("code {code}: {other:?}"),
        }
    }
}

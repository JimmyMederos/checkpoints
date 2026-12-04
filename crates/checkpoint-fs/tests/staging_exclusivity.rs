//! Staging exclusivity / no-follow at the exact staging name.
//!
//! Killing tests for the `M3` mutation
//! ("plain create flags"): [`DirHandle::create_staging`] must create the
//! staging file O_CREAT|O_EXCL|O_NOFOLLOW relative to the pinned tmp
//! handle, so a pre-existing entry AT THE EXACT STAGING NAME can never be
//! truncated, overwritten, or written through:
//!
//! - (a) a REGULAR FILE already holding the name refuses typed
//!   (`EEXIST`-shaped) and keeps its bytes — never a silent truncate;
//! - (b) a SYMLINK planted at the name refuses via no-follow
//!   (`ELOOP`-shaped) and its target is NEVER written.
//!
//! Both cases use [`RootedDir::stage_named_publication`] with deterministic
//! names (the store layer mints `<label>-<pid>-<entropy>.tmp` itself), so
//! the collision is arranged before the call rather than raced into it.
//! Under the mutation — plain create flags without O_EXCL/O_NOFOLLOW —
//! case (a) silently truncates and case (b) writes through the link; both
//! tests turn RED.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::path::Path;

use checkpoint_fs::{PublishOptions, StdRootedDir};
use support::TempDir;

/// A deterministic single-component staging name in the store's own
/// vocabulary (`<label>-<pid hex>-<16 hex>.tmp`); the entropy part is
/// pinned so the test can pre-place the hostile entry at exactly this name.
const STAGING: &str = "blob-deadbeef-0123456789abcdef.tmp";

fn rooted(base: &TempDir) -> StdRootedDir {
    StdRootedDir::open(base.path()).expect("open root")
}

fn leftovers(tmp: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(tmp)
        .expect("tmp exists")
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// (a) A regular file already sitting at the exact staging name refuses the
/// stage TYPED (EEXIST-shaped) and is never truncated or overwritten.
#[test]
fn staging_refuses_a_regular_file_at_the_exact_name_and_never_truncates_it() {
    let base = TempDir::new("stage-exclusive-file");
    let root = rooted(&base);
    std::fs::create_dir_all(base.path().join("tmp")).unwrap();

    // The adversary pre-creates a regular file at exactly the staging name.
    let victim = base.path().join("tmp").join(STAGING);
    std::fs::write(&victim, b"pre-existing bytes").unwrap();

    let err = match root.stage_named_publication(
        "tmp",
        STAGING,
        b"hostile payload",
        PublishOptions::DURABLE,
    ) {
        Ok(_) => panic!("staging must refuse a pre-existing regular file at the name"),
        Err(err) => err,
    };

    // Typed refusal carrying the OS spelling (C8/P4) — not an Ok that
    // silently truncated the entry.
    assert_eq!(err.code, "EEXIST", "{err}");

    // The pre-existing bytes are whole: nothing was truncated or replaced.
    assert_eq!(
        std::fs::read(&victim).unwrap(),
        b"pre-existing bytes",
        "the existing file was clobbered"
    );

    // No staged holder escaped either: tmp/ holds only the planted file.
    assert_eq!(
        leftovers(&base.path().join("tmp")),
        vec![STAGING.to_string()]
    );
}

/// (b) A symlink planted at the exact staging name fails via NO-FOLLOW
/// (ELOOP-shaped) and its target is never written through.
#[cfg(unix)]
#[test]
fn staging_refuses_a_symlink_at_the_exact_name_and_never_writes_the_target() {
    use std::os::unix::fs::symlink;

    let base = TempDir::new("stage-exclusive-link");
    let root = rooted(&base);
    std::fs::create_dir_all(base.path().join("tmp")).unwrap();

    // The link target lives OUTSIDE the tree entirely: if the create
    // followed the link, the "staged" bytes would land out of root.
    let outside = TempDir::new("stage-exclusive-outside");
    std::fs::write(outside.path().join("sentinel"), b"untouched").unwrap();
    let target = outside.path().join("escape-target");
    std::fs::write(&target, b"original").unwrap();

    symlink(&target, base.path().join("tmp").join(STAGING)).unwrap();

    let err = match root.stage_named_publication(
        "tmp",
        STAGING,
        b"through-the-link",
        PublishOptions::DURABLE,
    ) {
        Ok(_) => panic!("staging must refuse a symlink at the name (no-follow)"),
        Err(err) => err,
    };

    // Typed refusal, never a follow. The exclusive create answers
    // EEXIST-shaped for ANY pre-existing entry at the name (including a
    // link); when a link is planted in the check-to-use window instead,
    // the O_NOFOLLOW open refuses ELOOP-shaped. Both spellings are the
    // same guard firing; neither ever writes through the link.
    assert!(
        err.code == "EEXIST" || err.code == "ELOOP",
        "expected an exclusivity/no-follow refusal, got {err}"
    );

    // The link target holds its original bytes: nothing was written through.
    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"original",
        "bytes were written THROUGH the planted link"
    );
    // And nothing new appeared beside the sentinel in the outside dir.
    // Directory order is the filesystem's own, so compare sorted names.
    let mut outside_entries: Vec<String> = std::fs::read_dir(outside.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    outside_entries.sort();
    assert_eq!(
        outside_entries,
        vec!["escape-target".to_string(), "sentinel".to_string()]
    );
}

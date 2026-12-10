//! Hostile suite for the effect primitives: no-follow `create_symlink`
//! (with unlink-for-replace) and `chmod`.
//!
//! These are the effects the scratch materializer (checkpoint-reconcile)
//! applies under a plan. The laws under test (FS-THREAT-MODEL):
//!
//! - a link is created/unlinked AS A LINK, never followed
//! - no effect ever acts THROUGH a symlinked parent or terminal (C3);
//! - a link TARGET may point anywhere — only traversal is contained (A5);
//! - chmod applies through a no-follow handle and is masked to 0o7777
//!   (MODE_MASK);
//! - races (A3) end in a legal outcome: success, absent, or a typed
//!   refusal — never a follow, never a panic, never a touched target
//!   outside the root.
//!
//! Every case runs against BOTH Linux backends (std `/proc/self/fd` and
//! cap-std), each over a FRESH root dir so bodies need not be idempotent.
//! Fixtures are tempdirs; the "outside" tree lives beside the root inside
//! the same tempdir and carries sentinel modes/bytes.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use checkpoint_fs::CapRootedDir;
use checkpoint_fs::{EntryKind, StdRootedDir, SymlinkOutcome, MODE_MASK};

/// The backends a race runs against: cap-std is the Linux comparison
/// backend, so macOS runs the descriptor backend alone.
#[cfg(target_os = "linux")]
const CAP_TOO: &[bool] = &[false, true];
#[cfg(not(target_os = "linux"))]
const CAP_TOO: &[bool] = &[false];
use support::TempDir;

/// Run `$body` twice, once per backend, with `$rooted` over a FRESH root
/// (`$tmp/{root-std,root-cap}`, created here), `$root` its path, and
/// `$base` the tempdir for shared "outside" fixtures.
macro_rules! for_both_backends {
    ($tmp:expr, |$rooted:ident, $root:ident, $base:ident| $body:block) => {{
        let $base = $tmp.path();
        {
            let $root = $tmp.path().join("root-std");
            std::fs::create_dir_all(&$root).unwrap();
            let $rooted = StdRootedDir::open(&$root).expect("std backend opens root");
            $body
        }
        #[cfg(target_os = "linux")]
        {
            let $root = $tmp.path().join("root-cap");
            std::fs::create_dir_all(&$root).unwrap();
            let $rooted = CapRootedDir::open(&$root).expect("cap backend opens root");
            $body
        }
    }};
}

fn mode_of(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & MODE_MASK
}

// ------------------------------------------------------- create/replace law

#[test]
fn create_symlink_creates_and_reports_created() {
    let tmp = TempDir::new("link-create");
    for_both_backends!(tmp, |rooted, root, _base| {
        let outcome = rooted.create_symlink("fresh", "target-file").unwrap();
        assert_eq!(outcome, SymlinkOutcome::Created);
        assert_eq!(
            std::fs::read_link(root.join("fresh")).unwrap(),
            Path::new("target-file")
        );
        let meta = rooted.metadata("fresh").unwrap().unwrap();
        assert_eq!(meta.kind, EntryKind::Symlink);
    });
}

#[test]
fn create_symlink_replaces_file_and_link_without_following() {
    let tmp = TempDir::new("link-replace");
    for_both_backends!(tmp, |rooted, root, base| {
        // Outside sentinel the planted link points at: replacement must
        // unlink the LINK, never touch the target.
        let outside = base.join("outside-sentinel");
        std::fs::write(&outside, b"sentinel").unwrap();

        std::fs::write(root.join("victim-file"), b"old").unwrap();
        let outcome = rooted.create_symlink("victim-file", "new-target").unwrap();
        assert_eq!(
            outcome,
            SymlinkOutcome::Replaced {
                replaced: EntryKind::File
            }
        );
        assert_eq!(
            std::fs::read_link(root.join("victim-file")).unwrap(),
            Path::new("new-target")
        );

        std::os::unix::fs::symlink(&outside, root.join("victim-link")).unwrap();
        let outcome = rooted
            .create_symlink("victim-link", outside.to_str().unwrap())
            .unwrap();
        assert_eq!(
            outcome,
            SymlinkOutcome::Replaced {
                replaced: EntryKind::Symlink
            }
        );
        // The outside target survived: the link was unlinked as a link.
        assert_eq!(std::fs::read(&outside).unwrap(), b"sentinel");
    });
}

#[test]
fn create_symlink_refuses_to_replace_a_directory() {
    let tmp = TempDir::new("link-replace-dir");
    for_both_backends!(tmp, |rooted, root, _base| {
        std::fs::create_dir(root.join("victim-dir")).unwrap();
        std::fs::write(root.join("victim-dir/kept"), b"kept").unwrap();
        let err = rooted
            .create_symlink("victim-dir", "target")
            .expect_err("a directory is never removed by link replacement");
        assert_eq!(err.code, "fs/type-mismatch");
        assert!(root.join("victim-dir/kept").exists());
    });
}

#[test]
fn create_symlink_refuses_absent_parent_and_symlinked_parent() {
    let tmp = TempDir::new("link-parent");
    for_both_backends!(tmp, |rooted, root, base| {
        let outside_dir = base.join("outside-dir");
        std::fs::create_dir_all(&outside_dir).unwrap();

        // Absent parent: typed NotFound (plans create parents explicitly).
        let err = rooted
            .create_symlink("no/such/parent/link", "target")
            .expect_err("absent parent refuses");
        assert_eq!(err.kind, checkpoint_format::ErrorKind::Io);

        // Symlinked parent: the effect must not act THROUGH the link.
        std::os::unix::fs::symlink(&outside_dir, root.join("hop")).unwrap();
        let err = rooted
            .create_symlink("hop/planted", "target")
            .expect_err("symlinked parent refuses");
        assert_eq!(err.code, "fs/type-mismatch", "got {err:?}");
        assert!(
            !outside_dir.join("planted").exists(),
            "escape through parent"
        );
    });
}

#[test]
fn link_target_outside_root_is_allowed_but_never_traversed() {
    let tmp = TempDir::new("link-out");
    for_both_backends!(tmp, |rooted, root, _base| {
        // A5: links may point anywhere; only traversal is contained.
        let outcome = rooted.create_symlink("points-out", "/etc/passwd").unwrap();
        assert_eq!(outcome, SymlinkOutcome::Created);
        assert_eq!(
            std::fs::read_link(root.join("points-out")).unwrap(),
            Path::new("/etc/passwd")
        );
        // Traversal containment: reading THROUGH the link refuses typed.
        let err = rooted
            .read_file_bounded("points-out", checkpoint_fs::ByteBudget::FILES_CONTENT)
            .expect_err("reading through a terminal link refuses");
        assert_eq!(err.code, "fs/type-mismatch");
        // `..`-shaped and relative targets are stored verbatim, too.
        rooted.create_symlink("dotdot", "../../escape").unwrap();
        assert_eq!(
            std::fs::read_link(root.join("dotdot")).unwrap(),
            Path::new("../../escape")
        );
    });
}

#[test]
fn symlink_replacement_race_never_follows_and_never_panics() {
    let tmp = TempDir::new("link-race");
    let outside = tmp.path().join("outside");
    std::fs::write(&outside, b"sentinel").unwrap();

    for &cap in CAP_TOO {
        let root_path = tmp.path().join(if cap { "root-cap" } else { "root-std" });
        std::fs::create_dir_all(&root_path).unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let attacker = s.spawn(|| {
                let victim = root_path.join("victim");
                let mut flip = false;
                while !stop.load(Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&victim);
                    if flip {
                        let _ = std::os::unix::fs::symlink(&outside, &victim);
                    } else {
                        let _ = std::fs::write(&victim, b"plain");
                    }
                    flip = !flip;
                }
            });

            // One race outcome, either backend. Legal outcomes: success, or
            // a typed race refusal (EEXIST plant in the unlink→create
            // window, vanished names mid-swap). Illegal: a follow-through,
            // a panic, or a replaced directory.
            let judge = |outcome: Result<SymlinkOutcome, checkpoint_format::CheckpointError>,
                         creates: &mut u64,
                         replaces: &mut u64| match outcome {
                Ok(SymlinkOutcome::Created) => *creates += 1,
                Ok(SymlinkOutcome::Replaced { replaced }) => {
                    assert_ne!(replaced, EntryKind::Dir);
                    *replaces += 1;
                }
                Err(e) => assert!(
                    e.kind == checkpoint_format::ErrorKind::Io || e.code == "fs/type-mismatch",
                    "illegal outcome: {e:?}"
                ),
            };

            // Race for 400 ms, then keep going until the first success (up to
            // 10 s): a heavily loaded machine may not schedule one winning
            // interleaving inside the short window, and the liveness check
            // below must not fail for that alone.
            let deadline = Instant::now() + Duration::from_millis(400);
            let give_up = Instant::now() + Duration::from_secs(10);
            let mut creates = 0u64;
            let mut replaces = 0u64;
            while Instant::now() < deadline || (creates + replaces == 0 && Instant::now() < give_up)
            {
                if cap {
                    #[cfg(target_os = "linux")]
                    let rooted = CapRootedDir::open(&root_path).unwrap();
                    #[cfg(not(target_os = "linux"))]
                    let rooted = StdRootedDir::open(&root_path).unwrap();
                    judge(
                        rooted.create_symlink("victim", "planned-target"),
                        &mut creates,
                        &mut replaces,
                    );
                } else {
                    let rooted = StdRootedDir::open(&root_path).unwrap();
                    judge(
                        rooted.create_symlink("victim", "planned-target"),
                        &mut creates,
                        &mut replaces,
                    );
                }
            }
            stop.store(true, Ordering::Relaxed);
            attacker.join().unwrap();
            assert!(creates + replaces > 0, "the race never succeeded once");
        });
    }
    // The outside sentinel was never followed or modified.
    assert_eq!(std::fs::read(&outside).unwrap(), b"sentinel");
}

// ------------------------------------------------------------------ chmod

#[test]
fn chmod_applies_masked_mode() {
    let tmp = TempDir::new("chmod-basic");
    for_both_backends!(tmp, |rooted, root, _base| {
        let file = root.join("script");
        std::fs::write(&file, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        rooted.chmod("script", 0o755).unwrap().unwrap();
        assert_eq!(mode_of(&file), 0o755);

        // Mode masking: bits outside 0o7777 (file-type bits in a raw
        // st_mode) are stripped inside the fs layer.
        rooted.chmod("script", 0o120644).unwrap().unwrap();
        assert_eq!(mode_of(&file), 0o644);

        // The mask keeps setuid/setgid/sticky: the same mask is applied
        // on capture, and mirroring it exactly is the contract.
        rooted.chmod("script", 0o4750).unwrap().unwrap();
        assert_eq!(mode_of(&file), 0o4750);

        // Absent is an answer (C8).
        assert_eq!(rooted.chmod("absent", 0o755).unwrap(), None);
    });
}

#[test]
fn chmod_refuses_terminal_symlink_and_never_chmods_through() {
    let tmp = TempDir::new("chmod-link");
    for_both_backends!(tmp, |rooted, root, base| {
        let outside = base.join("outside-target");
        std::fs::write(&outside, b"sentinel").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();

        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let err = rooted
            .chmod("link", 0o777)
            .expect_err("chmod through a symlink refuses");
        assert_eq!(err.code, "fs/type-mismatch");
        assert_eq!(mode_of(&outside), 0o600, "the target was chmodded through");

        // A symlinked PARENT refuses the same way.
        let outside_dir = base.join("outside-dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("inner"), b"x").unwrap();
        std::fs::set_permissions(
            outside_dir.join("inner"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_dir, root.join("hop")).unwrap();
        let err = rooted
            .chmod("hop/inner", 0o777)
            .expect_err("chmod through a symlinked parent refuses");
        assert_eq!(err.code, "fs/type-mismatch", "got {err:?}");
        assert_eq!(mode_of(&outside_dir.join("inner")), 0o600);

        // Directories are not chmod targets here (the materializer chmods
        // regular files only).
        std::fs::create_dir(root.join("dir")).unwrap();
        let err = rooted.chmod("dir", 0o755).expect_err("dir refuses");
        assert_eq!(err.code, "fs/type-mismatch");
    });
}

#[test]
fn chmod_swap_race_never_chmods_the_outside_target() {
    let tmp = TempDir::new("chmod-race");
    let outside = tmp.path().join("outside");
    std::fs::write(&outside, b"sentinel").unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();

    for &cap in CAP_TOO {
        let root_path = tmp.path().join(if cap { "root-cap" } else { "root-std" });
        std::fs::create_dir_all(&root_path).unwrap();
        let victim = root_path.join("victim");
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let attacker = s.spawn(|| {
                let mut flip = false;
                while !stop.load(Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&victim);
                    if flip {
                        let _ = std::os::unix::fs::symlink(&outside, &victim);
                    } else {
                        let _ = std::fs::write(&victim, b"plain");
                    }
                    flip = !flip;
                }
            });

            // Same window rule as the symlink race above.
            let deadline = Instant::now() + Duration::from_millis(400);
            let give_up = Instant::now() + Duration::from_secs(10);
            let mut applied = 0u64;
            while Instant::now() < deadline || (applied == 0 && Instant::now() < give_up) {
                if cap {
                    #[cfg(target_os = "linux")]
                    let rooted = CapRootedDir::open(&root_path).unwrap();
                    #[cfg(not(target_os = "linux"))]
                    let rooted = StdRootedDir::open(&root_path).unwrap();
                    match rooted.chmod("victim", 0o777) {
                        Ok(Some(())) => applied += 1,
                        Ok(None) => {} // vanished mid-race: absent is an answer
                        Err(e) => assert!(
                            e.code == "fs/type-mismatch"
                                || e.kind == checkpoint_format::ErrorKind::Io,
                            "illegal outcome: {e:?}"
                        ),
                    }
                } else {
                    let rooted = StdRootedDir::open(&root_path).unwrap();
                    match rooted.chmod("victim", 0o777) {
                        Ok(Some(())) => applied += 1,
                        Ok(None) => {}
                        Err(e) => assert!(
                            e.code == "fs/type-mismatch"
                                || e.kind == checkpoint_format::ErrorKind::Io,
                            "illegal outcome: {e:?}"
                        ),
                    }
                }
            }
            stop.store(true, Ordering::Relaxed);
            attacker.join().unwrap();
            assert!(applied > 0, "the race never applied once");
        });
    }
    // The one outcome that must never happen: the outside target's mode
    // changed through the planted link.
    assert_eq!(mode_of(&outside), 0o600, "chmod escaped through a symlink");
}

// ----------------------------------------------------------------- journal

#[test]
fn journal_line_role_is_registered_at_16_mib() {
    // Threat-model §8 journal row, added for the lane gap: the role
    // exists with the calibrated 16 MiB number (lane; rows embed full
    // before/after head-state snapshots) and the same
    // role name checkpoint-history's local constant used, so the move was
    // a pure constant swap.
    assert_eq!(checkpoint_fs::ByteBudget::JOURNAL_LINE.role, "journal-line");
    assert_eq!(
        checkpoint_fs::ByteBudget::JOURNAL_LINE.bytes,
        16 * 1024 * 1024
    );
}

// ------------------------------------------------------- entry identity law

/// `entry_file_id` names the entry itself, of any kind: a link is its own
/// entry, never its target, and two names of one inode are one entry.
#[test]
fn entry_file_id_names_a_link_itself_and_not_its_target() {
    let tmp = TempDir::new("entry-id");
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join("dir")).unwrap();
    std::fs::write(root.join("target"), b"bytes").unwrap();
    std::fs::hard_link(root.join("target"), root.join("alias")).unwrap();
    std::os::unix::fs::symlink("target", root.join("link")).unwrap();
    let rooted = StdRootedDir::open(&root).unwrap();
    let id = |rel: &str| rooted.entry_file_id(rel).unwrap();

    let target = id("target").expect("file has an identity");
    let link = id("link").expect("link has an identity");
    let dir = id("dir").expect("directory has an identity");
    assert_ne!(link, target, "the link was followed");
    assert_ne!(dir, target);
    assert_eq!(id("alias"), Some(target));
    let opened = std::fs::File::open(root.join("target")).unwrap();
    assert_eq!(checkpoint_fs::file_id(&opened).unwrap(), target);
    assert_eq!(id("absent"), None);
    assert_eq!(id("dir/absent"), None);
}

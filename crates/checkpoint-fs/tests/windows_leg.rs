//! Windows execution leg for the `windows-sys` containment backend
//! (the Windows backend is meant to be EXECUTED, not just compiled; the CI
//! `test-windows` job runs it).
//!
//! The same laws as the Linux torture/link-mode suites, adapted to the
//! win32 surface (FS-THREAT-MODEL §5 P2, A3/A5/A7; C2/C3/C5/C8; R2/R5):
//!
//! - every lookup is handle-relative and no-follow: a symlink/junction at
//!   ANY component — terminal or parent — is a typed refusal, never a
//!   traversal (asserted with an outside sentinel that must stay untouched);
//! - link targets may point anywhere (A5): stored verbatim, never followed;
//! - chmod maps to the read-only attribute through a no-follow handle and
//!   never touches a link's target;
//! - durable publication works; `dir_synced` is honestly `false` (R5);
//! - absent is an answer (C8); hostile path strings refuse before any
//!   syscall (C5).
//!
//! Symlink creation on stock Windows requires privilege or developer mode
//! (a platform limit).
//! Where a planted link cannot be created this suite prints a LOUD skip
//! line and still runs the whole non-link subset — the transcript records
//! exactly which legs executed. A skip is never silent and never a pass.

#![cfg(windows)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use checkpoint_fs::{ByteBudget, EntryKind, PublishOptions, SymlinkOutcome, WinRootedDir};

mod support;
use support::TempDir;

/// Create a fixture symlink, or report the win32 privilege limit LOUDLY.
/// Returns false only when the OS refused for privilege reasons; any other
/// failure panics (a broken fixture is a broken test, not a skip).
fn plant_link(target: &std::path::Path, link: &std::path::Path) -> bool {
    match std::os::windows::fs::symlink_file(target, link) {
        Ok(()) => true,
        Err(e) if e.raw_os_error() == Some(1314) => {
            eprintln!(
                "SKIP-LOUD: ERROR_PRIVILEGE_NOT_HELD — symlink fixtures unavailable on this \
                 machine (no developer mode / SeCreateSymbolicLinkPrivilege); link legs skipped, \
                 every non-link leg still executed"
            );
            false
        }
        Err(e) => panic!("fixture symlink failed for {link:?}: {e:?}"),
    }
}

#[test]
fn windows_backend_roundtrip_and_publication() {
    let tmp = TempDir::new("win-roundtrip");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    // Witness + revalidation (R2).
    assert_eq!(rooted.identity(), rooted.identity());
    rooted.revalidate().unwrap();

    // Durable publication; dir_synced is the honest win32 false (R5).
    let outcome = rooted
        .durable_write("a/b/c.txt", b"content", PublishOptions::DURABLE)
        .unwrap();
    assert!(!outcome.dir_synced);
    let bytes = rooted
        .read_file_bounded("a/b/c.txt", ByteBudget::FILES_CONTENT)
        .unwrap()
        .unwrap();
    assert_eq!(bytes, b"content");

    // Enumeration sees the entry (R3).
    let entries = rooted.read_dir("a/b").unwrap().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "c.txt");
    assert_eq!(entries[0].kind, EntryKind::File);

    // Metadata is lstat-shaped; absent is an answer (C8).
    assert_eq!(
        rooted.metadata("a/b/c.txt").unwrap().unwrap().kind,
        EntryKind::File
    );
    assert_eq!(rooted.metadata("a/b/absent").unwrap(), None);

    // Hostile strings refuse before any syscall (C5/A7).
    for bad in ["../escape", "/abs", "a\\b", "C:/x", "con", "trailing."] {
        let err = rooted.metadata(bad).expect_err("must refuse");
        assert_eq!(err.code, "fs/path-invalid", "for {bad:?}");
    }
}

#[test]
fn windows_backend_containment_and_effects() {
    let tmp = TempDir::new("win-contain");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let outside = tmp.path().join("outside.txt");
    std::fs::write(&outside, b"OUTSIDE-SENTINEL").unwrap();
    let outside_dir = tmp.path().join("outside-dir");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("inner.txt"), b"INNER-SENTINEL").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    rooted
        .durable_write("plain.txt", b"plain", PublishOptions::ATOMIC_ONLY)
        .unwrap();

    // ---- chmod: read-only surface through a no-follow handle ----
    rooted.chmod("plain.txt", 0o444).unwrap().unwrap();
    assert!(std::fs::symlink_metadata(root_path.join("plain.txt"))
        .unwrap()
        .permissions()
        .readonly());
    rooted.chmod("plain.txt", 0o644).unwrap().unwrap();
    assert!(!std::fs::symlink_metadata(root_path.join("plain.txt"))
        .unwrap()
        .permissions()
        .readonly());
    // chmod of a directory and of an absent path.
    std::fs::create_dir(root_path.join("dir")).unwrap();
    let err = rooted.chmod("dir", 0o755).expect_err("dir refuses");
    assert_eq!(err.code, "fs/type-mismatch");
    assert_eq!(rooted.chmod("absent", 0o644).unwrap(), None);

    // ---- link effects (skip-loud if the OS refuses unprivileged links) ----
    if plant_link(&outside, &root_path.join("points-out")) {
        // A5: target outside the root is stored verbatim...
        let meta = rooted.metadata("points-out").unwrap().unwrap();
        assert_eq!(meta.kind, EntryKind::Symlink);
        // ...but traversal through it is contained (C3).
        let err = rooted
            .read_file_bounded("points-out", ByteBudget::FILES_CONTENT)
            .expect_err("terminal link refuses");
        assert_eq!(err.code, "fs/type-mismatch", "got {err:?}");

        // chmod refuses the terminal link and never touches the target.
        let err = rooted
            .chmod("points-out", 0o444)
            .expect_err("chmod through link");
        assert_eq!(err.code, "fs/type-mismatch");
        assert!(
            !std::fs::symlink_metadata(&outside)
                .unwrap()
                .permissions()
                .readonly(),
            "chmod escaped through the link"
        );

        // Symlinked parent: no effect acts THROUGH it.
        assert!(plant_link(&outside_dir, &root_path.join("hop")));
        let err = rooted
            .create_symlink("hop/planted", "whatever")
            .expect_err("symlinked parent refuses");
        assert_eq!(err.code, "fs/type-mismatch", "got {err:?}");
        assert!(!outside_dir.join("planted").exists());
        let err = rooted
            .read_file_bounded("hop/inner.txt", ByteBudget::FILES_CONTENT)
            .expect_err("read through symlinked parent refuses");
        assert_eq!(err.code, "fs/type-mismatch", "got {err:?}");
        assert_eq!(
            std::fs::read(outside_dir.join("inner.txt")).unwrap(),
            b"INNER-SENTINEL"
        );

        // create_symlink: Created / Replaced / dir-refusal.
        let outcome = rooted.create_symlink("fresh", "some-target").unwrap();
        assert_eq!(outcome, SymlinkOutcome::Created);
        assert_eq!(
            std::fs::read_link(root_path.join("fresh")).unwrap(),
            std::path::Path::new("some-target")
        );
        let outcome = rooted.create_symlink("plain.txt", "new-target").unwrap();
        assert_eq!(
            outcome,
            SymlinkOutcome::Replaced {
                replaced: EntryKind::File
            }
        );
        let err = rooted
            .create_symlink("dir", "target")
            .expect_err("dir refuses");
        assert_eq!(err.code, "fs/type-mismatch");
        assert!(root_path.join("dir").is_dir());

        // A link whose target points outside is created and never followed.
        rooted
            .create_symlink("escape-link", outside.to_str().unwrap())
            .unwrap();
        let err = rooted
            .read_file_bounded("escape-link", ByteBudget::FILES_CONTENT)
            .expect_err("escape link traversal refuses");
        assert_eq!(err.code, "fs/type-mismatch");
        assert_eq!(std::fs::read(&outside).unwrap(), b"OUTSIDE-SENTINEL");
    }
}

#[test]
fn windows_backend_replacement_race_never_follows() {
    let tmp = TempDir::new("win-race");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let outside = tmp.path().join("outside");
    std::fs::write(&outside, b"sentinel").unwrap();
    if !plant_link(&outside, &root_path.join("probe")) {
        return; // skip-loud already printed; non-link legs ran in the other tests
    }
    let _ = std::fs::remove_file(root_path.join("probe"));

    let stop = AtomicBool::new(false);
    let victim = root_path.join("victim");
    std::thread::scope(|s| {
        let stop = &stop;
        let outside = &outside;
        let victim = victim.as_path();
        let attacker = s.spawn(move || {
            let mut flip = false;
            while !stop.load(Ordering::Relaxed) {
                let _ = std::fs::remove_file(victim);
                if flip {
                    if std::os::windows::fs::symlink_file(outside, victim).is_err() {
                        let _ = std::fs::write(victim, b"plain");
                    }
                } else {
                    let _ = std::fs::write(victim, b"plain");
                }
                flip = !flip;
            }
        });
        let deadline = Instant::now() + Duration::from_millis(400);
        let mut applied = 0u64;
        while Instant::now() < deadline {
            let rooted = WinRootedDir::open(&root_path).unwrap();
            match rooted.chmod("victim", 0o644) {
                Ok(Some(())) => applied += 1,
                Ok(None) => {}
                Err(e) => assert!(
                    e.code == "fs/type-mismatch" || e.kind == checkpoint_format::ErrorKind::Io,
                    "illegal outcome: {e:?}"
                ),
            }
        }
        stop.store(true, Ordering::Relaxed);
        attacker.join().unwrap();
        assert!(applied > 0, "the race never applied once");
    });
    assert!(
        !std::fs::symlink_metadata(&outside)
            .unwrap()
            .permissions()
            .readonly(),
        "chmod escaped through a planted link"
    );
}

/// A link whose target is an existing DIRECTORY must be created with the
/// directory flag, or win32 makes a file-kind link that does not traverse.
#[test]
fn symlink_to_an_existing_directory_is_a_directory_link() {
    let tmp = TempDir::new("win-dirlink");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("real-dir")).unwrap();
    std::fs::write(root_path.join("real-dir").join("inner.txt"), b"inner").unwrap();
    std::fs::create_dir_all(root_path.join("nested")).unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    // Probe privilege with a throwaway file link; skip LOUDLY like the rest.
    if !plant_link(
        std::path::Path::new("probe-target"),
        &root_path.join("probe"),
    ) {
        return;
    }

    // Bare one-component target (resolved through the handle).
    rooted.create_symlink("dir-link", "real-dir").unwrap();
    assert!(
        std::fs::metadata(root_path.join("dir-link"))
            .unwrap()
            .is_dir(),
        "a link to a directory must traverse as a directory"
    );
    assert_eq!(
        std::fs::read(root_path.join("dir-link").join("inner.txt")).unwrap(),
        b"inner"
    );

    // `..`-relative target (resolved against the link's parent directory).
    rooted
        .create_symlink("nested/up-link", "..\\real-dir")
        .unwrap();
    assert!(std::fs::metadata(root_path.join("nested").join("up-link"))
        .unwrap()
        .is_dir());
}

/// The no-cross-mount open on Windows is the no-reparse open: a junction (the
/// reparse point a volume mount point is made of) is refused where a real
/// directory is entered, and nothing behind it is touched. Junctions need no
/// privilege (`mklink /J`); if even that fails the skip is loud.
#[test]
fn the_no_cross_mount_open_refuses_a_junction_and_enters_a_real_directory() {
    let tmp = TempDir::new("win-noxdev");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("real")).unwrap();
    let outside_dir = tmp.path().join("outside-dir");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("inner.txt"), b"INNER-SENTINEL").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    rooted.open_child_root_no_xdev("real").unwrap();

    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(root_path.join("jct"))
        .arg(&outside_dir)
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !made {
        eprintln!("SKIP-LOUD: could not create a junction; the junction leg was not executed");
        return;
    }
    rooted
        .open_child_root_no_xdev("jct")
        .err()
        .expect("a junction is refused, never entered");
    assert_eq!(
        std::fs::read(outside_dir.join("inner.txt")).unwrap(),
        b"INNER-SENTINEL"
    );
}

/// The store lock's guard file is claimed with `create_file_exclusive_durable`
/// and then described through the handle that created it. A creation handle
/// without `FILE_READ_ATTRIBUTES` made `File::metadata` fail with
/// ERROR_ACCESS_DENIED, so every store write refused (`EACCES`, "inspect
/// exclusive file") on Windows.
#[test]
fn an_exclusive_claim_can_describe_the_file_it_just_created() {
    let tmp = TempDir::new("win-exclusive-claim");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    let _witness = rooted
        .create_file_exclusive_durable("lock.guard", b"abc")
        .expect("the claim must succeed")
        .expect("the name was absent, so the claim is ours");
    // A second claim of the same name loses, as an answer and not an error.
    assert!(rooted
        .create_file_exclusive_durable("lock.guard", b"abc")
        .unwrap()
        .is_none());
}

/// A name that is unlinked while another handle to the file is open must be
/// GONE (as on POSIX), not "delete pending". With the legacy delete-on-close
/// disposition the name stayed listed but un-openable (ERROR_ACCESS_DENIED)
/// until the last handle closed, so pack merge, GC and restore saw a file
/// that existed and could not be read or recreated. The disposition now asks
/// for POSIX semantics, so the open handle keeps its bytes and the name is
/// free at once.
#[test]
fn unlinking_a_file_that_is_open_frees_the_name_at_once() {
    let tmp = TempDir::new("win-unlink-open");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    rooted
        .durable_write("p.bin", b"old bytes", PublishOptions::DURABLE)
        .unwrap();

    // std opens with FILE_SHARE_DELETE, like every well-behaved reader.
    let mut held = std::fs::File::open(root_path.join("p.bin")).unwrap();
    rooted.remove_entry("p.bin").expect("unlink while open");

    assert!(
        rooted.metadata("p.bin").unwrap().is_none(),
        "the name must be absent, not delete-pending"
    );
    assert!(rooted.open_regular_file("p.bin").unwrap().is_none());
    // The name is free to be recreated immediately.
    rooted
        .durable_write("p.bin", b"new bytes", PublishOptions::DURABLE)
        .expect("recreate over the freed name");
    assert_eq!(
        rooted
            .read_file_bounded("p.bin", ByteBudget::FILES_CONTENT)
            .unwrap()
            .unwrap(),
        b"new bytes"
    );
    // The open handle still reads the unlinked file's bytes.
    let mut seen = String::new();
    std::io::Read::read_to_string(&mut held, &mut seen).unwrap();
    assert_eq!(seen, "old bytes");
}

/// Another process that opened the file WITHOUT share-delete makes the unlink
/// fail, and the file is left whole: never half-removed.
#[test]
fn unlinking_a_file_held_without_share_delete_fails_and_leaves_it_whole() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("win-unlink-held");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    rooted
        .durable_write("p.bin", b"keep me", PublishOptions::DURABLE)
        .unwrap();

    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE, no delete
        .open(root_path.join("p.bin"))
        .unwrap();
    let error = rooted
        .remove_entry("p.bin")
        .expect_err("a file held without share-delete must not be unlinked");
    assert_eq!(error.code, "EACCES", "{error:?}");
    drop(held);
    assert_eq!(
        rooted
            .read_file_bounded("p.bin", ByteBudget::FILES_CONTENT)
            .unwrap()
            .unwrap(),
        b"keep me"
    );
    // And once the holder lets go, the unlink goes through.
    rooted.remove_entry("p.bin").unwrap();
    assert!(rooted.metadata("p.bin").unwrap().is_none());
}

/// F3 of the PR #3 review, against the real volume. NTFS decides which names
/// are one file by its `$UpCase` table; this asks it. Every BMP character is
/// created as `q<c>` with its own spelling as the content; when the create
/// finds the name already taken, the content says which earlier character it
/// is the same file as. Every such pair NTFS pairs must also fold together
/// under `fold_for_ntfs`, or the planner would write two "different" names
/// into one file. (The fold may pair MORE than NTFS: that only refuses a
/// restore that would have worked.)
#[test]
fn every_pair_of_names_this_ntfs_volume_treats_as_one_folds_together() {
    use std::io::Write;
    let tmp = TempDir::new("ntfs-aliases");
    let dir = tmp.path().join("aliases");
    std::fs::create_dir_all(&dir).unwrap();
    let mut aliases: Vec<(char, char)> = Vec::new();
    let mut created = 0usize;
    for unit in 0x20u32..=0xFFFF {
        // Surrogates are not characters; the names NTFS refuses are skipped.
        let Some(c) = char::from_u32(unit) else {
            continue;
        };
        if checkpoint_fs::ntfs::unwritable_reason(&format!("q{c}")).is_some() {
            continue;
        }
        let path = dir.join(format!("q{c}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                write!(file, "{c}").unwrap();
                created += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let first = std::fs::read_to_string(&path).unwrap();
                let first = first.chars().next().expect("the file holds its creator");
                aliases.push((first, c));
            }
            Err(_) => {} // a name this volume refuses for another reason
        }
    }
    assert!(created > 60_000, "only {created} names were created");
    assert!(
        aliases.len() > 500,
        "NTFS paired only {} characters; the experiment did not run",
        aliases.len()
    );
    // The review's pair is among them on any volume with the standard table.
    assert!(aliases.contains(&('\u{3c3}', '\u{3a3}')) || aliases.contains(&('\u{3a3}', '\u{3c3}')));
    for (a, b) in aliases {
        assert_eq!(
            checkpoint_fs::ntfs::fold_for_ntfs(&format!("q{a}")),
            checkpoint_fs::ntfs::fold_for_ntfs(&format!("q{b}")),
            "NTFS treats {a:?} (U+{:04X}) and {b:?} (U+{:04X}) as one name; the fold keeps them apart",
            a as u32,
            b as u32
        );
    }
}

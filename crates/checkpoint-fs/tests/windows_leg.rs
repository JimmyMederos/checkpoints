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
// `set_readonly(false)` warns about Unix world-writability; this file is Windows-only.
#![allow(clippy::permissions_set_readonly_false)]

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

/// F1c of the PR #3 review: what the OS says about replacing a file, asked
/// without changing anything. Real attributes, real handles with real share
/// modes.
#[test]
fn the_replace_probe_reports_read_only_held_open_and_free_files_without_changing_them() {
    use checkpoint_fs::ReplaceProbe;
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("win-probe");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("sub")).unwrap();
    for name in [
        "free.txt",
        "ro.txt",
        "held.txt",
        "shared.txt",
        "sub/deep.txt",
    ] {
        std::fs::write(root_path.join(name), "bytes").unwrap();
    }
    let rooted = WinRootedDir::open(&root_path).unwrap();

    let mut permissions = std::fs::metadata(root_path.join("ro.txt"))
        .unwrap()
        .permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(root_path.join("ro.txt"), permissions).unwrap();
    // FILE_SHARE_READ only: no FILE_SHARE_DELETE, so a delete or replace fails.
    let _holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(root_path.join("held.txt"))
        .unwrap();
    // Everything shared, FILE_SHARE_DELETE included: a replace is fine.
    let _friendly = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(7)
        .open(root_path.join("shared.txt"))
        .unwrap();

    assert_eq!(
        rooted.probe_replace("free.txt").unwrap(),
        Some(ReplaceProbe::Free)
    );
    assert_eq!(
        rooted.probe_replace("sub/deep.txt").unwrap(),
        Some(ReplaceProbe::Free)
    );
    assert_eq!(
        rooted.probe_replace("ro.txt").unwrap(),
        Some(ReplaceProbe::ReadOnly)
    );
    assert_eq!(
        rooted.probe_replace("held.txt").unwrap(),
        Some(ReplaceProbe::HeldOpen)
    );
    assert_eq!(
        rooted.probe_replace("shared.txt").unwrap(),
        Some(ReplaceProbe::Free)
    );
    assert_eq!(
        rooted.probe_replace("sub").unwrap(),
        Some(ReplaceProbe::Free)
    );
    assert_eq!(rooted.probe_replace("absent.txt").unwrap(), None);
    assert_eq!(rooted.probe_replace("nodir/absent.txt").unwrap(), None);

    // Nothing was changed by asking: every file still holds its bytes, the
    // read-only attribute is still set, and the held file is still held.
    for name in [
        "free.txt",
        "ro.txt",
        "held.txt",
        "shared.txt",
        "sub/deep.txt",
    ] {
        assert_eq!(
            std::fs::read_to_string(root_path.join(name)).unwrap(),
            "bytes"
        );
    }
    assert!(std::fs::metadata(root_path.join("ro.txt"))
        .unwrap()
        .permissions()
        .readonly());
    assert_eq!(
        rooted.probe_replace("held.txt").unwrap(),
        Some(ReplaceProbe::HeldOpen)
    );

    // Clean up the attribute so the scratch tree can be removed.
    let mut permissions = std::fs::metadata(root_path.join("ro.txt"))
        .unwrap()
        .permissions();
    permissions.set_readonly(false);
    std::fs::set_permissions(root_path.join("ro.txt"), permissions).unwrap();
}

/// F1c/F4 of the PR #3 review. Replacing a file takes the name at once, as the
/// unlink does (W3): a program that holds the old file open and shares delete
/// (an editor, a scanner) keeps reading its bytes and does not stop the
/// restore. The legacy replace failed `EACCES` for any open handle.
#[test]
fn replacing_a_file_held_open_with_share_delete_succeeds_and_the_holder_keeps_its_bytes() {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("win-replace-shared");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("target.txt"), "OLD").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    let mut holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(7) // read, write, delete shared
        .open(root_path.join("target.txt"))
        .unwrap();

    rooted
        .durable_write("target.txt", b"NEW", PublishOptions::DURABLE)
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(root_path.join("target.txt")).unwrap(),
        "NEW"
    );
    let mut kept = String::new();
    holder.read_to_string(&mut kept).unwrap();
    assert_eq!(kept, "OLD", "the holder keeps the bytes it opened");
}

/// The other half: a holder that does NOT share delete still stops the
/// replace, with nothing changed (the old file whole, no staging litter).
#[test]
fn replacing_a_file_held_open_without_share_delete_fails_and_leaves_it_whole() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("win-replace-held");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("target.txt"), "OLD").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    let _holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3) // read and write shared, NOT delete
        .open(root_path.join("target.txt"))
        .unwrap();

    let err = rooted
        .durable_write("target.txt", b"NEW", PublishOptions::DURABLE)
        .unwrap_err();
    assert_eq!(err.code, "EACCES", "{err:?}");
    assert_eq!(
        std::fs::read_to_string(root_path.join("target.txt")).unwrap(),
        "OLD"
    );
    let litter: Vec<String> = std::fs::read_dir(&root_path)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        litter,
        vec!["target.txt"],
        "no staging file may be left behind"
    );
}

/// A rename that is not allowed to replace never does: the name is taken, so
/// it fails `AlreadyExists` and both files are whole (the engine publishes
/// quarantine and pack names this way).
#[test]
fn a_rename_that_may_not_replace_leaves_an_existing_name_alone() {
    let tmp = TempDir::new("win-rename-noreplace");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("from.txt"), "FROM").unwrap();
    std::fs::write(root_path.join("to.txt"), "TO").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    let err = rooted.rename_noreplace("from.txt", "to.txt").unwrap_err();
    assert_eq!(err.code, "EEXIST", "{err:?}");
    assert_eq!(
        std::fs::read_to_string(root_path.join("from.txt")).unwrap(),
        "FROM"
    );
    assert_eq!(
        std::fs::read_to_string(root_path.join("to.txt")).unwrap(),
        "TO"
    );
    rooted.rename_noreplace("from.txt", "new.txt").unwrap();
    assert_eq!(
        std::fs::read_to_string(root_path.join("new.txt")).unwrap(),
        "FROM"
    );
    assert!(!root_path.join("from.txt").exists());
}

/// F2 of the PR #3 review: a name NTFS cannot create is `EINVAL` from the
/// backend, not `UNKNOWN: rename failed`.
#[test]
fn a_rename_to_a_name_ntfs_refuses_reports_einval_not_unknown() {
    let tmp = TempDir::new("win-rename-badname");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("from.txt"), "FROM").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    // The path validator refuses `|` only on the way in from the planner; the
    // backend call is what is asked here, so go below it.
    use checkpoint_fs::backend::windows_impl::WinDir;
    use checkpoint_fs::backend::DirHandle;
    let dir = WinDir::open_root(&root_path).unwrap();
    for bad in ["a|b", "a?b", "a<b", "a*b"] {
        let err = dir
            .rename(
                std::ffi::OsStr::new("from.txt"),
                &dir,
                std::ffi::OsStr::new(bad),
            )
            .unwrap_err();
        assert_eq!(
            checkpoint_format::os_code::os_code(&err),
            "EINVAL",
            "{bad}: {err:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(root_path.join("from.txt")).unwrap(),
        "FROM"
    );
    drop(rooted);
}

/// A file renamed over a directory (empty or not) is refused, nothing changes,
/// and the refusal keeps the spelling it always had on Windows: access denied
/// (`EACCES`). The POSIX-semantics replace reports the kernel's
/// STATUS_FILE_IS_A_DIRECTORY, which the open path maps to ERROR_DIRECTORY
/// (`ENOTDIR`, a wrong-type answer); for a rename that is a different and
/// misleading word for the same refusal. Found by CI (the restore materialize
/// seam test planting a directory where a file is being published).
#[test]
fn a_rename_of_a_file_over_a_directory_is_refused_as_access_denied_and_changes_nothing() {
    use checkpoint_fs::backend::windows_impl::WinDir;
    use checkpoint_fs::backend::DirHandle;
    let tmp = TempDir::new("win-rename-over-dir");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("full")).unwrap();
    std::fs::create_dir_all(root_path.join("empty")).unwrap();
    std::fs::write(root_path.join("full").join("inner"), "USER DATA").unwrap();
    std::fs::write(root_path.join("from.txt"), "FROM").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    for target in ["full", "empty"] {
        let err = dir
            .rename(
                std::ffi::OsStr::new("from.txt"),
                &dir,
                std::ffi::OsStr::new(target),
            )
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(5), "{target}: {err:?}");
        assert_eq!(
            checkpoint_format::os_code::os_code(&err),
            "EACCES",
            "{target}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(root_path.join("from.txt")).unwrap(),
        "FROM"
    );
    assert_eq!(
        std::fs::read_to_string(root_path.join("full").join("inner")).unwrap(),
        "USER DATA"
    );
    assert!(root_path.join("empty").is_dir());
}

/// PR #3 review 2, item 1: the rename request is variable-length, and the
/// kernel refuses one shorter than `size_of::<FILE_RENAME_INFORMATION>()`
/// (24 bytes) with STATUS_INFO_LENGTH_MISMATCH. A one-character name made a
/// 22-byte request, so no file called `a`, `x` or `1` could be restored.
/// Names of 1, 2 and many characters, replacing and not replacing, in the
/// root and in a subdirectory, through the backend itself.
#[test]
fn a_rename_to_a_name_of_one_two_or_many_characters_works_in_the_root_and_a_subdirectory() {
    use checkpoint_fs::backend::windows_impl::WinDir;
    use checkpoint_fs::backend::DirHandle;
    use std::ffi::OsStr;
    let tmp = TempDir::new("win-rename-short-names");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("Dir")).unwrap();
    let long = "n".repeat(200);
    let names = [
        "a".to_string(),
        "x".into(),
        "1".into(),
        "\u{e9}".into(),
        "ab".into(),
        "abc".into(),
        long,
    ];
    let root = WinDir::open_root(&root_path).unwrap();
    let sub = root.open_subdir(OsStr::new("Dir")).unwrap();
    for (dir, base) in [(&root, root_path.clone()), (&sub, root_path.join("Dir"))] {
        for name in &names {
            for replace in [false, true] {
                let from = format!("from-{}", name.chars().count());
                std::fs::write(base.join(&from), format!("new {name}")).unwrap();
                if replace {
                    // The replace case: the name is already taken.
                    std::fs::write(base.join(name), "old").unwrap();
                    dir.rename(OsStr::new(&from), dir, OsStr::new(name))
                        .unwrap_or_else(|e| panic!("replace {name:?}: {e:?}"));
                } else {
                    dir.rename_noreplace(OsStr::new(&from), dir, OsStr::new(name))
                        .unwrap_or_else(|e| panic!("create {name:?}: {e:?}"));
                }
                assert_eq!(
                    std::fs::read_to_string(base.join(name)).unwrap(),
                    format!("new {name}")
                );
                assert!(!base.join(&from).exists(), "{name:?} left its source");
                std::fs::remove_file(base.join(name)).unwrap();
            }
        }
    }
    // Moving between two directories, to a one-character name.
    std::fs::write(root_path.join("mv"), "moved").unwrap();
    root.rename(OsStr::new("mv"), &sub, OsStr::new("q"))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(root_path.join("Dir").join("q")).unwrap(),
        "moved"
    );
}

/// PR #3 review 2, item 1 (struct-length audit): a `UNICODE_STRING` counts its
/// bytes in a `u16`. A name of 32769 units is 65538 bytes, which wrapped to 2:
/// the kernel was asked for the FIRST CHARACTER of it, so an open of an
/// absurd name opened (and a delete could remove) the file called `a`. The
/// path validator stops such a name on the way in; the backend must too.
#[test]
fn a_name_too_long_for_a_counted_string_is_refused_not_truncated_to_another_file() {
    use checkpoint_fs::backend::windows_impl::WinDir;
    use checkpoint_fs::backend::DirHandle;
    use std::ffi::OsStr;
    let tmp = TempDir::new("win-name-wraps");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("a"), "USER DATA").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    let wrapping = format!("a{}", "b".repeat(32768));
    assert_eq!(
        (wrapping.len() * 2) as u16,
        2,
        "the fixture must wrap to one unit"
    );
    assert!(
        dir.open_file(OsStr::new(&wrapping)).is_err(),
        "opened some file"
    );
    assert!(
        dir.remove_file(OsStr::new(&wrapping)).is_err(),
        "removed some file"
    );
    assert!(dir.symlink_metadata(OsStr::new(&wrapping)).is_err());
    std::fs::write(root_path.join("from"), "F").unwrap();
    assert!(dir
        .rename(OsStr::new("from"), &dir, OsStr::new(&wrapping))
        .is_err());
    assert_eq!(
        std::fs::read_to_string(root_path.join("a")).unwrap(),
        "USER DATA"
    );
}

/// PR #3 review 2, item 5: the backend refuses a name that is not one plain
/// component before the kernel sees it, whatever the layer above did. A
/// relative `FileName` with a separator is a path below `RootDirectory`; this
/// would have replaced `sub\inner` (or climbed out with `..`).
#[test]
fn the_backend_refuses_a_name_that_is_not_one_component_and_changes_nothing() {
    use checkpoint_fs::backend::windows_impl::WinDir;
    use checkpoint_fs::backend::DirHandle;
    use std::ffi::OsStr;
    let tmp = TempDir::new("win-name-not-component");
    let root_path = tmp.path().join("outer").join("root");
    std::fs::create_dir_all(root_path.join("sub")).unwrap();
    std::fs::write(root_path.join("sub").join("inner"), "INNER").unwrap();
    std::fs::write(tmp.path().join("outer").join("esc"), "OUTSIDE").unwrap();
    std::fs::write(root_path.join("from"), "F").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    for bad in [
        "sub\\inner",
        "sub/inner",
        "..\\esc",
        "../esc",
        "..",
        ".",
        "",
        "\\\\?\\C:\\x",
        "\\??\\C:\\x",
        "a\0b",
    ] {
        let err = dir
            .rename(OsStr::new("from"), &dir, OsStr::new(bad))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(123), "rename to {bad:?}: {err:?}");
        assert_eq!(
            checkpoint_format::os_code::os_code(&err),
            "EINVAL",
            "{bad:?}"
        );
    }
    for bad in ["sub\\inner", "sub/inner", "..\\esc", ".."] {
        assert!(dir.open_file(OsStr::new(bad)).is_err(), "{bad:?}");
        assert!(dir.remove_file(OsStr::new(bad)).is_err(), "{bad:?}");
        assert!(dir.symlink_metadata(OsStr::new(bad)).is_err(), "{bad:?}");
        assert!(dir.open_subdir(OsStr::new(bad)).is_err(), "{bad:?}");
    }
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).unwrap();
    assert_eq!(read(root_path.join("sub").join("inner")), "INNER");
    assert_eq!(read(tmp.path().join("outer").join("esc")), "OUTSIDE");
    assert_eq!(read(root_path.join("from")), "F");
}

/// Kills (and reaps) a child process when dropped, so a failing assertion
/// cannot leave a program running out of a scratch directory.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// PR #3 review 2, item 2. A running program's image cannot be deleted or
/// replaced, but the DELETE-access open the probe used to make SUCCEEDS on it
/// (the refusal comes only at the rename), so the dry run and the consent
/// preflight called a running `.exe` free and the restore stopped part way
/// (W2, W4). The probe also asks for write access, which a mapped image
/// refuses, with full sharing so the probe itself disturbs nothing.
#[test]
fn the_replace_probe_reports_a_running_executable_and_a_loaded_dll_as_held() {
    use checkpoint_fs::ReplaceProbe;
    let tmp = TempDir::new("win-probe-image");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let system = std::path::Path::new(r"C:\Windows\System32");
    std::fs::copy(system.join("ping.exe"), root_path.join("p.exe")).unwrap();
    std::fs::copy(system.join("ping.exe"), root_path.join("idle.exe")).unwrap();
    std::fs::copy(system.join("version.dll"), root_path.join("v.dll")).unwrap();
    std::fs::write(root_path.join("plain.txt"), "bytes").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    // Before anything runs, every one of them is free.
    for name in ["p.exe", "idle.exe", "v.dll", "plain.txt"] {
        assert_eq!(
            rooted.probe_replace(name).unwrap(),
            Some(checkpoint_fs::ReplaceProbe::Free),
            "{name} before running"
        );
    }

    let _child = KillOnDrop(
        std::process::Command::new(root_path.join("p.exe"))
            .args(["-n", "300", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let wide: Vec<u16> = {
        use std::os::windows::ffi::OsStrExt;
        root_path
            .join("v.dll")
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect()
    };
    // Safety: a test-only load of a copied system DLL with no initialiser
    // that matters; freed below on every path that reaches it.
    let module = unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryW(wide.as_ptr()) };
    assert!(!module.is_null(), "LoadLibraryW failed");

    let exe = rooted.probe_replace("p.exe").unwrap();
    let dll = rooted.probe_replace("v.dll").unwrap();
    let idle = rooted.probe_replace("idle.exe").unwrap();
    let plain = rooted.probe_replace("plain.txt").unwrap();
    // Probing again changes nothing and gives the same answer.
    let exe_again = rooted.probe_replace("p.exe").unwrap();
    // The refusal is real: this is what the restore would hit.
    let delete_exe = rooted.remove_entry("p.exe");
    // Safety: `module` came from the successful LoadLibraryW above.
    unsafe { windows_sys::Win32::Foundation::FreeLibrary(module) };

    assert_eq!(exe, Some(ReplaceProbe::HeldOpen), "running exe");
    assert_eq!(exe_again, exe);
    assert_eq!(dll, Some(ReplaceProbe::HeldOpen), "loaded dll");
    assert_eq!(idle, Some(ReplaceProbe::Free), "a copy that is not running");
    assert_eq!(plain, Some(ReplaceProbe::Free));
    assert!(delete_exe.is_err(), "the running image was deleted");
    assert!(root_path.join("p.exe").exists());
    // Once the DLL is unloaded the probe says so.
    assert_eq!(
        rooted.probe_replace("v.dll").unwrap(),
        Some(ReplaceProbe::Free),
        "unloaded dll"
    );
}

/// The write probe is conservative, and this pins how: a holder that shares
/// read and delete but NOT write could be replaced under on POSIX, but is
/// reported held, because a mapped image answers the same way and the two
/// cannot be told apart from outside. A refusal costs "close that program";
/// a miss costs a restore stopped part way (HAZARDS W2).
#[test]
fn a_holder_that_shares_delete_but_not_write_is_reported_held_by_design() {
    use checkpoint_fs::ReplaceProbe;
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("win-probe-share-no-write");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("f.txt"), "bytes").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1 | 4) // read and delete, not write
        .open(root_path.join("f.txt"))
        .unwrap();
    assert_eq!(
        rooted.probe_replace("f.txt").unwrap(),
        Some(ReplaceProbe::HeldOpen)
    );
    drop(holder);
    // The other way round (read and write shared, delete not) is held too:
    // the DELETE open is what says so, and the write probe must not hide it.
    let other = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1 | 2)
        .open(root_path.join("f.txt"))
        .unwrap();
    assert_eq!(
        rooted.probe_replace("f.txt").unwrap(),
        Some(ReplaceProbe::HeldOpen)
    );
    drop(other);
    assert_eq!(
        rooted.probe_replace("f.txt").unwrap(),
        Some(ReplaceProbe::Free)
    );
    assert_eq!(
        std::fs::read_to_string(root_path.join("f.txt")).unwrap(),
        "bytes"
    );
}

/// PR #3 review 3, item 5. The probe asks for WRITE access as well as DELETE
/// (that is how it finds a mapped image), so a permission that denies this
/// account write access to the file (`icacls /deny user:(WD,AD)`) is reported
/// `Denied`, although a replace needs only DELETE access and the old probe,
/// which asked for DELETE alone, called such a file free. Refusing up front is
/// the safe side and is documented as such (docs/CLI.md; HAZARDS W2). The
/// replace itself is shown to work under the same ACL, so the test states
/// exactly how much stricter the probe is than the OS.
#[test]
fn a_deny_write_acl_is_reported_denied_though_a_replace_would_succeed() {
    use checkpoint_fs::ReplaceProbe;
    let tmp = TempDir::new("win-probe-deny-write");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("doc.txt"), "old").unwrap();
    std::fs::write(root_path.join("other.txt"), "other").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    assert_eq!(
        rooted.probe_replace("doc.txt").unwrap(),
        Some(ReplaceProbe::Free)
    );

    let user = std::env::var("USERNAME").expect("USERNAME");
    let deny = |file: &str, grant: &str| {
        let out = std::process::Command::new("icacls")
            .arg(root_path.join(file))
            .args([grant, &format!("{user}:(WD,AD)")])
            .output()
            .expect("run icacls");
        assert!(
            out.status.success(),
            "icacls: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    deny("doc.txt", "/deny");
    deny("other.txt", "/deny");

    let probe = rooted.probe_replace("doc.txt");
    // The deny ACE is on the file: reading it is still allowed, and a replace
    // (a rename over it, which needs DELETE access) works.
    assert_eq!(
        std::fs::read_to_string(root_path.join("doc.txt")).unwrap(),
        "old"
    );
    let replaced = std::fs::rename(root_path.join("other.txt"), root_path.join("doc.txt"));
    assert_eq!(probe.unwrap(), Some(ReplaceProbe::Denied));
    replaced.expect("the OS replaces a file whose ACL denies write");
    assert_eq!(
        std::fs::read_to_string(root_path.join("doc.txt")).unwrap(),
        "other"
    );
}

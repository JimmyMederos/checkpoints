//! `remove_entry_no_xdev_guarded` and `durable_write_replacing`: the guard is
//! shown the entry (a regular file as an OPEN handle) immediately before the
//! unlink or the replacing rename, and a refusal leaves the entry untouched
//! (docs/HAZARDS.md S2). Runs on Linux and Windows.

use std::cell::Cell;
use std::io::Read;

use checkpoint_fs::{Existing, PlatformRootedDir, PublishOptions};

mod support;
use support::TempDir;

fn refuse_all(_: Existing<'_>) -> Result<(), checkpoint_format::CheckpointError> {
    Err(checkpoint_format::error::refusal(
        "test/refused",
        "no",
        checkpoint_format::JsonObject::new(),
    ))
}

#[test]
fn a_refusing_guard_leaves_the_file_in_place_and_an_accepting_one_removes_it() {
    let dir = TempDir::new("guard-remove");
    std::fs::write(dir.path().join("f.txt"), b"keep me").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let error = root
        .remove_entry_no_xdev_guarded("f.txt", &refuse_all)
        .unwrap_err();
    assert_eq!(error.code, "test/refused");
    assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"keep me");

    let seen = Cell::new(false);
    root.remove_entry_no_xdev_guarded("f.txt", &|existing| {
        // The guard gets the OPEN file and can read the bytes through it.
        let Existing::File(file) = existing else {
            panic!("not a file: {existing:?}");
        };
        let mut text = String::new();
        let mut file = file.try_clone().unwrap();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "keep me");
        seen.set(true);
        Ok(())
    })
    .unwrap();
    assert!(seen.get());
    assert!(!dir.path().join("f.txt").exists());
}

#[test]
fn the_guard_sees_absent_and_a_directory_is_refused_without_asking_it_to_remove() {
    let dir = TempDir::new("guard-kinds");
    std::fs::create_dir(dir.path().join("d")).unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let kind = Cell::new("");
    root.remove_entry_no_xdev_guarded("nothing", &|existing| {
        kind.set(match existing {
            Existing::Absent => "absent",
            _ => "other",
        });
        Ok(())
    })
    .unwrap();
    assert_eq!(kind.get(), "absent");
    let error = root
        .remove_entry_no_xdev_guarded("d", &|_| panic!("a directory is never shown to the guard"))
        .unwrap_err();
    assert_eq!(error.code, "fs/type-mismatch");
    assert!(dir.path().join("d").is_dir());
}

/// The name is swapped for a DIFFERENT file after the guard has accepted the
/// original. On Windows the removal is of the handle the guard looked at, so
/// the impostor is untouched. Elsewhere the unlink is by name and the name is
/// re-checked: the swap is refused (`fs/file-identity-changed`) and nothing is
/// removed.
#[test]
fn a_file_swapped_in_after_the_guard_accepted_is_never_the_one_removed() {
    let dir = TempDir::new("guard-swap");
    std::fs::write(dir.path().join("f.txt"), b"original").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let result = root.remove_entry_no_xdev_guarded("f.txt", &|_| {
        // Another program moves the original away and puts a new file at the
        // name between the look and the removal.
        std::fs::rename(path.join("f.txt"), path.join("moved.txt")).unwrap();
        std::fs::write(path.join("f.txt"), b"impostor").unwrap();
        Ok(())
    });
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"impostor",
        "the file that took the name must survive"
    );
    if cfg!(windows) {
        result.unwrap();
        assert!(
            !dir.path().join("moved.txt").exists(),
            "the checked file went"
        );
    } else {
        assert_eq!(result.unwrap_err().code, "fs/file-identity-changed");
        assert_eq!(
            std::fs::read(dir.path().join("moved.txt")).unwrap(),
            b"original"
        );
    }
}

#[test]
fn a_refusing_guard_leaves_the_destination_and_sweeps_the_staging_file() {
    let dir = TempDir::new("guard-replace");
    std::fs::write(dir.path().join("f.txt"), b"edited by hand").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let error = root
        .durable_write_replacing(
            "f.txt",
            b"restored",
            None,
            PublishOptions::ATOMIC_ONLY,
            &refuse_all,
        )
        .unwrap_err();
    assert_eq!(error.code, "test/refused");
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"edited by hand"
    );
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "no staging file left behind: {names:?}");

    // Accepting: the guard sees the destination's bytes through the open
    // handle, and the rename replaces them (the handle is open across it).
    let seen = Cell::new(false);
    root.durable_write_replacing(
        "f.txt",
        b"restored",
        None,
        PublishOptions::ATOMIC_ONLY,
        &|existing| {
            let Existing::File(file) = existing else {
                panic!("not a file");
            };
            let mut text = String::new();
            file.try_clone().unwrap().read_to_string(&mut text).unwrap();
            assert_eq!(text, "edited by hand");
            seen.set(true);
            Ok(())
        },
    )
    .unwrap();
    assert!(seen.get());
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"restored"
    );

    // A destination that does not exist is shown as absent.
    let kind = Cell::new("");
    root.durable_write_replacing(
        "new.txt",
        b"fresh",
        None,
        PublishOptions::ATOMIC_ONLY,
        &|existing| {
            kind.set(match existing {
                Existing::Absent => "absent",
                _ => "other",
            });
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(kind.get(), "absent");
}

#[cfg(unix)]
#[test]
fn a_link_is_shown_as_a_link_and_replacing_it_asks_the_guard_first() {
    let dir = TempDir::new("guard-link");
    std::os::unix::fs::symlink("somewhere", dir.path().join("ln")).unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let error = root
        .create_symlink_replacing("ln", "other", &refuse_all)
        .unwrap_err();
    assert_eq!(error.code, "test/refused");
    assert_eq!(
        std::fs::read_link(dir.path().join("ln")).unwrap().to_str(),
        Some("somewhere")
    );
    let kind = Cell::new("");
    root.create_symlink_replacing("ln", "other", &|existing| {
        kind.set(match existing {
            Existing::Link => "link",
            _ => "other",
        });
        Ok(())
    })
    .unwrap();
    assert_eq!(kind.get(), "link");
    assert_eq!(
        std::fs::read_link(dir.path().join("ln")).unwrap().to_str(),
        Some("other")
    );
}

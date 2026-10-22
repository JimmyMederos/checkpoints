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

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// THE WINDOW (docs/HAZARDS.md S2-2), Linux. The entry is moved aside before
/// the guard looks at it, so the name is VACANT while the guard runs and after
/// it has accepted. A program that writes the name in that time creates a new
/// file, and the removal takes the entry that was looked at, never the new one.
#[cfg(unix)]
#[test]
fn a_file_written_at_the_name_after_the_look_is_never_the_one_removed() {
    let dir = TempDir::new("guard-swap");
    std::fs::write(dir.path().join("f.txt"), b"original").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    root.remove_entry_no_xdev_guarded("f.txt", &|existing| {
        assert!(matches!(existing, Existing::File(_)));
        assert!(
            !path.join("f.txt").exists(),
            "the name is vacant while the entry is looked at"
        );
        std::fs::write(path.join("f.txt"), b"written during the look").unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"written during the look",
        "the file that took the name must survive"
    );
    assert_eq!(names(dir.path()), ["f.txt"], "the original is gone, whole");
}

/// Windows: the look is made through a handle that denies writers, so a write
/// attempted while the guard runs is refused by the system and the file that
/// is removed is exactly the one that was compared.
#[cfg(windows)]
#[test]
fn a_write_attempted_during_the_look_is_refused_and_the_compared_file_is_removed() {
    let dir = TempDir::new("guard-swap");
    std::fs::write(dir.path().join("f.txt"), b"original").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let refused = Cell::new(false);
    root.remove_entry_no_xdev_guarded("f.txt", &|_| {
        refused.set(std::fs::write(path.join("f.txt"), b"written during the look").is_err());
        Ok(())
    })
    .unwrap();
    assert!(refused.get(), "a writer got in while the file was held");
    assert!(names(dir.path()).is_empty());
}

/// A refusal puts the entry back under its own name, and leaves nothing else.
#[test]
fn a_refusal_puts_the_entry_back_and_leaves_nothing_behind() {
    let dir = TempDir::new("guard-putback");
    std::fs::write(dir.path().join("f.txt"), b"keep me").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let error = root
        .remove_entry_no_xdev_guarded("f.txt", &refuse_all)
        .unwrap_err();
    assert_eq!(error.code, "test/refused");
    assert!(error.detail.get("kept_as").is_none());
    assert_eq!(names(dir.path()), ["f.txt"]);
    assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"keep me");
}

/// A refusal when the name has been taken since: the entry that was looked at
/// is not put over the new file and not lost; it is kept whole under a
/// `ckpt-recovered-` name, and the error says exactly where.
#[cfg(unix)]
#[test]
fn a_refusal_when_the_name_was_taken_keeps_the_entry_and_names_it() {
    let dir = TempDir::new("guard-taken");
    std::fs::write(dir.path().join("f.txt"), b"the original").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let error = root
        .remove_entry_no_xdev_guarded("f.txt", &|_| {
            std::fs::write(path.join("f.txt"), b"a new file").unwrap();
            refuse_all(Existing::Absent)
        })
        .unwrap_err();
    assert_eq!(error.code, "test/refused");
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"a new file"
    );
    let kept = error
        .detail
        .get("kept_as")
        .and_then(|v| v.as_str())
        .expect("the error names where the entry is")
        .to_string();
    assert!(kept.starts_with("ckpt-recovered-"), "{kept}");
    assert!(kept.ends_with("f.txt"), "{kept}");
    assert!(error.message.contains(&kept), "{}", error.message);
    assert_eq!(
        std::fs::read(dir.path().join(&kept)).unwrap(),
        b"the original"
    );
    assert_eq!(names(dir.path()).len(), 2);
}

/// A program that has the file open for writing makes the look fail on
/// Windows (the handle denies writers), so the file is left in place rather
/// than deleted under its writer. (Linux has no such lock: HAZARDS S2-1.)
#[cfg(windows)]
#[test]
fn a_program_with_the_file_open_for_writing_stops_the_removal() {
    use std::io::Write;
    let dir = TempDir::new("guard-writer");
    std::fs::write(
        dir.path().join("f.txt"),
        b"log line 1
",
    )
    .unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let mut writer = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("f.txt"))
        .unwrap();
    let result = root.remove_entry_no_xdev_guarded("f.txt", &|_| Ok(()));
    assert_eq!(
        result.expect_err("removed a file with a writer open").code,
        "fs/held-open"
    );
    writer
        .write_all(
            b"log line 2
",
        )
        .unwrap();
    drop(writer);
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"log line 1
log line 2
"
    );
    assert_eq!(names(dir.path()), ["f.txt"]);
}

/// While the guard looks, a writer cannot get in on Windows; on Linux the
/// name is vacant. Either way a write attempted from inside the guard cannot
/// change the bytes that are removed after being compared.
#[test]
fn the_bytes_the_guard_compared_are_the_bytes_removed() {
    let dir = TempDir::new("guard-bytes");
    std::fs::write(dir.path().join("f.txt"), b"compared").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    root.remove_entry_no_xdev_guarded("f.txt", &|existing| {
        let Existing::File(file) = existing else {
            panic!("not a file");
        };
        let mut text = String::new();
        file.try_clone().unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, "compared");
        Ok(())
    })
    .unwrap();
    assert!(names(dir.path()).is_empty());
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
            Existing::Link(Some("somewhere")) => "link",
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

/// A directory the user cannot write: the move aside fails, and that is
/// reported as the move aside failing (not mistaken for a filesystem without
/// no-replace rename and retried by unlinking). The guard is never asked about
/// a file that was not moved, and the file is untouched.
#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_written_refuses_the_move_aside_without_asking_the_guard() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("guard-readonly-dir");
    std::fs::write(dir.path().join("f.txt"), b"keep me").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let writable_anyway = std::fs::write(dir.path().join("probe"), b"x").is_ok();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let result = root.remove_entry_no_xdev_guarded("f.txt", &|_| {
        panic!("the guard must not be asked about a file that was not moved")
    });
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    if writable_anyway {
        // Running as a user the mode does not bind (root): nothing to prove.
        return;
    }
    let error = result.unwrap_err();
    assert!(
        error.message.contains("move aside before replacing failed"),
        "{}",
        error.message
    );
    assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"keep me");
}

// ---- PR #4 review 3, item 3: held-open says WHICH kind of open it is ----

/// The look is refused for sharing. The message and `why` say whether a
/// program can WRITE to the file or merely does not allow it to be replaced:
/// the two need different words (one would lose data; the other cannot be done
/// while the program has the file open).
#[cfg(windows)]
#[test]
fn held_open_says_whether_the_program_can_write_or_only_refuses_a_replacement() {
    use std::os::windows::fs::OpenOptionsExt;
    let cases: [(&str, bool, u32, &str, &str); 3] = [
        // (label, write access, share mode, why, a phrase the message must have)
        ("writer", true, 7, "writer", "can write to it"),
        (
            "reader-no-delete",
            false,
            3,
            "no-delete",
            "does not allow it to be replaced or removed",
        ),
        (
            "writer-no-delete",
            true,
            3,
            "writer-and-no-delete",
            "can write to it and in one that does not allow it to be replaced",
        ),
    ];
    for (label, write, share, why, phrase) in cases {
        let dir = TempDir::new(&format!("held-{label}"));
        std::fs::write(dir.path().join("f.txt"), b"in use").unwrap();
        let root = PlatformRootedDir::open(dir.path()).unwrap();
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(write)
            .share_mode(share)
            .open(dir.path().join("f.txt"))
            .unwrap();
        let error = root
            .remove_entry_no_xdev_guarded("f.txt", &|_| Ok(()))
            .expect_err(label);
        assert_eq!(error.code, "fs/held-open", "{label}: {}", error.message);
        assert_eq!(
            error.detail.get("why").and_then(|v| v.as_str()),
            Some(why),
            "{label}: {}",
            error.message
        );
        assert!(error.message.contains(phrase), "{label}: {}", error.message);
        assert!(
            error.message.contains("left it exactly as it is"),
            "{label}: {}",
            error.message
        );
        drop(holder);
        assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"in use");
    }
}

// ---- PR #4 review 3, item 5: a link is removed through the handle it was looked at by ----

/// The name is swapped for a regular file (somebody's work) after the guard
/// looked at the link. Removing by NAME would delete that file. The removal
/// acts on the link that was looked at, whatever the name denotes by then.
#[cfg(windows)]
#[test]
fn a_file_that_took_a_links_name_after_the_look_is_never_the_one_removed() {
    let dir = TempDir::new("link-swap");
    std::os::windows::fs::symlink_file("somewhere", dir.path().join("ln")).unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let _ = root.remove_entry_no_xdev_guarded("ln", &|existing| {
        assert!(matches!(existing, Existing::Link(_)), "{existing:?}");
        std::fs::remove_file(path.join("ln")).unwrap();
        std::fs::write(path.join("ln"), b"precious work").unwrap();
        Ok(())
    });
    assert_eq!(
        std::fs::read(dir.path().join("ln")).unwrap(),
        b"precious work",
        "the file that took the name must survive"
    );
}

/// Same for a link that is being replaced by a link.
#[cfg(windows)]
#[test]
fn a_file_that_took_a_links_name_is_not_removed_by_a_link_replacement_either() {
    let dir = TempDir::new("link-swap-replace");
    std::os::windows::fs::symlink_file("somewhere", dir.path().join("ln")).unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let _ = root.create_symlink_replacing("ln", "other", &|_| {
        std::fs::remove_file(path.join("ln")).unwrap();
        std::fs::write(path.join("ln"), b"precious work").unwrap();
        Ok(())
    });
    assert_eq!(
        std::fs::read(dir.path().join("ln")).unwrap(),
        b"precious work"
    );
}

/// A directory symlink is a link: removed as one (the directory it points at
/// stays), where the by-name removal refused it as "a directory".
#[cfg(windows)]
#[test]
fn a_directory_symlink_is_removed_as_a_link_and_its_target_stays() {
    let dir = TempDir::new("dir-link");
    std::fs::create_dir(dir.path().join("real")).unwrap();
    std::fs::write(dir.path().join("real").join("inner"), b"keep").unwrap();
    std::os::windows::fs::symlink_dir("real", dir.path().join("ln")).unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    root.remove_entry_no_xdev_guarded("ln", &|existing| {
        assert!(matches!(existing, Existing::Link(_)), "{existing:?}");
        Ok(())
    })
    .unwrap();
    assert_eq!(names(dir.path()), ["real"]);
    assert_eq!(
        std::fs::read(dir.path().join("real").join("inner")).unwrap(),
        b"keep"
    );
}

/// A real directory is still refused, link handling notwithstanding.
#[cfg(windows)]
#[test]
fn a_real_directory_is_still_refused_by_the_guarded_removal() {
    let dir = TempDir::new("real-dir");
    std::fs::create_dir(dir.path().join("d")).unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let error = root
        .remove_entry_no_xdev_guarded("d", &|_| panic!("a directory is never shown to the guard"))
        .unwrap_err();
    assert_eq!(error.code, "fs/type-mismatch");
    assert!(dir.path().join("d").is_dir());
}

//! A replacement that has to put a new entry at a name the old one was just
//! vacated from (`displace.rs`: `settle`), on the real filesystem, with the
//! program that arrives in the gap played by the test (`IN_THE_GAP`).
//! PR #4 review 3, items 1, 2, 4 and 7 (docs/HAZARDS.md S4-1, S4-2, S4-4).
#![cfg(test)]

use std::cell::Cell;
use std::path::{Path, PathBuf};

use checkpoint_format::CheckpointError;

use super::displace::{IN_THE_GAP, REPLACED_HALF_DONE};
use crate::{Existing, PlatformRootedDir, PublishOptions};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-fs-replace-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        TempDir(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// Runs `hook` in the gap for as long as it lives, on this thread.
struct Gap;
impl Gap {
    fn play(hook: impl FnMut() + 'static) -> Self {
        IN_THE_GAP.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Gap
    }
}
impl Drop for Gap {
    fn drop(&mut self) {
        IN_THE_GAP.with(|slot| *slot.borrow_mut() = None);
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The one `write-*.tmp` staging file in `dir`.
fn staged_in(dir: &Path) -> String {
    let staged: Vec<String> = names(dir)
        .into_iter()
        .filter(|n| n.starts_with("write-") && n.ends_with(".tmp"))
        .collect();
    assert_eq!(staged.len(), 1, "{staged:?}");
    staged.into_iter().next().unwrap()
}

fn text(existing: &Existing<'_>) -> Option<String> {
    use std::io::{Read, Seek};
    match existing {
        Existing::File(file) => {
            let mut file = file.try_clone().unwrap();
            file.rewind().unwrap();
            let mut text = String::new();
            file.read_to_string(&mut text).unwrap();
            Some(text)
        }
        _ => None,
    }
}

/// Accepts the old file ("old") and refuses everything else, as the rescue
/// check refuses a file that is not what it holds.
fn accepts_only_old(existing: Existing<'_>) -> Result<(), CheckpointError> {
    match text(&existing).as_deref() {
        Some("old") | None => Ok(()),
        Some(_) => Err(checkpoint_format::error::refusal(
            "test/refused",
            "not the old file",
            checkpoint_format::JsonObject::new(),
        )),
    }
}

fn accepts_all(_: Existing<'_>) -> Result<(), CheckpointError> {
    Ok(())
}

fn replace(root: &PlatformRootedDir, guard: super::ExistingGuard<'_>) -> CheckpointError {
    root.durable_write_replacing("f.txt", b"new", None, PublishOptions::ATOMIC_ONLY, guard)
        .expect_err("the replacement must fail")
}

fn detail<'e>(error: &'e CheckpointError, key: &str) -> &'e str {
    error
        .detail
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("no detail {key}: {error:?}"))
}

// ---- S4-1: Windows, the new content cannot be renamed in after the delete ----

/// The reviewer's `w_hammer.sh stage`: a program holds the staged file open
/// without allowing deletion, so the rename of it fails AFTER the old file was
/// deleted. The error says so, and the new content is where it says.
#[cfg(windows)]
#[test]
fn a_staged_file_that_cannot_be_renamed_in_after_the_delete_is_named_and_kept() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = TempDir::new("stage-held");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let holder = std::cell::RefCell::new(None);
    let error = replace(&root, &|_| {
        // The guard runs with the staged file already written: a program that
        // opens every *.tmp it sees (an indexer, a scanner) holds it, sharing
        // read and write but not delete.
        let staged = staged_in(&path);
        *holder.borrow_mut() = Some(
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(path.join(staged))
                .unwrap(),
        );
        Ok(())
    });
    assert_eq!(error.code, REPLACED_HALF_DONE, "{}", error.message);
    let staged = staged_in(dir.path());
    assert_eq!(detail(&error, "staged"), staged);
    assert_eq!(detail(&error, "reason"), "failed");
    assert!(
        error.message.contains("removed from disk"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains(&format!("waiting, complete, as {staged}")),
        "{}",
        error.message
    );
    drop(holder);
    assert!(!dir.path().join("f.txt").exists(), "the old file is gone");
    assert_eq!(
        std::fs::read(dir.path().join(&staged)).unwrap(),
        b"new",
        "the new content is exactly where the error says"
    );
    assert_eq!(names(dir.path()), [staged]);
}

// ---- S4-2: the name is taken in the gap ----

/// Another program creates the vacated name between the removal and the
/// rename. Its file is left alone (never overwritten, never removed); the old
/// file is gone and the error says so; the new content waits in the staged
/// file. No `ckpt-aside-*` is left behind on Linux.
#[test]
fn a_file_created_in_the_gap_is_left_alone_and_the_error_says_the_old_one_is_gone() {
    let dir = TempDir::new("gap");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let _gap = Gap::play(move || std::fs::write(path.join("f.txt"), b"newcomer").unwrap());
    let error = replace(&root, &accepts_only_old);
    assert_eq!(error.code, REPLACED_HALF_DONE, "{}", error.message);
    assert_eq!(detail(&error, "reason"), "name-taken");
    assert_eq!(
        detail(&error, "newcomer"),
        "not-the-checked-content",
        "the guard was asked about the file that took the name"
    );
    assert!(
        error.message.contains("removed from disk"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("That other file was left alone"),
        "{}",
        error.message
    );
    assert!(!error.message.contains("NOT touched"), "{}", error.message);
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"newcomer",
        "the other program's file is intact"
    );
    let staged = staged_in(dir.path());
    assert_eq!(detail(&error, "staged"), staged);
    assert_eq!(std::fs::read(dir.path().join(&staged)).unwrap(), b"new");
    assert_eq!(
        names(dir.path()),
        ["f.txt".to_string(), staged],
        "no ckpt-aside-* and nothing else is left"
    );
}

/// The same, when the guard accepts the newcomer: the verdict is the guard's,
/// not a constant (a guard that is not consulted cannot give both answers).
#[test]
fn the_guard_is_asked_what_took_the_name_and_its_answer_is_reported() {
    let dir = TempDir::new("gap-accepted");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let _gap = Gap::play(move || std::fs::write(path.join("f.txt"), b"newcomer").unwrap());
    let asked = Cell::new(0);
    let error = replace(&root, &|existing| {
        asked.set(asked.get() + 1);
        accepts_all(existing)
    });
    assert_eq!(error.code, REPLACED_HALF_DONE, "{}", error.message);
    assert_eq!(detail(&error, "newcomer"), "same-as-checked");
    assert_eq!(
        asked.get(),
        2,
        "once for the old file, once for the newcomer"
    );
}

/// The newcomer cannot be looked at (Linux: no read permission; Windows: held
/// open without sharing). On Linux this used to leave a `ckpt-aside-*` behind
/// (the look ran before the old file was discarded and its error skipped the
/// discard); the old file is removed and the error says the newcomer was not
/// looked at.
#[test]
fn a_newcomer_that_cannot_be_looked_at_leaves_no_aside_and_is_reported() {
    let dir = TempDir::new("gap-unreadable");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    #[cfg(windows)]
    let keep = std::rc::Rc::new(std::cell::RefCell::new(None));
    #[cfg(windows)]
    let _gap = {
        use std::os::windows::fs::OpenOptionsExt;
        let keep = keep.clone();
        Gap::play(move || {
            *keep.borrow_mut() = Some(
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .share_mode(0)
                    .open(path.join("f.txt"))
                    .unwrap(),
            );
        })
    };
    #[cfg(unix)]
    let _gap = Gap::play(move || {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path.join("f.txt"), b"newcomer").unwrap();
        std::fs::set_permissions(path.join("f.txt"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
    });
    let error = replace(&root, &accepts_only_old);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let readable = std::fs::read(dir.path().join("f.txt")).is_ok();
        std::fs::set_permissions(
            dir.path().join("f.txt"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        if readable {
            return; // running as a user the mode does not bind (root)
        }
    }
    assert_eq!(error.code, REPLACED_HALF_DONE, "{}", error.message);
    assert_eq!(detail(&error, "newcomer"), "not-looked-at");
    #[cfg(windows)]
    drop(keep);
    let names = names(dir.path());
    assert!(
        names.iter().all(|n| !n.starts_with("ckpt-aside-")),
        "a stray aside was left: {names:?}"
    );
    assert_eq!(names.len(), 2, "{names:?}");
}

/// The same for a link that is being replaced by a link: the file that took
/// the name is left alone, the old entry is gone, and the guard is asked.
#[test]
fn a_file_created_in_the_gap_of_a_link_replacement_is_left_alone() {
    let dir = TempDir::new("gap-link");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let _gap = Gap::play(move || std::fs::write(path.join("f.txt"), b"newcomer").unwrap());
    let asked = Cell::new(0);
    let error = root
        .create_symlink_replacing("f.txt", "elsewhere", &|existing| {
            asked.set(asked.get() + 1);
            accepts_only_old(existing)
        })
        .expect_err("the replacement must fail");
    assert_eq!(error.code, REPLACED_HALF_DONE, "{}", error.message);
    assert_eq!(detail(&error, "reason"), "name-taken");
    assert_eq!(detail(&error, "newcomer"), "not-the-checked-content");
    assert_eq!(detail(&error, "link_target"), "elsewhere");
    assert_eq!(asked.get(), 2);
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"newcomer"
    );
    assert_eq!(names(dir.path()), ["f.txt"], "no ckpt-aside-*");
}

// ---- item 7: errors that are not "name taken" after the old entry was vacated ----

/// L11. Any other failure of the rename, after the old file was moved aside,
/// gives it back under its own name; nothing is left behind and the message
/// says so. (The staged file vanishes in the gap, which makes the rename fail
/// with "not found".)
#[cfg(unix)]
#[test]
fn another_failure_after_the_move_aside_puts_the_old_file_back() {
    let dir = TempDir::new("gap-fail");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let _gap = Gap::play(move || {
        std::fs::remove_file(path.join(staged_in(&path))).unwrap();
    });
    let error = replace(&root, &accepts_all);
    assert_ne!(error.code, REPLACED_HALF_DONE, "{}", error.message);
    assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"old");
    assert_eq!(names(dir.path()), ["f.txt"], "no ckpt-aside-* is left");
    assert!(
        error
            .message
            .contains("put back under its own name, whole and unchanged"),
        "{}",
        error.message
    );
}

/// L12. The link cannot be created (the target is longer than the system
/// allows) after the old file was moved aside: the old file is given back.
#[cfg(unix)]
#[test]
fn a_link_that_cannot_be_created_puts_the_old_file_back() {
    let dir = TempDir::new("link-fail");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let target = "t".repeat(5000);
    let error = root
        .create_symlink_replacing("f.txt", &target, &accepts_all)
        .expect_err("a 5000 byte target must be refused by the system");
    assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"old");
    assert_eq!(names(dir.path()), ["f.txt"], "no ckpt-aside-* is left");
    assert!(
        error
            .message
            .contains("put back under its own name, whole and unchanged"),
        "{}",
        error.message
    );
}

/// Windows: the same failure comes after the old file was deleted, and the
/// error says that instead of a bare "create symlink failed".
#[cfg(windows)]
#[test]
fn a_link_that_cannot_be_created_says_the_old_entry_is_gone() {
    let dir = TempDir::new("link-fail");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let target = "t".repeat(40_000);
    let error = root
        .create_symlink_replacing("f.txt", &target, &accepts_all)
        .expect_err("a 40000 character target must be refused by the system");
    assert_eq!(error.code, REPLACED_HALF_DONE, "{}", error.message);
    assert_eq!(detail(&error, "reason"), "failed");
    assert!(
        error.message.contains("removed from disk"),
        "{}",
        error.message
    );
    assert!(!dir.path().join("f.txt").exists());
}

/// L13. A directory at the name is refused before displacement.
#[test]
fn a_directory_at_the_name_is_refused_and_left_exactly_as_it_is() {
    let dir = TempDir::new("directory");
    std::fs::create_dir(dir.path().join("f.txt")).unwrap();
    std::fs::write(dir.path().join("f.txt").join("inner"), b"unsaved work").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let error = replace(&root, &accepts_all);
    assert_eq!(error.code, "fs/type-mismatch", "{}", error.message);
    assert!(!error.message.contains("moved aside"), "{}", error.message);
    assert!(dir.path().join("f.txt").is_dir());
    assert_eq!(
        std::fs::read(dir.path().join("f.txt").join("inner")).unwrap(),
        b"unsaved work"
    );
    assert_eq!(
        names(dir.path()),
        ["f.txt"],
        "no ckpt-aside-*, no staged file"
    );
}

#[test]
fn a_directory_at_the_staging_name_is_refused_before_displacement() {
    use super::WriteStagingPhase;

    let dir = TempDir::new("staging-directory");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let mut staged = String::new();
    let err = root
        .durable_write_replacing_with_staging_check(
            "f.txt",
            b"new",
            None,
            PublishOptions::ATOMIC_ONLY,
            &accepts_all,
            &mut |_, name, phase| {
                if matches!(phase, WriteStagingPhase::BeforeReplace) {
                    staged = name.to_string();
                    let path = dir.path().join(name);
                    std::fs::remove_file(&path).unwrap();
                    std::fs::create_dir(&path).unwrap();
                    std::fs::write(path.join("inner"), b"other work").unwrap();
                }
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(err.code, "fs/type-mismatch", "{}", err.message);
    assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"old");
    assert_eq!(
        std::fs::read(dir.path().join(staged).join("inner")).unwrap(),
        b"other work"
    );
}

// ---- S4-4: one consistent statement of what became of a refused file (Linux) ----

#[cfg(unix)]
fn refuse_everything(_: Existing<'_>) -> Result<(), CheckpointError> {
    Err(checkpoint_format::error::refusal(
        "test/refused",
        "refusing to delete f.txt: it was changed after the rescue was taken",
        checkpoint_format::JsonObject::new(),
    ))
}

/// A refused file that was moved aside is put back, and the message says that
/// and nothing that contradicts it.
#[cfg(unix)]
#[test]
fn a_refused_file_that_was_put_back_says_so_once() {
    let dir = TempDir::new("refused-back");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let error = root
        .remove_entry_no_xdev_guarded("f.txt", &refuse_everything)
        .unwrap_err();
    assert_eq!(error.code, "test/refused");
    assert!(
        error.message.ends_with(
            "While it was checked, f.txt was moved aside under a private name; it has been put \
             back under its own name, whole and unchanged."
        ),
        "{}",
        error.message
    );
    assert!(error.detail.get("kept_as").is_none());
    assert_eq!(names(dir.path()), ["f.txt"]);
}

/// A refused file whose name was taken meanwhile is kept whole under a
/// recovery name, and the message says that, and that the other file was not
/// touched; it does not also claim the refused file was untouched.
#[cfg(unix)]
#[test]
fn a_refused_file_kept_under_a_recovery_name_says_exactly_that() {
    let dir = TempDir::new("refused-recovered");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let error = root
        .remove_entry_no_xdev_guarded("f.txt", &|_| {
            std::fs::write(path.join("f.txt"), b"another file").unwrap();
            refuse_everything(Existing::Absent)
        })
        .unwrap_err();
    let kept = detail(&error, "kept_as").to_string();
    assert!(kept.starts_with("ckpt-recovered-"), "{kept}");
    assert!(
        error.message.ends_with(&format!(
            "While it was checked, f.txt was moved aside under a private name, and the name \
             has been taken by another file since, so it could not be put back there: it is \
             kept, whole and unchanged, as {kept}. The other file was not touched."
        )),
        "{}",
        error.message
    );
    assert!(!error.message.contains("NOT touched"), "{}", error.message);
    assert_eq!(std::fs::read(dir.path().join(&kept)).unwrap(), b"old");
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"another file"
    );
}

/// Neither rename can be done (the directory stopped accepting new names while
/// the file was checked): the file is still at its private name, and the
/// message names that name.
#[cfg(unix)]
#[test]
fn a_refused_file_that_could_not_be_moved_back_names_the_private_name() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("refused-stuck");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let error = root
        .remove_entry_no_xdev_guarded("f.txt", &|_| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o555)).unwrap();
            refuse_everything(Existing::Absent)
        })
        .unwrap_err();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let names = names(dir.path());
    if names == ["f.txt"] {
        return; // running as a user the mode does not bind (root)
    }
    let kept = detail(&error, "kept_as").to_string();
    assert!(kept.starts_with("ckpt-aside-"), "{kept}");
    assert_eq!(names, std::slice::from_ref(&kept));
    assert!(
        error.message.ends_with(&format!(
            "While it was checked, f.txt was moved aside under a private name, and it could \
             not be put back under its own name or given a recovery name: it is still there, \
             whole and unchanged, as {kept}."
        )),
        "{}",
        error.message
    );
    assert_eq!(std::fs::read(dir.path().join(&kept)).unwrap(), b"old");
}

/// The old file has gone and the command may wait for nobody any more: the new
/// one is still placed, with what is kept back for that.
#[cfg(windows)]
#[test]
fn a_replacement_is_finished_when_nothing_may_wait_any_more() {
    use crate::wait_limit::{next_wait, within, Limits};
    let dir = TempDir::new("spent");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let spent = || {
        let now = std::time::Instant::now();
        crate::backend::windows_impl::charge_wait(now, now + Limits::COMMAND.all);
        assert!(next_wait().is_zero());
    };
    let _gap = Gap::play(spent);
    within(Limits::COMMAND, || {
        root.durable_write_replacing(
            "f.txt",
            b"new",
            None,
            PublishOptions::ATOMIC_ONLY,
            &accepts_only_old,
        )
    })
    .unwrap();
    assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"new");
    assert_eq!(names(dir.path()), ["f.txt"]);
}

/// The ordinary case: the new entry is in place and nothing else is left (no
/// moved-aside copy, no staged file), for a file and for a link.
#[test]
fn a_replacement_that_succeeds_leaves_only_the_new_entry() {
    let dir = TempDir::new("success");
    std::fs::write(dir.path().join("f.txt"), b"old").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    root.durable_write_replacing(
        "f.txt",
        b"new",
        None,
        PublishOptions::ATOMIC_ONLY,
        &accepts_only_old,
    )
    .unwrap();
    assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"new");
    assert_eq!(names(dir.path()), ["f.txt"]);

    std::fs::write(dir.path().join("g.txt"), b"old").unwrap();
    root.create_symlink_replacing("g.txt", "elsewhere", &accepts_only_old)
        .unwrap();
    assert_eq!(
        std::fs::read_link(dir.path().join("g.txt")).unwrap(),
        Path::new("elsewhere")
    );
    assert_eq!(names(dir.path()), ["f.txt", "g.txt"]);
}

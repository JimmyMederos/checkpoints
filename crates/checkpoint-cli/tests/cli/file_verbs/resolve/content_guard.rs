use super::super::support::{run, run_paused};
#[cfg(unix)]
use super::super::support::{run_crash, TempDir};
use super::{
    age, assert_stopped_untouched, code_of, edit_all, edited, files, interrupted_load, phase,
    project, rescues_made_since, saved, some_rescue_holds, write, LOAD_YES,
};
#[cfg(unix)]
use std::path::PathBuf;

// ---------------------------------------------------------------------------
// R9: released only when the tree has been looked at again
// ---------------------------------------------------------------------------

#[test]
fn the_record_is_kept_when_the_tree_no_longer_matches_after_the_writes() {
    let temp = interrupted_load("resolve-unverified");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:written-before-verify", &args, || {
        // A program re-writes a file the restore had written.
        write(&temp, "c.txt", "someone else wrote this\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/outcome-unverified",
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("c.txt"), "{}", out.stderr);
    assert_ne!(phase(&temp), "complete");
    let save = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(code_of(&save), "save/interrupted-restore-present");
    // The same command, run again, converges.
    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), saved());
    assert_eq!(phase(&temp), "complete");
}

/// The reviewer's repro. A `--continue` rescues the tree, then (paused just
/// before the unlink) the person edits `extra.txt`, a file the restore is about
/// to delete. The edit is in no rescue, so the file must be left alone, the
/// refusal must say which file and that it was not touched, and the record
/// must stay so the next `--continue` rescues the edit and carries on.
/// (Fails on 73aa206: the edit was deleted and the run reported success.)
#[test]
fn a_file_edited_after_the_rescue_is_not_deleted_by_continue() {
    let temp = interrupted_load("s2-delete-continue");
    write(&temp, "extra.txt", "user extra\n");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        write(&temp, "extra.txt", "LATE EDIT\n");
    });
    assert_stopped_untouched(&out, "extra.txt");
    assert_eq!(files(&temp)["extra.txt"], "LATE EDIT\n");
    assert_ne!(phase(&temp), "complete");

    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), saved());
    // The stopped pass's rescue holds what it saw; the next one holds the edit.
    let rescues = rescues_made_since(&temp, &[]);
    assert!(
        some_rescue_holds(&rescues, "extra.txt", "user extra\n"),
        "{rescues:?}"
    );
    assert!(
        some_rescue_holds(&rescues, "extra.txt", "LATE EDIT\n"),
        "{rescues:?}"
    );
}

/// The overwrite side: the person edits files after the new rescue and before
/// the replacing rename (paused after the blob is read and checked).
#[test]
fn a_file_edited_after_the_rescue_is_not_overwritten_by_continue() {
    let temp = interrupted_load("s2-overwrite-continue");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "materialize:before-file-publish", &args, || {
        for name in ["b.txt", "c.txt", "dir/d.txt"] {
            write(&temp, name, &format!("LATE EDIT {name}\n"));
        }
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert!(
        out.stderr
            .contains("This path was not deleted or overwritten"),
        "{}",
        out.stderr
    );
    // Nothing the person wrote was replaced.
    let now = files(&temp);
    for name in ["b.txt", "c.txt", "dir/d.txt"] {
        assert_eq!(now[name], format!("LATE EDIT {name}\n"), "{now:?}");
    }
    assert_ne!(phase(&temp), "complete");
    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), saved());
    let rescues = rescues_made_since(&temp, &[]);
    for name in ["b.txt", "c.txt", "dir/d.txt"] {
        assert!(
            some_rescue_holds(&rescues, name, &format!("LATE EDIT {name}\n")),
            "{name}: {rescues:?}"
        );
    }
}

/// The same for `--abort`, which puts the pre-restore tree back over the
/// files the restore had already switched.
#[test]
fn a_file_edited_after_the_rescue_is_not_overwritten_by_abort() {
    let temp = interrupted_load("s2-overwrite-abort");
    let args = ["load", "--abort", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "materialize:before-file-publish", &args, || {
        write(&temp, "a.txt", "LATE EDIT a.txt\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert_eq!(files(&temp)["a.txt"], "LATE EDIT a.txt\n");
    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), edited());
    let rescues = rescues_made_since(&temp, &[]);
    assert!(
        some_rescue_holds(&rescues, "a.txt", "LATE EDIT a.txt\n"),
        "{rescues:?}"
    );
}

/// Not only resolutions: an ordinary `load` loses the same edit the same way.
#[test]
fn an_ordinary_load_does_not_delete_or_overwrite_a_file_edited_after_its_rescue() {
    // Delete.
    let temp = project("s2-plain-delete");
    edit_all(&temp);
    write(&temp, "extra.txt", "user extra\n");
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &LOAD_YES, || {
        write(&temp, "extra.txt", "LATE EDIT\n");
    });
    assert_stopped_untouched(&out, "extra.txt");
    assert_eq!(files(&temp)["extra.txt"], "LATE EDIT\n");
    assert_ne!(phase(&temp), "complete");

    // Overwrite.
    let temp = project("s2-plain-overwrite");
    edit_all(&temp);
    let out = run_paused(
        &temp.0,
        "materialize:before-file-publish",
        &LOAD_YES,
        || {
            for name in ["a.txt", "b.txt", "c.txt", "dir/d.txt"] {
                write(&temp, name, &format!("LATE EDIT {name}\n"));
            }
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    let now = files(&temp);
    for name in ["a.txt", "b.txt", "c.txt", "dir/d.txt"] {
        assert_eq!(now[name], format!("LATE EDIT {name}\n"), "{now:?}");
    }
}

/// A file created after the rescue, where the restore would write (nothing was
/// there when the rescue was taken): also not replaced.
#[test]
fn a_file_created_after_the_rescue_where_the_restore_writes_is_not_replaced() {
    let temp = project("s2-created-late");
    std::fs::remove_file(temp.0.join("work/c.txt")).unwrap();
    let out = run_paused(
        &temp.0,
        "materialize:before-file-publish",
        &LOAD_YES,
        || {
            write(&temp, "c.txt", "LATE CREATED\n");
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert_eq!(files(&temp)["c.txt"], "LATE CREATED\n");
}

/// An edit of the SAME SIZE whose modification time is put back to what it was
/// (what an editor that preserves times, or `touch -r`, leaves): the size and
/// the times say "unchanged". Linux's change time cannot be put back, and on
/// Windows the content is compared, so it is caught on both.
#[test]
fn a_same_size_edit_with_the_old_modification_time_put_back_is_still_caught() {
    let temp = interrupted_load("s2-forged-mtime");
    write(&temp, "extra.txt", "user extra\n");
    age(&temp, "extra.txt");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        write(&temp, "extra.txt", "LATE EDIT!\n");
        age(&temp, "extra.txt");
    });
    assert_stopped_untouched(&out, "extra.txt");
    assert_eq!(files(&temp)["extra.txt"], "LATE EDIT!\n");
}

/// The other half of the claim: a file that did NOT change is deleted as
/// before, old or recent, so the check costs a restore nothing when nobody
/// touched anything.
#[test]
fn an_untouched_file_is_still_deleted_and_overwritten() {
    for old in [false, true] {
        let temp = interrupted_load("s2-untouched");
        write(&temp, "extra.txt", "user extra\n");
        if old {
            age(&temp, "extra.txt");
            age(&temp, "b.txt");
        }
        let out = run(
            &temp.0,
            &["load", "--continue", "--yes", "--confirm-unusual"],
        );
        assert_eq!(out.code, 0, "old={old}: {}{}", out.stdout, out.stderr);
        assert_eq!(files(&temp), saved());
    }
}

/// A name that is a symlink when the rescue is taken and a different symlink
/// (or a file) when the restore gets to it is not unlinked.
#[cfg(unix)]
#[test]
fn a_link_swapped_after_the_rescue_is_not_deleted() {
    let temp = interrupted_load("s2-link-swapped");
    let work = temp.0.join("work");
    std::os::unix::fs::symlink("elsewhere-1", work.join("ln")).unwrap();
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        std::fs::remove_file(work.join("ln")).unwrap();
        std::os::unix::fs::symlink("elsewhere-2", work.join("ln")).unwrap();
    });
    assert_stopped_untouched(&out, "ln");
    assert_eq!(
        std::fs::read_link(work.join("ln")).unwrap(),
        PathBuf::from("elsewhere-2")
    );
    // And replaced by a regular file with the same name.
    let temp = interrupted_load("s2-link-to-file");
    let work = temp.0.join("work");
    std::os::unix::fs::symlink("elsewhere-1", work.join("ln")).unwrap();
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        std::fs::remove_file(work.join("ln")).unwrap();
        std::fs::write(work.join("ln"), "now a file\n").unwrap();
    });
    assert_stopped_untouched(&out, "ln");
    assert_eq!(
        std::fs::read_to_string(work.join("ln")).unwrap(),
        "now a file\n"
    );
}

/// A hard link to the file being deleted went away after the rescue: that
/// moves the file's change time and says nothing about its content, so it
/// neither stops the delete nor lets a real edit through.
#[cfg(unix)]
#[test]
fn another_name_of_a_hard_linked_file_going_does_not_stop_the_delete() {
    let temp = interrupted_load("s2-hardlink");
    let work = temp.0.join("work");
    write(&temp, "extra.txt", "user extra\n");
    age(&temp, "extra.txt");
    std::fs::hard_link(work.join("extra.txt"), work.join("extra-link.txt")).unwrap();
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        std::fs::remove_file(work.join("extra-link.txt")).unwrap();
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(files(&temp), saved());

    let temp = interrupted_load("s2-hardlink-edit");
    let work = temp.0.join("work");
    write(&temp, "extra.txt", "user extra\n");
    age(&temp, "extra.txt");
    std::fs::hard_link(work.join("extra.txt"), work.join("extra-link.txt")).unwrap();
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        std::fs::write(work.join("extra.txt"), "LATE EDIT!\n").unwrap();
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
}

/// R4 / `verify_outcome`: a path the plan deleted that is there again when the
/// tree is looked at is not "done": the record is kept. (Survivor: the check
/// that a deleted path is still gone.)
#[test]
fn a_deleted_file_that_reappears_before_the_final_look_keeps_the_record() {
    let temp = interrupted_load("m5-reappears");
    write(&temp, "extra.txt", "user extra\n");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:written-before-verify", &args, || {
        // `extra.txt` was deleted by the pass; a program writes it again.
        assert!(!temp.0.join("work/extra.txt").exists());
        write(&temp, "extra.txt", "it came back\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/outcome-unverified",
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("extra.txt"), "{}", out.stderr);
    assert_ne!(phase(&temp), "complete");
    // The next pass rescues it and finishes.
    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), saved());
    assert_eq!(phase(&temp), "complete");
}

// ---------------------------------------------------------------------------
// Review 1: more proofs for the fixes themselves
// ---------------------------------------------------------------------------

/// The look at each path is taken BEFORE the rescue: an edit made after the
/// rescue was taken and before the intent was recorded is still caught at the
/// unlink. (A look taken after the rescue would not see the edit as a change.)
#[test]
fn an_edit_between_the_rescue_and_the_intent_is_caught_at_the_unlink() {
    let temp = project("s2-order");
    edit_all(&temp);
    write(&temp, "extra.txt", "user extra\n");
    let out = run_paused(&temp.0, "restore:rescued-before-intent", &LOAD_YES, || {
        write(&temp, "extra.txt", "EDITED AFTER THE RESCUE\n");
        write(&temp, "b.txt", "EDITED AFTER THE RESCUE\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    let now = files(&temp);
    assert_eq!(now["b.txt"], "EDITED AFTER THE RESCUE\n");
    if now.contains_key("extra.txt") {
        assert_eq!(now["extra.txt"], "EDITED AFTER THE RESCUE\n");
    }
}

/// The link side of the write pass: a symlink the checkpoint holds replaces
/// whatever is at its name, and the replaced entry must be what the rescue
/// held (a link with that target). A name that became a regular file, or a
/// link with another target, after the rescue is not replaced.
#[cfg(unix)]
#[test]
fn a_link_is_not_written_over_an_entry_that_changed_after_the_rescue() {
    // Saved: `ln` -> `a.txt`. On disk when the restore starts: `ln` -> `old`.
    for late in ["file", "other-link"] {
        let temp = TempDir::new(&format!("s2-link-write-{late}"));
        write(&temp, "a.txt", "saved a\n");
        let work = temp.0.join("work");
        std::os::unix::fs::symlink("a.txt", work.join("ln")).unwrap();
        assert_eq!(run(&temp.0, &["init", "--project", "resolve"]).code, 0);
        let save = run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"],
        );
        assert_eq!(save.code, 0, "{}", save.stderr);
        std::fs::remove_file(work.join("ln")).unwrap();
        std::os::unix::fs::symlink("old", work.join("ln")).unwrap();
        let out = run_paused(&temp.0, "materialize:pre-link-publish", &LOAD_YES, || {
            std::fs::remove_file(work.join("ln")).unwrap();
            if late == "file" {
                std::fs::write(work.join("ln"), "LATE FILE\n").unwrap();
            } else {
                std::os::unix::fs::symlink("newer", work.join("ln")).unwrap();
            }
        });
        assert_eq!(out.code, 1, "{late}: {}{}", out.stdout, out.stderr);
        assert_eq!(
            code_of(&out),
            "restore/changed-after-rescue",
            "{late}: {}",
            out.stderr
        );
        assert!(
            out.stderr
                .contains("This path was not deleted or overwritten"),
            "{late}: {}",
            out.stderr
        );
        if late == "file" {
            assert_eq!(
                std::fs::read_to_string(work.join("ln")).unwrap(),
                "LATE FILE\n"
            );
        } else {
            assert_eq!(
                std::fs::read_link(work.join("ln")).unwrap(),
                PathBuf::from("newer")
            );
        }
    }
}

/// And untouched, the link is replaced as before.
#[cfg(unix)]
#[test]
fn an_untouched_link_is_still_rewritten() {
    let temp = TempDir::new("s2-link-untouched");
    write(&temp, "a.txt", "saved a\n");
    let work = temp.0.join("work");
    std::os::unix::fs::symlink("a.txt", work.join("ln")).unwrap();
    assert_eq!(run(&temp.0, &["init", "--project", "resolve"]).code, 0);
    assert_eq!(
        run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"]
        )
        .code,
        0
    );
    std::fs::remove_file(work.join("ln")).unwrap();
    std::os::unix::fs::symlink("old", work.join("ln")).unwrap();
    let out = run(&temp.0, &LOAD_YES);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        std::fs::read_link(work.join("ln")).unwrap(),
        PathBuf::from("a.txt")
    );
}

/// A link created after the rescue where the restore writes one is not
/// replaced either (nothing was there when the rescue was taken).
#[cfg(unix)]
#[test]
fn a_link_created_after_the_rescue_where_the_restore_writes_a_link_is_not_replaced() {
    let temp = TempDir::new("s2-link-created-late");
    write(&temp, "a.txt", "saved a\n");
    let work = temp.0.join("work");
    std::os::unix::fs::symlink("a.txt", work.join("ln")).unwrap();
    assert_eq!(run(&temp.0, &["init", "--project", "resolve"]).code, 0);
    assert_eq!(
        run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"]
        )
        .code,
        0
    );
    std::fs::remove_file(work.join("ln")).unwrap();
    let out = run_paused(&temp.0, "materialize:pre-link-publish", &LOAD_YES, || {
        std::os::unix::fs::symlink("LATE", work.join("ln")).unwrap();
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert_eq!(
        std::fs::read_link(work.join("ln")).unwrap(),
        PathBuf::from("LATE")
    );
}

/// The final look at the tree checks links too: a link the pass wrote that
/// points somewhere else by then keeps the record. (Needs symlinks, so it runs
/// where they are allowed.)
#[cfg(unix)]
#[test]
fn a_link_retargeted_before_the_final_look_keeps_the_record() {
    let temp = project("s2-link-verify");
    let work = temp.0.join("work");
    std::os::unix::fs::symlink("a.txt", work.join("ln")).unwrap();
    assert_eq!(
        run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"]
        )
        .code,
        0
    );
    edit_all(&temp);
    std::fs::remove_file(work.join("ln")).unwrap();
    std::os::unix::fs::symlink("old", work.join("ln")).unwrap();
    let killed = run_crash(&temp.0, "restore:deletes-done-writes-pending", &LOAD_YES);
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:written-before-verify", &args, || {
        std::fs::remove_file(work.join("ln")).unwrap();
        std::os::unix::fs::symlink("somewhere-else", work.join("ln")).unwrap();
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/outcome-unverified",
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("ln"), "{}", out.stderr);
    assert_ne!(phase(&temp), "complete");
    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(
        std::fs::read_link(work.join("ln")).unwrap(),
        PathBuf::from("a.txt")
    );
}

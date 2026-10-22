//! Files Windows will not let a restore delete or replace (PR #3 review, F1;
//! docs/HAZARDS.md W2, W4). Real binary, real attributes, real handles with
//! real share modes, real pause seams. The old behaviour was: stop part way
//! (earlier files already switched), leave an interrupted restore that blocked
//! the whole store, and let `ckpt save` record the mixture.

#![cfg(windows)]
// `set_readonly(false)` warns about Unix world-writability; this file is Windows-only.
#![allow(clippy::permissions_set_readonly_false)]

mod windows_common;

use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use windows_common::{ckpt, ckpt_paused, must_succeed, project_with, read, Scratch};

fn set_read_only(path: &Path, on: bool) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(on);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// Three saved files, all edited afterwards, so that a restore has real work on
/// every one of them and a half-done restore would be visible.
fn edited_project(scratch: &Scratch) -> std::path::PathBuf {
    let project = project_with(
        scratch,
        "proj",
        &[
            ("a.txt", "saved a"),
            ("b.txt", "saved b"),
            ("c.txt", "saved c"),
        ],
    );
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(project.join(name), format!("edited {name}")).unwrap();
    }
    project
}

fn assert_untouched(project: &Path) {
    for name in ["a.txt", "b.txt", "c.txt"] {
        assert_eq!(read(project.join(name)), format!("edited {name}"), "{name}");
    }
    assert!(
        !project
            .join(".checkpoints/restore/restore-intent.json")
            .exists(),
        "no interrupted restore may be on record"
    );
}

fn no_rescue_head(project: &Path) {
    let heads = must_succeed(ckpt(project, &["heads", "--all"]));
    assert!(!heads.stdout.contains("pre-restore"), "{}", heads.text());
}

const RESTORE: [&str; 3] = ["restore-files", "--yes", "--confirm-unusual"];

/// W4. A read-only file in the way: every verb that would replace it refuses
/// BEFORE any change, `--dry-run` included, naming the file and the fix. No
/// other file is touched (the old restore had already switched `a.txt`), no
/// rescue head, no restore record, so `save` and everything else still work;
/// once the person clears the attribute the same command completes.
#[test]
fn a_read_only_file_is_refused_up_front_and_nothing_is_changed() {
    let scratch = Scratch::new("blocked-read-only");
    let project = edited_project(&scratch);
    set_read_only(&project.join("b.txt"), true);

    for args in [
        vec!["restore-files", "--dry-run"],
        RESTORE.to_vec(),
        vec!["load", "main", "--yes", "--confirm-unusual"],
        vec!["load", "main", "--dry-run"],
        vec!["take", "main", "--yes", "--", "b.txt"],
    ] {
        let out = ckpt(&project, &args);
        assert_eq!(out.code, 1, "{args:?}\n{}", out.text());
        assert!(
            out.stderr.contains("restore/files-blocked"),
            "{args:?}\n{}",
            out.text()
        );
        assert!(out.stderr.contains("b.txt"), "{args:?}\n{}", out.text());
        assert!(out.stderr.contains("attrib -R"), "{args:?}\n{}", out.text());
        assert!(
            !out.stderr.contains("a.txt"),
            "only the blocked file is named"
        );
        assert_untouched(&project);
        no_rescue_head(&project);
    }

    // `take` of paths that avoid the blocked file is not blocked by it.
    must_succeed(ckpt(&project, &["take", "main", "--yes", "--", "a.txt"]));
    assert_eq!(read(project.join("a.txt")), "saved a");
    assert_eq!(read(project.join("b.txt")), "edited b.txt");

    // The fix the message names, then the same restore completes.
    set_read_only(&project.join("b.txt"), false);
    let done = must_succeed(ckpt(&project, &RESTORE));
    assert!(done.stdout.contains("wrote"), "{}", done.text());
    for (name, text) in [
        ("a.txt", "saved a"),
        ("b.txt", "saved b"),
        ("c.txt", "saved c"),
    ] {
        assert_eq!(read(project.join(name)), text);
    }
}

/// W2. A file another program holds open without sharing (here `FILE_SHARE_READ`
/// only): refused up front, naming the file; closing it lets the restore run.
#[test]
fn a_file_held_open_without_sharing_is_refused_up_front_and_nothing_is_changed() {
    let scratch = Scratch::new("blocked-held-open");
    let project = edited_project(&scratch);
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ: no write, no delete
        .open(project.join("c.txt"))
        .unwrap();

    for args in [vec!["restore-files", "--dry-run"], RESTORE.to_vec()] {
        let out = ckpt(&project, &args);
        assert_eq!(out.code, 1, "{args:?}\n{}", out.text());
        assert!(
            out.stderr.contains("restore/files-blocked"),
            "{}",
            out.text()
        );
        assert!(out.stderr.contains("c.txt"), "{}", out.text());
        assert!(out.stderr.contains("held open"), "{}", out.text());
        assert_untouched(&project);
        no_rescue_head(&project);
    }
    // A program that shares write and delete does not block the restore.
    drop(holder);
    let friendly = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(7)
        .open(project.join("c.txt"))
        .unwrap();
    must_succeed(ckpt(&project, &RESTORE));
    drop(friendly);
    assert_eq!(read(project.join("c.txt")), "saved c");
}

/// W2, the race. A program opens `c.txt` AFTER the restore was planned, while
/// the rescue was being made (the pause is that window). The second preflight,
/// run before the restore is recorded, refuses: nothing changed, no
/// interrupted restore, a spare rescue head only. Without it the restore
/// would have switched `a.txt` and `b.txt` and then stopped.
#[test]
fn a_file_opened_during_the_rescue_still_stops_the_restore_before_anything_changes() {
    let scratch = Scratch::new("blocked-race-rescue");
    let project = edited_project(&scratch);
    let mut holder = None;
    let out = ckpt_paused(&project, "restore:rescued-before-intent", &RESTORE, || {
        holder = Some(
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(project.join("c.txt"))
                .unwrap(),
        );
    });
    assert_eq!(out.code, 1, "{}", out.text());
    assert!(
        out.stderr.contains("restore/files-blocked"),
        "{}",
        out.text()
    );
    assert!(out.stderr.contains("c.txt"), "{}", out.text());
    assert_untouched(&project);

    // Nothing is blocked: the restore runs once the holder is gone, and
    // `save` works (no interrupted restore is on record).
    drop(holder);
    must_succeed(ckpt(&project, &RESTORE));
    assert_eq!(read(project.join("c.txt")), "saved c");
    must_succeed(ckpt(&project, &["save", "-m", "free to save"]));
}

/// F1 end to end, the case no preflight can close: a program opens `c.txt`
/// after the last check, while files are being written. The restore stops part
/// way and an interrupted restore is recorded. The refusal for every later
/// restore AND `ckpt save` now says exactly what is half done, names the rescue
/// head, and the manual steps it gives work.
#[test]
fn a_restore_stopped_part_way_by_a_late_holder_is_explained_and_its_steps_work() {
    let scratch = Scratch::new("blocked-late-holder");
    let project = edited_project(&scratch);
    let mut holder = None;
    // `materialize:before-file-publish` fires as the write pass is about to
    // publish a file: after both preflights, inside the recorded restore.
    let out = ckpt_paused(
        &project,
        "materialize:before-file-publish",
        &RESTORE,
        || {
            holder = Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(1)
                    .open(project.join("c.txt"))
                    .unwrap(),
            );
        },
    );
    assert_eq!(out.code, 1, "{}", out.text());
    assert!(
        out.stderr.contains("restore/write-failed"),
        "{}",
        out.text()
    );

    // The restore stopped part way: save refuses, and says what to do.
    let save = ckpt(&project, &["save", "-m", "mixed"]);
    assert_eq!(save.code, 1, "{}", save.text());
    assert!(
        save.stderr.contains("save/interrupted-restore-present"),
        "{}",
        save.text()
    );
    assert!(save.stderr.contains("pre-restore-"), "{}", save.text());
    assert!(
        save.stderr.contains("ckpt restore-files --continue"),
        "{}",
        save.text()
    );
    assert!(save.stderr.contains("phase \"writing\""), "{}", save.text());
    let again = ckpt(&project, &RESTORE);
    assert_eq!(again.code, 1, "{}", again.text());
    assert!(
        again.stderr.contains("restore/incomplete-restore-present"),
        "{}",
        again.text()
    );
    assert!(
        !again.stderr.contains("re-run with resume"),
        "{}",
        again.text()
    );

    // The manual steps: close the holder, delete the record, run again.
    drop(holder);
    std::fs::remove_file(project.join(".checkpoints/restore/restore-intent.json")).unwrap();
    must_succeed(ckpt(&project, &RESTORE));
    for (name, text) in [
        ("a.txt", "saved a"),
        ("b.txt", "saved b"),
        ("c.txt", "saved c"),
    ] {
        assert_eq!(read(project.join(name)), text);
    }
    must_succeed(ckpt(&project, &["save", "-m", "after"]));
}

/// Kills and reaps a child when dropped, so a failing assertion cannot leave a
/// program running out of a scratch directory.
struct KillOnDrop(std::process::Child);

impl KillOnDrop {
    fn stop(mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// W2, PR #3 review 2 item 2. A program that is RUNNING out of the tree: a
/// DELETE open of its image succeeds, so the old preflight called it free and
/// the restore stopped at the rename, after other files were already
/// switched. Now the dry run and the real run refuse up front, naming it,
/// nothing is changed and no interrupted restore is on record; once the
/// program exits the same restore completes.
#[test]
fn a_running_executable_is_refused_up_front_and_nothing_is_changed() {
    let scratch = Scratch::new("blocked-running-exe");
    let project = scratch.path("proj");
    std::fs::create_dir_all(&project).unwrap();
    let system = Path::new(r"C:\Windows\System32");
    std::fs::copy(system.join("hostname.exe"), project.join("tool.exe")).unwrap();
    for name in ["a.txt", "z.txt"] {
        std::fs::write(project.join(name), "saved").unwrap();
    }
    must_succeed(ckpt(&project, &["init"]));
    must_succeed(ckpt(&project, &["save", "-m", "first"]));
    // Edit everything, the executable included (a different program).
    std::fs::copy(system.join("ping.exe"), project.join("tool.exe")).unwrap();
    for name in ["a.txt", "z.txt"] {
        std::fs::write(project.join(name), "edited").unwrap();
    }
    let ping_bytes = std::fs::read(project.join("tool.exe")).unwrap();
    let child = KillOnDrop(
        std::process::Command::new(project.join("tool.exe"))
            .args(["-n", "300", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );

    for args in [vec!["restore-files", "--dry-run"], RESTORE.to_vec()] {
        let out = ckpt(&project, &args);
        assert_eq!(out.code, 1, "{args:?}\n{}", out.text());
        assert!(
            out.stderr.contains("restore/files-blocked"),
            "{}",
            out.text()
        );
        assert!(out.stderr.contains("tool.exe"), "{}", out.text());
        for name in ["a.txt", "z.txt"] {
            assert_eq!(read(project.join(name)), "edited", "{name}");
        }
        assert_eq!(std::fs::read(project.join("tool.exe")).unwrap(), ping_bytes);
        assert!(!project
            .join(".checkpoints/restore/restore-intent.json")
            .exists());
        no_rescue_head(&project);
    }
    // The program exits; the same restore completes.
    child.stop();
    must_succeed(ckpt(&project, &RESTORE));
    assert_eq!(read(project.join("a.txt")), "saved");
    assert_eq!(
        std::fs::read(project.join("tool.exe")).unwrap(),
        std::fs::read(system.join("hostname.exe")).unwrap()
    );
}

/// W16 (closed by PR #4 review 2, S2-2). A program that holds a file open for
/// writing and shares everything used to NOT block a restore: the file was
/// replaced under it and whatever the program wrote through its handle
/// afterwards went to the unlinked old file and was lost without a word. The
/// restore now looks at every file it deletes or replaces through a handle
/// that denies writers, so such a program is found: the restore is refused
/// BEFORE anything changes (`restore/files-blocked`), the file keeps its
/// bytes and the program keeps writing into the file the name denotes.
#[test]
fn a_holder_that_has_the_file_open_for_writing_stops_the_restore_up_front() {
    use std::io::{Read, Seek, SeekFrom, Write};
    let scratch = Scratch::new("holder-loses-writes");
    let project = project_with(
        &scratch,
        "proj",
        &[
            (
                "doc.txt", "one
",
            ),
            ("other.txt", "x"),
        ],
    );
    must_succeed(ckpt(&project, &["fork", "main", "one", "--yes"]));
    std::fs::write(
        project.join("doc.txt"),
        "two
",
    )
    .unwrap();
    must_succeed(ckpt(&project, &["save", "-m", "two"]));

    // Read, write and delete all shared: an editor, a scanner, a log writer.
    let mut holder = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(7)
        .open(project.join("doc.txt"))
        .unwrap();

    for args in [
        vec!["restore-files", "one", "--dry-run"],
        vec!["restore-files", "one", "--yes"],
    ] {
        let out = ckpt(&project, &args);
        assert_eq!(
            out.code,
            1,
            "{args:?}
{}",
            out.text()
        );
        assert!(
            out.stderr.contains("restore/files-blocked") && out.stderr.contains("doc.txt"),
            "{}",
            out.text()
        );
        assert!(
            out.stderr.contains("writing to it"),
            "the reason is the writer: {}",
            out.stderr
        );
    }

    // Nothing changed, and the holder's writes land in the file the name
    // denotes.
    assert_eq!(
        read(project.join("doc.txt")),
        "two
"
    );
    holder.seek(SeekFrom::End(0)).unwrap();
    holder
        .write_all(
            b"HELD-WRITE
",
        )
        .unwrap();
    holder.flush().unwrap();
    holder.seek(SeekFrom::Start(0)).unwrap();
    let mut seen = String::new();
    holder.read_to_string(&mut seen).unwrap();
    assert_eq!(
        seen,
        "two
HELD-WRITE
"
    );
    assert_eq!(
        read(project.join("doc.txt")),
        "two
HELD-WRITE
"
    );

    // The program lets go; the same restore completes.
    drop(holder);
    must_succeed(ckpt(&project, &["restore-files", "one", "--yes"]));
    assert_eq!(
        read(project.join("doc.txt")),
        "one
"
    );
}

/// PR #3 review 3, item 5 (docs/CLI.md, HAZARDS W2). The up-front check asks for
/// write access as well as delete, so it is stricter than the OS in two ways,
/// both on purpose and both refused BEFORE anything changes:
///  - a program that holds the file open and shares delete but NOT write is
///    reported held, where a replace would have gone through under it;
///  - a permission that denies this account write access to the file (an ACE
///    `icacls /deny user:(WD,AD)`) is reported denied, where a replace, which
///    needs only DELETE access, would have worked.
///
/// Each is cleared by closing the program or removing the ACE, and the same
/// command then completes.
#[test]
fn a_holder_that_shares_delete_but_not_write_and_a_deny_write_acl_are_refused_up_front() {
    let scratch = Scratch::new("blocked-conservative");
    let project = edited_project(&scratch);

    // ---- a holder that shares read and delete, not write
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1 | 4)
        .open(project.join("b.txt"))
        .unwrap();
    for args in [vec!["restore-files", "--dry-run"], RESTORE.to_vec()] {
        let out = ckpt(&project, &args);
        assert_eq!(out.code, 1, "{args:?}\n{}", out.text());
        assert!(
            out.stderr.contains("restore/files-blocked") && out.stderr.contains("b.txt"),
            "{}",
            out.text()
        );
        assert!(out.stderr.contains("held open"), "{}", out.text());
        assert_untouched(&project);
        no_rescue_head(&project);
    }
    drop(holder);

    // ---- a deny-write ACE on a file
    let user = std::env::var("USERNAME").expect("USERNAME");
    let icacls = |args: &[&str]| {
        let out = std::process::Command::new("icacls")
            .arg(project.join("c.txt"))
            .args(args)
            .output()
            .expect("run icacls");
        assert!(
            out.status.success(),
            "icacls {args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    icacls(&["/deny", &format!("{user}:(WD,AD)")]);
    for args in [vec!["restore-files", "--dry-run"], RESTORE.to_vec()] {
        let out = ckpt(&project, &args);
        assert_eq!(out.code, 1, "{args:?}\n{}", out.text());
        assert!(
            out.stderr.contains("restore/files-blocked") && out.stderr.contains("c.txt"),
            "{}",
            out.text()
        );
        assert!(out.stderr.contains("permissions"), "{}", out.text());
        assert!(
            out.stderr.contains("delete or write access") && out.stderr.contains("asks for both"),
            "the text says what is asked for: {}",
            out.text()
        );
        assert!(
            !out.stderr.contains("a.txt") && !out.stderr.contains("b.txt"),
            "only the blocked file is named: {}",
            out.text()
        );
        assert_untouched(&project);
        no_rescue_head(&project);
    }
    icacls(&["/remove:d", &user]);
    must_succeed(ckpt(&project, &RESTORE));
    assert_eq!(read(project.join("c.txt")), "saved c");
}

//! `--continue` and `--abort` against what Windows really does (docs/HAZARDS.md
//! R1 to R12, W4): a file another program holds open, a read-only attribute, a
//! program that is running from the file the restore wants to replace. Real
//! binary, real handles, real attributes. File names are two or more
//! characters on purpose.

#![cfg(windows)]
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

const RESTORE: [&str; 3] = ["restore-files", "--yes", "--confirm-unusual"];
const RECORD: &str = ".checkpoints/restore/restore-intent.json";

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

/// A restore stopped part way by a program that opened `c.txt` after the last
/// check (the pause is that window). Returns the holder, still open.
fn interrupted_by_a_holder(project: &Path) -> std::fs::File {
    let mut holder = None;
    let out = ckpt_paused(project, "materialize:before-file-publish", &RESTORE, || {
        holder = Some(
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(project.join("c.txt"))
                .unwrap(),
        );
    });
    assert_eq!(out.code, 1, "{}", out.text());
    assert!(project.join(RECORD).exists());
    holder.unwrap()
}

/// The files Windows will not let a restore replace are found by `--continue`
/// and `--abort` BEFORE they change anything, `--dry-run` included, exactly as
/// for a new restore; the record stays; and once the cause is gone the same
/// command finishes. (Killed mutation: skipping the preflight on a resolution.)
#[test]
fn a_file_still_held_open_stops_continue_and_abort_before_anything_changes() {
    let scratch = Scratch::new("resolve-held");
    let project = edited_project(&scratch);
    let holder = interrupted_by_a_holder(&project);
    let record = std::fs::read(project.join(RECORD)).unwrap();
    let tree = |p: &Path| -> Vec<String> {
        ["a.txt", "b.txt", "c.txt"]
            .iter()
            .map(|n| read(p.join(n)))
            .collect()
    };
    let before = tree(&project);

    let check = |flags: &[&str], held: &str| {
        let out = ckpt(&project, flags);
        assert_eq!(out.code, 1, "{flags:?}\n{}", out.text());
        assert!(
            out.stderr.contains("restore/files-blocked"),
            "{flags:?}\n{}",
            out.text()
        );
        assert!(out.stderr.contains(held), "{flags:?}\n{}", out.text());
        assert_eq!(tree(&project), before, "{flags:?}");
        assert_eq!(std::fs::read(project.join(RECORD)).unwrap(), record);
    };
    // `c.txt` is the file the restore still has to replace.
    check(&["restore-files", "--continue", "--dry-run"], "c.txt");
    check(
        &["restore-files", "--continue", "--yes", "--confirm-unusual"],
        "c.txt",
    );
    drop(holder);
    // `--abort` would replace the files the restore had already switched.
    let abort_holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(project.join("a.txt"))
        .unwrap();
    check(&["restore-files", "--abort", "--dry-run"], "a.txt");
    check(
        &["restore-files", "--abort", "--yes", "--confirm-unusual"],
        "a.txt",
    );
    drop(abort_holder);
    let heads = must_succeed(ckpt(&project, &["heads", "--all"]));
    assert_eq!(
        heads.stdout.matches("pre-restore").count(),
        1,
        "{}",
        heads.text()
    );

    must_succeed(ckpt(
        &project,
        &["restore-files", "--continue", "--yes", "--confirm-unusual"],
    ));
    assert_eq!(tree(&project), ["saved a", "saved b", "saved c"]);
    must_succeed(ckpt(&project, &["save", "-m", "after"]));
}

#[test]
fn a_read_only_file_stops_a_resolution_before_anything_changes_and_clearing_it_lets_it_finish() {
    let scratch = Scratch::new("resolve-readonly");
    let project = edited_project(&scratch);
    drop(interrupted_by_a_holder(&project));
    // After the stop: the person marks a file the restore still has to
    // replace read-only (or an editor does).
    set_read_only(&project.join("c.txt"), true);
    let out = ckpt(
        &project,
        &["restore-files", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_eq!(out.code, 1, "{}", out.text());
    assert!(
        out.stderr.contains("restore/files-blocked"),
        "{}",
        out.text()
    );
    assert!(out.stderr.contains("c.txt") && out.stderr.contains("attrib -R"));
    assert_eq!(read(project.join("c.txt")), "edited c.txt");
    set_read_only(&project.join("c.txt"), false);
    must_succeed(ckpt(
        &project,
        &["restore-files", "--abort", "--yes", "--confirm-unusual"],
    ));
    for name in ["a.txt", "b.txt", "c.txt"] {
        assert_eq!(read(project.join(name)), format!("edited {name}"));
    }
}

/// The case the preflight cannot see: a program is RUNNING from a file the
/// restore must replace. The restore is stopped part way by it, `--continue`
/// is stopped by it again (the record stays and says so), and once the program
/// has exited the same command finishes.
#[test]
fn a_running_program_that_wedges_a_restore_is_resolved_once_it_has_exited() {
    let scratch = Scratch::new("resolve-running-exe");
    let project = project_with(
        &scratch,
        "proj",
        &[("a.txt", "saved a"), ("zz.txt", "saved z")],
    );
    // A real executable saved in the project: `ping.exe` waits long enough.
    let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let ping = Path::new(&system).join(r"System32\PING.EXE");
    if !ping.exists() {
        eprintln!("SKIPPED: no ping.exe to run");
        return;
    }
    std::fs::copy(&ping, project.join("tool.exe")).unwrap();
    must_succeed(ckpt(&project, &["save", "-m", "with a program"]));
    // Edit all three; the edited program is the real one plus trailing bytes,
    // which still runs.
    std::fs::write(project.join("a.txt"), "edited a").unwrap();
    std::fs::write(project.join("zz.txt"), "edited z").unwrap();
    let mut edited = std::fs::read(&ping).unwrap();
    edited.extend_from_slice(b"edited");
    std::fs::write(project.join("tool.exe"), &edited).unwrap();
    let mut child = std::process::Command::new(project.join("tool.exe"))
        .args(["-n", "60", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let first = ckpt(&project, &RESTORE);
    if first.code == 0 {
        // This build lets a restore replace a running image: nothing wedged.
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    if !project.join(RECORD).exists() {
        // The preflight sees a running program (PR #3 review 2): the restore
        // is refused before anything changes, so there is nothing to resolve,
        // and it goes through once the program has exited.
        assert!(
            first.stderr.contains("restore/files-blocked") && first.stderr.contains("tool.exe"),
            "{}",
            first.text()
        );
        assert_eq!(read(project.join("a.txt")), "edited a");
        let _ = child.kill();
        let _ = child.wait();
        must_succeed(ckpt(&project, &RESTORE));
        assert_eq!(read(project.join("a.txt")), "saved a");
        return;
    }

    // Still running: the resolution is stopped by the same program, the record
    // stays, and save still refuses.
    let blocked = ckpt(
        &project,
        &["restore-files", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_eq!(blocked.code, 1, "{}", blocked.text());
    assert!(project.join(RECORD).exists());
    let save = ckpt(&project, &["save", "-m", "mixed"]);
    assert!(
        save.stderr.contains("save/interrupted-restore-present"),
        "{}",
        save.text()
    );

    let _ = child.kill();
    let _ = child.wait();
    must_succeed(ckpt(
        &project,
        &["restore-files", "--continue", "--yes", "--confirm-unusual"],
    ));
    assert_eq!(read(project.join("a.txt")), "saved a");
    assert_eq!(read(project.join("zz.txt")), "saved z");
    assert_eq!(
        std::fs::read(project.join("tool.exe")).unwrap(),
        std::fs::read(&ping).unwrap()
    );
    must_succeed(ckpt(&project, &["save", "-m", "after"]));
}

/// The second look. The rescue of a resolution can take long; a program that
/// opens the file it must replace during it stops the run BEFORE the new record
/// replaces the old one (which is left exactly as it was).
#[test]
fn a_file_opened_during_the_rescue_of_a_resolution_leaves_the_old_record_untouched() {
    let scratch = Scratch::new("resolve-late-holder");
    let project = edited_project(&scratch);
    drop(interrupted_by_a_holder(&project));
    let record = std::fs::read(project.join(RECORD)).unwrap();
    let mut holder = None;
    let out = ckpt_paused(
        &project,
        "restore:rescued-before-intent",
        &["restore-files", "--continue", "--yes", "--confirm-unusual"],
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
        out.stderr.contains("restore/files-blocked"),
        "{}",
        out.text()
    );
    assert_eq!(std::fs::read(project.join(RECORD)).unwrap(), record);
    assert_eq!(read(project.join("c.txt")), "edited c.txt");
    drop(holder);
    must_succeed(ckpt(
        &project,
        &["restore-files", "--continue", "--yes", "--confirm-unusual"],
    ));
    assert_eq!(read(project.join("c.txt")), "saved c");
}

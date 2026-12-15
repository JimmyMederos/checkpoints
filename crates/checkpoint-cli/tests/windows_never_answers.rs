//! A program that asked Windows to be told before anyone deletes or replaces
//! its file, and never answers when it is (a hung sync client, a stopped
//! debugger): the verbs that shipped before `ws reclaim` refuse after a limit
//! instead of waiting for ever (docs/HAZARDS.md W41). What they answer
//! otherwise is pinned by the suites they had.

#![cfg(windows)]

#[path = "../../checkpoint-fs/tests/support/holder.rs"]
mod holder;
mod windows_common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use holder::{Break, Hold, Holder, Lease};
use windows_common::{ckpt, must_succeed, project_with, read, Outcome, Scratch};

/// The child's side of [`holder`]: nothing in a normal run.
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

/// `ckpt`, which gives up on a program after 300 ms.
fn impatient(cwd: &Path, args: &[&str]) -> (Outcome, Duration) {
    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(args)
        .current_dir(cwd)
        .env("CHECKPOINT_ALLOW_TEST_HOOKS", "1")
        .env("CHECKPOINT_TEST_WAIT_LIMIT_MS", "300")
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .unwrap();
    let outcome = Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    (outcome, started.elapsed())
}

#[test]
fn restore_files_and_load_refuse_and_change_nothing() {
    let scratch = Scratch::new("never-answers");
    let project = project_with(&scratch, "proj", &[("a.txt", "one a"), ("b.txt", "one b")]);
    std::fs::write(project.join("a.txt"), "two a").unwrap();
    std::fs::write(project.join("c.txt"), "new").unwrap();
    must_succeed(ckpt(&project, &["fork", "main", "other", "--yes"]));
    must_succeed(ckpt(&project, &["save", "-m", "second"]));
    let as_saved = || {
        assert_eq!(read(project.join("a.txt")), "two a");
        assert_eq!(read(project.join("b.txt")), "one b");
        assert_eq!(read(project.join("c.txt")), "new");
        let intent = project.join(".checkpoints/restore/restore-intent.json");
        assert!(!intent.exists(), "an interrupted restore is on record");
    };
    for verb in [
        &["restore-files", "other", "--yes", "--confirm-unusual"][..],
        &["load", "other", "--yes", "--confirm-unusual"],
    ] {
        // One file it would replace, and one it would remove.
        for file in ["a.txt", "c.txt"] {
            for lease in [Lease::Batch, Lease::ReadWriteHandle] {
                let hold = Hold::Lease(lease, Break::Ignored);
                let program = Holder::new(hold, &project.join(file));
                let (outcome, took) = impatient(&project, verb);
                eprintln!("{verb:?} {file} {lease:?}: {} {took:?}", outcome.code);
                assert!(took < Duration::from_secs(30), "{took:?}");
                assert_eq!(outcome.code, 1, "{file}: {}", outcome.text());
                assert!(outcome.stderr.contains(file), "{}", outcome.text());
                program.release();
                as_saved();
            }
        }
    }
    // One that answers is not noticed.
    let hold = Hold::Lease(Lease::Batch, Break::Closes(50));
    let program = Holder::new(hold, &project.join("a.txt"));
    let (outcome, _) = impatient(
        &project,
        &["restore-files", "other", "--yes", "--confirm-unusual"],
    );
    assert_eq!(outcome.code, 0, "{}", outcome.text());
    program.release();
    assert_eq!(read(project.join("a.txt")), "one a");
    assert!(!project.join("c.txt").exists());
}

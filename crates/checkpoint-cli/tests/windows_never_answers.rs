//! A program that asked Windows to be told before anyone deletes or replaces
//! its file, and never answers when it is (a hung sync client, a stopped
//! debugger): the verbs that shipped before `ws reclaim` refuse after a limit
//! instead of waiting for ever (docs/HAZARDS.md W41). What they answer
//! otherwise is pinned by the suites they had.

#![cfg(windows)]

#[path = "windows_common/finish.rs"]
mod finish;
#[path = "../../checkpoint-fs/tests/support/holder.rs"]
mod holder;
mod windows_common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use holder::{Break, Hold, Holder, Lease};
use windows_common::{ckpt, must_succeed, project_with, read, Outcome, Scratch};

/// The child's side of [`holder`]: nothing in a normal run.
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

/// `ckpt`, which gives up on one wait after `limit` milliseconds and on all of
/// them after three times that (`CHECKPOINT_TEST_WAIT_LIMIT_MS`; 40 seconds
/// and 120 for everybody else).
fn impatient(limit: u32, cwd: &Path, args: &[&str]) -> (Outcome, Duration) {
    let started = Instant::now();
    let child = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(args)
        .current_dir(cwd)
        .env("CHECKPOINT_ALLOW_TEST_HOOKS", "1")
        .env("CHECKPOINT_TEST_WAIT_LIMIT_MS", limit.to_string())
        .env_remove("CHECKPOINT_ENV_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = finish::finish(child, Duration::from_secs(180), &args.join(" "));
    let outcome = Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    (outcome, started.elapsed())
}

/// `files` in one project, every one different from what `other` holds.
fn changed(scratch: &Scratch, files: &[String]) -> (PathBuf, Vec<PathBuf>) {
    let old: Vec<(&str, &str)> = files.iter().map(|f| (f.as_str(), "old")).collect();
    let project = project_with(scratch, "proj", &old);
    must_succeed(ckpt(&project, &["fork", "main", "other", "--yes"]));
    let paths: Vec<PathBuf> = files.iter().map(|f| project.join(f)).collect();
    for path in &paths {
        std::fs::write(path, "new").unwrap();
    }
    must_succeed(ckpt(&project, &["save", "-m", "second"]));
    (project, paths)
}

/// One stuck program has two hundred files, another takes its time to let go
/// of one, and a third simply has one open. The refusal comes after one wait,
/// names every file that is blocked with its own reason, and not the one whose
/// program answered.
#[test]
fn many_stuck_files_are_all_listed_after_one_wait_and_a_slow_answer_is_not() {
    const STUCK: usize = 200;
    const LIMIT: u32 = 6000;
    let scratch = Scratch::new("never-many");
    let mut files: Vec<String> = (0..STUCK).map(|n| format!("f{n:03}")).collect();
    files.extend(["held".to_string(), "slow".to_string()]);
    let (project, paths) = changed(&scratch, &files);
    // A reader's lease: it is not asked until the delete's own open.
    let stuck: Vec<&Path> = paths[..STUCK].iter().map(PathBuf::as_path).collect();
    let stuck = Holder::of_all(Hold::Lease(Lease::Filter, Break::Ignored), &stuck);
    let held = Holder::new(Hold::Open(holder::GENERIC_READ, 1), &paths[STUCK]);
    let slow = Hold::Lease(Lease::Filter, Break::Closes(2000));
    let slow = Holder::new(slow, &paths[STUCK + 1]);

    let args = [
        "restore-files",
        "other",
        "--yes",
        "--confirm-unusual",
        "--json",
    ];
    let (outcome, took) = impatient(LIMIT, &project, &args);
    eprintln!("{STUCK} stuck files: {} after {took:?}", outcome.code);
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    let refusal = checkpoint_format::parse_json(outcome.stdout.trim()).unwrap();
    let refusal = refusal.as_object().unwrap();
    let code = refusal.get("code").and_then(|code| code.as_str());
    assert_eq!(code, Some("restore/files-blocked"), "{}", outcome.text());
    let details = refusal.get("details").unwrap().as_object().unwrap();
    let rows = details.get("files").unwrap().as_array().unwrap();
    let listed: Vec<(&str, &str)> = rows
        .iter()
        .map(|row| {
            let row = row.as_object().unwrap();
            let text = |key| row.get(key).unwrap().as_str().unwrap();
            (text("path"), text("why"))
        })
        .collect();
    let mut expected: Vec<(&str, &str)> = files[..STUCK]
        .iter()
        .map(|file| (file.as_str(), "no-answer"))
        .collect();
    expected.push(("held", "held-open"));
    assert_eq!(listed, expected);
    let limit = Duration::from_millis(LIMIT.into());
    assert!(took >= limit, "{took:?}");
    assert!(took < limit + Duration::from_secs(45), "{took:?}");
    for path in &paths {
        assert_eq!(read(path), "new");
    }
    for program in [stuck, held, slow] {
        program.release();
    }
    must_succeed(ckpt(&project, &args[..4]));
    assert_eq!(read(&paths[0]), "old");
}

/// A save reads on several threads; what a stuck program costs it is the same
/// few waits, whatever the number of files.
#[test]
fn a_save_over_many_stuck_files_ends() {
    const LIMIT: u32 = 1000;
    let scratch = Scratch::new("never-save");
    let files: Vec<String> = (0..200).map(|n| format!("f{n:03}")).collect();
    let (project, paths) = changed(&scratch, &files);
    for path in &paths {
        std::fs::write(path, "newer").unwrap();
    }
    let stuck: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let stuck = Holder::of_all(Hold::Lease(Lease::Batch, Break::Ignored), &stuck);
    let (outcome, took) = impatient(LIMIT, &project, &["save", "-m", "third", "--json"]);
    eprintln!(
        "a save: {} after {took:?}: {}",
        outcome.code,
        outcome.text()
    );
    assert_ne!(outcome.code, 0, "{}", outcome.text());
    assert!(
        outcome.stdout.contains("fs/held-open"),
        "{}",
        outcome.text()
    );
    // Three limits, and a fourth for threads that were still waiting.
    assert!(took < Duration::from_secs(40), "{took:?}");
    stuck.release();
    must_succeed(ckpt(&project, &["save", "-m", "third"]));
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
                let (outcome, took) = impatient(300, &project, verb);
                eprintln!("{verb:?} {file} {lease:?}: {} {took:?}", outcome.code);
                assert!(took < Duration::from_secs(30), "{took:?}");
                assert_eq!(outcome.code, 1, "{file}: {}", outcome.text());
                assert!(outcome.stderr.contains(file), "{}", outcome.text());
                program.release();
                as_saved();
            }
        }
    }
    // One that answers is not noticed, under a limit no busy machine meets.
    let hold = Hold::Lease(Lease::Batch, Break::Closes(50));
    let program = Holder::new(hold, &project.join("a.txt"));
    let (outcome, _) = impatient(
        20_000,
        &project,
        &["restore-files", "other", "--yes", "--confirm-unusual"],
    );
    assert_eq!(outcome.code, 0, "{}", outcome.text());
    program.release();
    assert_eq!(read(project.join("a.txt")), "one a");
    assert!(!project.join("c.txt").exists());
}

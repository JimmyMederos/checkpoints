//! A restore that deleted a file and could not put the new one in its place
//! (PR #4 review 3, item 1; docs/HAZARDS.md S4-1). Real binary, real handles
//! with real share modes. The reviewer's `w_hammer.sh stage` scenario: a
//! program opens every `*.tmp` it sees in the tree without allowing deletion
//! (an indexer, a scanner), so the rename of the staged file onto the name the
//! old file was just deleted from fails. The old restore said only
//! "rename failed" and gave no way to tell what was lost.

#![cfg(windows)]

mod windows_common;

use std::os::windows::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows_common::{ckpt, must_succeed, project_with, read, Scratch};

const RESTORE: [&str; 3] = ["restore-files", "--yes", "--confirm-unusual"];

/// A program that holds the first `write-*.tmp` it sees in `dir`, sharing read
/// and write but not delete, until told to let go.
struct StagedHolder {
    stop: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    got: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl StagedHolder {
    fn start(dir: std::path::PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let got = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, release, got) = (stop.clone(), release.clone(), got.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if !(name.starts_with("write-") && name.ends_with(".tmp")) {
                            continue;
                        }
                        let opened = std::fs::OpenOptions::new()
                            .read(true)
                            .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE
                            .open(entry.path());
                        if let Ok(held) = opened {
                            got.store(true, Ordering::SeqCst);
                            while !release.load(Ordering::SeqCst) {
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            }
                            drop(held);
                            return;
                        }
                    }
                }
            })
        };
        StagedHolder {
            stop,
            release,
            got,
            thread: Some(thread),
        }
    }

    fn release(&mut self) -> bool {
        self.stop.store(true, Ordering::SeqCst);
        self.release.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
        self.got.load(Ordering::SeqCst)
    }
}

impl Drop for StagedHolder {
    fn drop(&mut self) {
        self.release();
    }
}

#[test]
fn a_write_that_fails_after_the_delete_says_what_was_removed_what_waits_and_how_to_finish() {
    let scratch = Scratch::new("half-done");
    let project = project_with(
        &scratch,
        "proj",
        &[("a.txt", "saved a"), ("b.txt", "saved b")],
    );
    // The edit is big on purpose: the rescue check hashes it after the staged
    // file exists, which is the time the holder needs to get in.
    let big = "x".repeat(24 * 1024 * 1024);
    std::fs::write(project.join("a.txt"), &big).unwrap();
    std::fs::write(project.join("b.txt"), "edited b").unwrap();

    let mut holder = StagedHolder::start(project.clone());
    let out = ckpt(&project, &RESTORE);
    let held = holder.release();
    assert!(held, "the holder never got hold of a staged file");

    assert_eq!(out.code, 1, "{}", out.text());
    assert!(
        out.stderr.contains("restore/replaced-half-done"),
        "{}",
        out.text()
    );
    assert!(out.stderr.contains("a.txt"), "{}", out.text());
    assert!(
        out.stderr.contains("removed from disk"),
        "the old file's removal is stated: {}",
        out.text()
    );
    assert!(
        out.stderr.contains("exact bytes are in that rescue"),
        "{}",
        out.text()
    );
    assert!(
        out.stderr.contains("head \"pre-restore"),
        "the rescue head is named: {}",
        out.text()
    );
    let staged: Vec<String> = std::fs::read_dir(&project)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("write-") && n.ends_with(".tmp"))
        .collect();
    assert_eq!(staged.len(), 1, "{staged:?}");
    assert!(
        out.stderr
            .contains(&format!("waiting, complete, as {}", staged[0])),
        "the staged file is named: {}",
        out.text()
    );
    assert!(
        out.stderr
            .contains("`ckpt restore-files --continue --store=")
            && out.stderr.contains("finishes the job"),
        "the way to finish is named: {}",
        out.text()
    );

    // What the message says is what is on disk.
    assert!(!project.join("a.txt").exists());
    assert_eq!(read(project.join(&staged[0])), "saved a");

    // The way it names works: --continue finishes the job.
    let done = must_succeed(ckpt(
        &project,
        &["restore-files", "--continue", "--yes", "--confirm-unusual"],
    ));
    assert_eq!(read(project.join("a.txt")), "saved a", "{}", done.text());
    assert_eq!(read(project.join("b.txt")), "saved b", "{}", done.text());

    // And the exact bytes of the old file are in the rescue head the message
    // named.
    let head = out
        .stderr
        .split("head \"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("no head named: {}", out.text()))
        .to_string();
    let elsewhere = scratch.path("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    must_succeed(ckpt(
        &project,
        &[
            "restore-files",
            &head,
            "--root",
            elsewhere.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    ));
    assert_eq!(
        read(elsewhere.join("a.txt")),
        big,
        "the removed file's exact bytes are in the rescue"
    );

    let left: Vec<String> = std::fs::read_dir(&project)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(
        left.is_empty(),
        "--continue removes the staged file: {left:?}"
    );
}

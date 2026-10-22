//! Names of every length through the restore verbs (PR #3 review 2, item 1;
//! docs/HAZARDS.md W5). The Windows rename request is variable-length and the
//! kernel refuses one shorter than its whole struct: a file called `a`, `x`
//! or `1` made a 22-byte request (24 needed) and could not be restored,
//! `UNKNOWN: rename failed`, with an interrupted restore left behind.

#![cfg(windows)]

mod windows_common;

use windows_common::{ckpt, must_succeed, project_with, read, Scratch};

const FILES: &[(&str, &str)] = &[
    ("a", "saved a"),
    ("x", "saved x"),
    ("1", "saved 1"),
    ("ab", "saved ab"),
    ("long-file-name-with-many-characters.txt", "saved long"),
    ("Dir/x", "saved Dir/x"),
    ("Dir/q", "saved Dir/q"),
    ("Dir/Deeper/1", "saved Dir/Deeper/1"),
];

fn edited(scratch: &Scratch) -> std::path::PathBuf {
    let project = project_with(scratch, "proj", FILES);
    for (rel, _) in FILES {
        std::fs::write(project.join(rel), format!("edited {rel}")).unwrap();
    }
    project
}

fn assert_saved(project: &std::path::Path) {
    for (rel, text) in FILES {
        assert_eq!(read(project.join(rel)), *text, "{rel}");
    }
    // A finished restore leaves its record with phase "complete"; anything
    // else is an interrupted restore.
    let record = project.join(".checkpoints/restore/restore-intent.json");
    if record.exists() {
        assert!(
            read(&record).contains("\"phase\": \"complete\""),
            "an interrupted restore is on record:
{}",
            read(&record)
        );
    }
}

#[test]
fn restore_files_replaces_files_with_one_character_names() {
    let scratch = Scratch::new("names-restore");
    let project = edited(&scratch);
    must_succeed(ckpt(
        &project,
        &["restore-files", "--yes", "--confirm-unusual"],
    ));
    assert_saved(&project);
    // And the next save sees exactly the saved tree.
    let out = must_succeed(ckpt(&project, &["save", "-m", "after"]));
    assert!(!out.text().contains("UNKNOWN"), "{}", out.text());
}

#[test]
fn restore_files_recreates_deleted_files_with_one_character_names() {
    let scratch = Scratch::new("names-recreate");
    let project = edited(&scratch);
    for (rel, _) in FILES {
        std::fs::remove_file(project.join(rel)).unwrap();
    }
    must_succeed(ckpt(
        &project,
        &["restore-files", "--yes", "--confirm-unusual"],
    ));
    assert_saved(&project);
}

#[test]
fn load_replaces_files_with_one_character_names() {
    let scratch = Scratch::new("names-load");
    let project = edited(&scratch);
    must_succeed(ckpt(
        &project,
        &["load", "main", "--yes", "--confirm-unusual"],
    ));
    assert_saved(&project);
}

#[test]
fn take_restores_named_files_with_one_character_names() {
    let scratch = Scratch::new("names-take");
    let project = edited(&scratch);
    must_succeed(ckpt(
        &project,
        &[
            "take",
            "main",
            "--yes",
            "--",
            "a",
            "x",
            "1",
            "Dir/x",
            "Dir/Deeper/1",
        ],
    ));
    for (rel, text) in FILES {
        let taken = ["a", "x", "1", "Dir/x", "Dir/Deeper/1"].contains(rel);
        let want = if taken {
            text.to_string()
        } else {
            format!("edited {rel}")
        };
        assert_eq!(read(project.join(rel)), want, "{rel}");
    }
}

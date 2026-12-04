//! macOS runs `init`, `save` and the verbs that only read; every other verb
//! refuses there, early and without touching anything (`src/platform_scope.rs`).
//!
//! These run the real binary on the volume `TMPDIR` points at (CI runs them
//! on a case-insensitive and a case-sensitive APFS volume) and prove that:
//!
//! - a project can be initialised, saved twice and read back with every
//!   reading verb;
//! - every refused verb exits 1 with `cli/unsupported-on-macos`, in plain
//!   text and as the `--json` envelope, and changes nothing in the tree or
//!   the store;
//! - with `CKPT_TEST_HDIUTIL=1`, a disk image mounted inside the project is
//!   not saved as project data and the save says so
//!   (`files/mount-point-skipped`). Without it that test says SKIPPED.

#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("ckpt-mac-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

fn ckpt(cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("spawn ckpt");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn ok(cwd: &Path, args: &[&str]) -> Outcome {
    let outcome = ckpt(cwd, args);
    assert_eq!(
        outcome.code, 0,
        "{args:?}\nstdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    outcome
}

/// Every file and directory under `dir` with its size and contents, sorted.
fn listing(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let meta = std::fs::symlink_metadata(entry.path()).unwrap();
            let rel = entry
                .path()
                .strip_prefix(base)
                .unwrap()
                .display()
                .to_string();
            if meta.is_dir() {
                out.push((rel, Vec::new()));
                walk(&entry.path(), base, out);
            } else {
                out.push((rel, std::fs::read(entry.path()).unwrap_or_default()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// A project with a store and two checkpoints on `main`.
fn saved_project(scratch: &Scratch) -> PathBuf {
    let project = scratch.0.join("project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("README.md"), b"hello\n").unwrap();
    std::fs::write(project.join("src").join("main.rs"), b"fn main() {}\n").unwrap();
    ok(&project, &["init", "--project", "mac"]);
    ok(&project, &["save", "-m", "first"]);
    std::fs::write(project.join("README.md"), b"hello again\n").unwrap();
    ok(&project, &["save", "-m", "second"]);
    project
}

#[test]
fn init_save_and_every_reading_verb_run() {
    let scratch = Scratch::new("journey");
    let project = saved_project(&scratch);

    let log = ok(&project, &["log"]);
    assert!(log.stdout.contains("second"), "{}", log.stdout);
    assert!(log.stdout.contains("first"), "{}", log.stdout);
    ok(&project, &["heads"]);
    ok(&project, &["journal"]);
    ok(&project, &["show"]);
    ok(&project, &["graph"]);
    ok(&project, &["ids"]);
    ok(&project, &["reachability"]);
    ok(&project, &["size-report"]);
    ok(&project, &["verify"]);
    ok(&project, &["verify", "--quick", "--json"]);

    // The tree matches the tip; an edit shows up in diff.
    let clean = ok(&project, &["diff", "--detail", "files"]);
    assert!(!clean.stdout.contains("README.md"), "{}", clean.stdout);
    std::fs::write(project.join("src").join("main.rs"), b"fn main() { 1; }\n").unwrap();
    let dirty = ok(&project, &["diff", "--detail", "files"]);
    assert!(dirty.stdout.contains("src/main.rs"), "{}", dirty.stdout);

    // An unchanged tree writes nothing; a changed one saves.
    let third = ok(&project, &["save", "-m", "third", "--json"]);
    assert!(
        third.stdout.contains("\"unchanged\": false"),
        "{}",
        third.stdout
    );
    let again = ok(&project, &["save", "--json"]);
    assert!(
        again.stdout.contains("\"unchanged\": true"),
        "{}",
        again.stdout
    );
}

const REFUSED: &[&[&str]] = &[
    &["load", "main"],
    &["take", "main", "--", "README.md"],
    &["restore", "main"],
    &["restore-files", "main"],
    &["materialize", "main", "out"],
    &["prove"],
    &["fork", "other"],
    &["delete", "main"],
    &["overwrite", "main"],
    &["undo"],
    &["redo"],
    &["gc"],
    &["upgrade"],
    &["ws"],
    &["ws", "new", "agent"],
    &["ws", "list"],
    &["ws", "reclaim", "agent", "--yes"],
];

#[test]
fn every_other_verb_refuses_before_touching_anything() {
    let scratch = Scratch::new("refuse");
    let project = saved_project(&scratch);
    let before = listing(&scratch.0);

    for args in REFUSED {
        let outcome = ckpt(&project, args);
        assert_eq!(outcome.code, 1, "{args:?}: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("REFUSED [cli/unsupported-on-macos]"),
            "{args:?}: {}",
            outcome.stderr
        );

        let mut json_args = args.to_vec();
        json_args.push("--json");
        let json = ckpt(&project, &json_args);
        assert_eq!(json.code, 1, "{json_args:?}: {}", json.stderr);
        assert!(
            json.stdout
                .contains("\"code\": \"cli/unsupported-on-macos\""),
            "{json_args:?}: {}",
            json.stdout
        );
        assert!(
            json.stdout.contains("\"platform\": \"macos\""),
            "{json_args:?}: {}",
            json.stdout
        );
    }
    assert_eq!(
        listing(&scratch.0),
        before,
        "a refused verb changed something"
    );
}

#[test]
fn a_refused_verb_needs_no_store() {
    let scratch = Scratch::new("no-store");
    for args in REFUSED {
        let outcome = ckpt(&scratch.0, args);
        assert!(
            outcome
                .stderr
                .contains("REFUSED [cli/unsupported-on-macos]"),
            "{args:?}: {}",
            outcome.stderr
        );
    }
    assert!(
        listing(&scratch.0).is_empty(),
        "a refused verb made something"
    );
}

/// `hdiutil` on the path, run to completion.
fn hdiutil(args: &[&str]) {
    let status = Command::new("hdiutil")
        .args(args)
        .status()
        .expect("spawn hdiutil");
    assert!(status.success(), "hdiutil {args:?}: {status}");
}

/// Detaches the image when the test ends, however it ends.
struct Attached(PathBuf);

impl Drop for Attached {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(&self.0)
            .status();
    }
}

#[test]
fn a_volume_mounted_inside_the_project_is_not_saved_and_save_says_so() {
    if std::env::var_os("CKPT_TEST_HDIUTIL").is_none_or(|v| v != "1") {
        println!(
            "SKIPPED a_volume_mounted_inside_the_project_is_not_saved_and_save_says_so: \
             set CKPT_TEST_HDIUTIL=1 to let it attach a disk image"
        );
        return;
    }
    let scratch = Scratch::new("mount");
    let project = scratch.0.join("project");
    let mnt = project.join("mnt");
    std::fs::create_dir_all(&mnt).unwrap();
    std::fs::write(project.join("README.md"), b"hello\n").unwrap();
    ok(&project, &["init", "--project", "mac-mount"]);

    let image = scratch.0.join("inner");
    let image_s = image.to_str().unwrap();
    hdiutil(&[
        "create",
        "-type",
        "SPARSE",
        "-size",
        "32m",
        "-fs",
        "APFS",
        "-volname",
        "ckptinner",
        image_s,
    ]);
    hdiutil(&[
        "attach",
        "-nobrowse",
        "-mountpoint",
        mnt.to_str().unwrap(),
        &format!("{image_s}.sparseimage"),
    ]);
    let attached = Attached(mnt.clone());
    std::fs::write(mnt.join("inner.txt"), b"another volume\n").unwrap();

    let human = ok(&project, &["save", "-m", "with a mount"]);
    let all = format!("{}{}", human.stdout, human.stderr);
    assert!(all.contains("files/mount-point-skipped"), "{all}");
    assert!(all.contains("mnt"), "{all}");
    std::fs::write(project.join("README.md"), b"hello again\n").unwrap();
    let json = ok(&project, &["save", "--json"]);
    assert!(
        json.stdout.contains("files/mount-point-skipped"),
        "{}",
        json.stdout
    );
    assert!(
        json.stdout.contains("separate-filesystem"),
        "{}",
        json.stdout
    );

    // With the volume gone, the checkpoint and the tree agree: inner.txt was
    // never project data.
    drop(attached);
    assert!(
        !mnt.join("inner.txt").exists(),
        "the image is still attached"
    );
    let diff = ok(&project, &["diff", "--detail", "files"]);
    assert!(!diff.stdout.contains("inner.txt"), "{}", diff.stdout);
}

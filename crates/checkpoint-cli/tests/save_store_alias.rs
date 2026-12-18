//! A save never captures its own store, however the store is named: the
//! capture excludes it by identity as well as by path, so `--store` spelled
//! through a link (or in another case on a volume that folds case, tested in
//! `macos_scope.rs`) still leaves the store out of the checkpoint.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn ckpt(cwd: &Path, args: &[&str]) -> (i32, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("spawn ckpt");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code().unwrap_or(-1), text)
}

fn files_under(dir: &Path, base: &Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let rel = path.strip_prefix(base).unwrap().display().to_string();
        if std::fs::symlink_metadata(&path).unwrap().is_dir() {
            files_under(&path, base, out);
        } else {
            out.push(rel);
        }
    }
}

#[test]
fn a_store_named_through_a_link_is_not_saved() {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("ckpt-store-alias-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&scratch.0);
    let project = scratch.0.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("README.md"), b"hello\n").unwrap();
    let (code, out) = ckpt(&project, &["init", "--project", "alias"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = ckpt(&project, &["save", "-m", "first"]);
    assert_eq!(code, 0, "{out}");
    // `alias` is the project itself, so alias/.checkpoints IS the store.
    std::os::unix::fs::symlink(".", project.join("alias")).unwrap();
    std::fs::write(project.join("README.md"), b"hello again\n").unwrap();
    let (code, out) = ckpt(
        &project,
        &[
            "save",
            "--store",
            "alias/.checkpoints",
            "--root",
            ".",
            "-m",
            "aliased",
        ],
    );
    assert_eq!(code, 0, "{out}");

    // The two checkpoints' file lists differ by README.md only. (A diff
    // against the working tree would not show it: the tree observation
    // leaves the store out of both sides.)
    let (code, log) = ckpt(&project, &["log"]);
    assert_eq!(code, 0, "{log}");
    let serials: Vec<&str> = log
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .take(2)
        .collect();
    let (code, out) = ckpt(
        &project,
        &["diff", serials[1], serials[0], "--detail", "files"],
    );
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("README.md"), "{out}");
    assert!(!out.contains(".checkpoints"), "the store was saved: {out}");
    if cfg!(target_os = "macos") {
        // `materialize` still refuses on macOS (cli/unsupported-on-macos).
        return;
    }

    let out_dir = scratch.0.join("out");
    let (code, out) = ckpt(
        &project,
        &["materialize", "main", out_dir.to_str().unwrap()],
    );
    assert_eq!(code, 0, "{out}");
    let mut files = Vec::new();
    files_under(&out_dir, &out_dir, &mut files);
    assert!(files.contains(&"README.md".to_string()), "{files:?}");
    assert!(
        !files.iter().any(|f| f.starts_with(".checkpoints")),
        "the store was saved as project data: {files:?}"
    );
}

/// The capture root itself named through a link to the store, or to a
/// directory inside it: the save refuses `files/root-inside-store` and
/// records nothing.
#[test]
fn a_root_that_is_the_store_or_inside_it_refuses() {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("ckpt-root-in-store-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&scratch.0);
    let project = scratch.0.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("README.md"), b"hello\n").unwrap();
    let (code, out) = ckpt(&project, &["init", "--project", "rootalias"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = ckpt(&project, &["save", "-m", "first"]);
    assert_eq!(code, 0, "{out}");
    let store = project.join(".checkpoints");
    std::os::unix::fs::symlink(&store, scratch.0.join("store-link")).unwrap();
    std::os::unix::fs::symlink(store.join("heads"), scratch.0.join("heads-link")).unwrap();
    for link in ["store-link", "heads-link"] {
        let root = scratch.0.join(link);
        let (code, out) = ckpt(
            &project,
            &[
                "save",
                "--store",
                ".checkpoints",
                "--root",
                root.to_str().unwrap(),
                "--allow-unchanged",
            ],
        );
        assert_ne!(code, 0, "{link}: {out}");
        assert!(out.contains("files/root-inside-store"), "{link}: {out}");
    }
    let (_, log) = ckpt(&project, &["log"]);
    assert_eq!(
        log.lines().filter(|l| !l.trim().is_empty()).count(),
        1,
        "{log}"
    );
}

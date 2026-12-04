//! `ckpt diff` writes nothing: not the tree, and not the store (no stat
//! cache, no temporary file), even when the tree has changed since the save.

use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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

/// Every entry under `dir` with its contents (directories empty), sorted.
fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(base).unwrap().display().to_string();
            if std::fs::symlink_metadata(&path).unwrap().is_dir() {
                out.push((rel, Vec::new()));
                walk(&path, base, out);
            } else {
                out.push((rel, std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[test]
fn a_diff_of_a_changed_tree_leaves_the_store_untouched() {
    let scratch = Scratch(
        std::env::temp_dir().join(format!("ckpt-diff-writes-nothing-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&scratch.0);
    let project = scratch.0.join("project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("README.md"), b"hello\n").unwrap();
    std::fs::write(project.join("src").join("lib.rs"), b"pub fn a() {}\n").unwrap();
    for args in [
        &["init", "--project", "quiet"][..],
        &["save", "-m", "first"],
    ] {
        let (code, out) = ckpt(&project, args);
        assert_eq!(code, 0, "{args:?}: {out}");
    }
    std::fs::write(project.join("src").join("lib.rs"), b"pub fn b() {}\n").unwrap();
    std::fs::write(project.join("new.txt"), b"new\n").unwrap();

    let before = snapshot(&scratch.0);
    for args in [
        &["diff"][..],
        &["diff", "--detail", "files"],
        &["diff", "--json"],
    ] {
        let (code, out) = ckpt(&project, args);
        assert_eq!(code, 0, "{args:?}: {out}");
        assert!(out.contains("lib.rs"), "{args:?}: {out}");
    }
    assert_eq!(
        snapshot(&scratch.0),
        before,
        "diff changed the tree or the store"
    );
}

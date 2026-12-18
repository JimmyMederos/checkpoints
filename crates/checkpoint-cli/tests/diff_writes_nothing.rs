//! `ckpt diff` writes nothing: not the tree, and not the store (no stat
//! cache, no temporary file), even when the tree has changed since the save.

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

#[cfg(not(target_os = "macos"))] // The setup needs the mutating fork verb.
#[test]
fn since_fork_renders_identical_edits_additions_and_deletions() {
    use checkpoint_format::{parse_json, JsonValue};

    let scratch =
        Scratch(std::env::temp_dir().join(format!("ckpt-identical-fork-{}", std::process::id())));
    std::fs::create_dir_all(&scratch.0).unwrap();
    let ok = |args: &[&str]| {
        let (code, out) = ckpt(&scratch.0, args);
        assert_eq!(code, 0, "{args:?}: {out}");
        out
    };

    std::fs::write(scratch.0.join("changed.txt"), "before\n").unwrap();
    std::fs::write(scratch.0.join("removed.txt"), "remove me\n").unwrap();
    ok(&["init"]);
    ok(&["save", "-m", "common base"]);
    std::fs::write(scratch.0.join("changed.txt"), "after\n").unwrap();
    let added = "added\u{202e}\u{200b}.txt";
    std::fs::write(scratch.0.join(added), "new file\n").unwrap();
    std::fs::remove_file(scratch.0.join("removed.txt")).unwrap();

    for branch in ["left", "right"] {
        ok(&["fork", "main", branch, "--load", "--yes"]);
        ok(&["save", "-m", branch]);
    }

    let args = ["diff", "left", "right", "--since-fork"];
    let human = ok(&args);
    for line in ["+new file", "-before", "+after", "-remove me"] {
        assert!(human.contains(line), "{line:?}: {human}");
    }
    assert!(human.contains(r"== added\u{202E}\u{200B}.txt"), "{human}");

    let raw = ok(&[&args[..], &["--json"]].concat());
    let document = parse_json(&raw).unwrap();
    let document = document.as_object().unwrap();
    let summary = document.get("summary").unwrap().as_object().unwrap();
    assert_eq!(summary.get("same_change"), Some(&JsonValue::Int(3)));
    assert_eq!(summary.get("diverged"), Some(&JsonValue::Int(0)));
    let files = document.get("files").unwrap().as_array().unwrap();
    assert_eq!(files.len(), 3);
    for (row, (path, status, expected)) in files.iter().zip([
        (added, "added", &[("add", "new file")][..]),
        (
            "changed.txt",
            "changed",
            &[("del", "before"), ("add", "after")],
        ),
        ("removed.txt", "removed", &[("del", "remove me")]),
    ]) {
        let row = row.as_object().unwrap();
        assert_eq!(row.get("path"), Some(&JsonValue::from(path)));
        assert_eq!(row.get("identical_change"), Some(&JsonValue::Bool(true)));
        assert_eq!(row.get("diverged"), Some(&JsonValue::Bool(false)));
        for key in ["a", "b"] {
            let side = row.get(key).unwrap().as_object().unwrap();
            assert_eq!(side.get("status"), Some(&JsonValue::from(status)));
            assert_eq!(side.get("hunks_state"), Some(&JsonValue::from("complete")));
            let hunks = side.get("hunks").unwrap().as_array().unwrap();
            assert_eq!(hunks.len(), 1);
            let lines = hunks[0]
                .as_object()
                .unwrap()
                .get("lines")
                .unwrap()
                .as_array()
                .unwrap();
            let actual: Vec<_> = lines
                .iter()
                .map(|line| {
                    let line = line.as_object().unwrap();
                    (
                        line.get("t").unwrap().as_str().unwrap(),
                        line.get("text").unwrap().as_str().unwrap(),
                    )
                })
                .collect();
            assert_eq!(actual, expected, "{path} side {key}");
        }
    }
}

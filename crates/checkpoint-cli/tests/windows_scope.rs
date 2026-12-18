//! The `ckpt ws ...` verbs that do not run on Windows (`ws setup-holder-scan`,
//! a bare `ws`, an unknown one) refuse there, early and without touching
//! anything.
//!
//! See `src/platform_scope.rs` and docs/HAZARDS.md, Windows. What runs there
//! (`ws new`, `adopt`, `list`, `status`, `path`, `save`, `release`, `verify`,
//! `restore`, `reclaim`, `run`) is in the `ws_*_windows.rs` suites. These run the real
//! binary and prove, for every refused subcommand, that:
//!
//! - it exits 1 with the refusal code `cli/unsupported-on-windows`, in plain
//!   text and as the `--json` envelope;
//! - it does so before store discovery: no store is needed, none is created,
//!   and no lock is taken;
//! - nothing on disk changes, a directory handed to a refused `ws
//!   reclaim` included;
//! - help still works.
//!
//! The decision itself is also unit-tested on every platform in
//! `platform_scope::tests`.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "checkpoint-cli-windows-scope-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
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

/// Every file and directory under `dir` with its size, sorted: a cheap
/// "nothing changed" witness (names and sizes; contents are compared by the
/// sentinel files below).
fn listing(dir: &Path) -> Vec<(String, u64)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, u64)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            let rel = entry
                .path()
                .strip_prefix(base)
                .unwrap()
                .display()
                .to_string();
            out.push((rel, if meta.is_dir() { 0 } else { meta.len() }));
            if meta.is_dir() {
                walk(&entry.path(), base, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

const WS_COMMANDS: &[&[&str]] = &[
    &["ws"],
    &["ws", "setup-holder-scan"],
    &["ws", "no-such-verb"],
    &["ws", "no-such-verb", "--json"],
];

const COMMANDS_THAT_RUN: &[&[&str]] = &[
    &["ws", "new", "agent", "--dry-run"],
    &["ws", "new", "agent", "--continue"],
    &["ws", "new", "agent", "--abandon", "--json"],
    &["ws", "new", "agent", "--sync"],
    &["ws", "new", "agent", "--recycle"],
    &["ws", "new", "agent", "--recycle", "--no-fallback"],
    &["ws", "new", "agent", "--recycle-from", "some-dir", "--json"],
    &["ws", "new", "agent", "--recycle", "--sudo-scan"],
    &["ws", "adopt", "some-dir"],
    &["ws", "adopt", "some-dir", "--name", "agent", "--json"],
    &["ws", "save", "agent"],
    &["ws", "save", "agent", "--json"],
    &["ws", "restore", "agent"],
    &["ws", "restore", "agent", "--dry-run", "--json"],
    &[
        "ws", "restore", "agent", "--yes", "--to", "d", "--name", "b",
    ],
    &["ws", "restore", "agent", "--yes", "--files-only"],
    &["ws", "restore", "agent", "--abandon"],
    &["ws", "list"],
    &["ws", "status"],
    &["ws", "status", "some-dir"],
    &["ws", "path", "agent"],
    &["ws", "release", "agent"],
    &["ws", "verify", "agent"],
    &["ws", "reclaim", "agent"],
    &["ws", "reclaim", "agent", "--dry-run"],
    &["ws", "reclaim", "agent", "--yes", "--keep-branch", "--json"],
    &["ws", "reclaim", "agent", "--move-back"],
    &["ws", "reclaim", "--stale"],
    &["ws", "reclaim", "--stale", "--dry-run", "--sudo-scan"],
    &["ws", "reclaim", "--stale", "--yes", "--purge-only"],
    &["ws", "reclaim", "--stale", "--yes", "--idle", "7d"],
    &["ws", "reclaim", "--stale", "--yes", "--grace", "7d"],
    &["ws", "reclaim", "--stale", "--yes", "--released-only"],
    &["ws", "run", "agent", "--", "cmd"],
    &["ws", "run", "agent", "--wait", "--", "cmd"],
    &["ws", "run", "agent", "--json", "--", "cmd"],
];

#[test]
fn every_ws_subcommand_refuses_before_touching_anything() {
    let scratch = Scratch::new("refuse");
    let tree = scratch.0.join("some-dir");
    std::fs::create_dir_all(tree.join("nested")).unwrap();
    std::fs::write(tree.join("keep.txt"), b"precious").unwrap();
    std::fs::write(tree.join("nested").join("deep.txt"), b"also precious").unwrap();
    let before = listing(&scratch.0);

    for args in WS_COMMANDS {
        let outcome = ckpt(&scratch.0, args);
        assert_eq!(outcome.code, 1, "{args:?}: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("REFUSED [cli/unsupported-on-windows]"),
            "{args:?}: {}",
            outcome.stderr
        );
        assert!(
            outcome.stderr.contains("not supported on Windows yet"),
            "{args:?}: {}",
            outcome.stderr
        );
        assert!(
            outcome.stderr.contains("hint:"),
            "a refusal tells the person what to do instead: {}",
            outcome.stderr
        );
        if args.contains(&"--json") {
            assert!(
                outcome.stdout.contains("\"ok\": false"),
                "{}",
                outcome.stdout
            );
            assert!(
                outcome.stdout.contains("cli/unsupported-on-windows"),
                "{}",
                outcome.stdout
            );
            assert!(outcome.stdout.contains("\"exit\": 1"), "{}", outcome.stdout);
        } else {
            assert_eq!(outcome.stdout, "", "{args:?}");
        }
    }

    // Nothing was created (no store, no marker, no lock) and nothing removed.
    assert_eq!(listing(&scratch.0), before);
    assert_eq!(std::fs::read(tree.join("keep.txt")).unwrap(), b"precious");
    assert_eq!(
        std::fs::read(tree.join("nested").join("deep.txt")).unwrap(),
        b"also precious"
    );
}

#[test]
fn the_refusal_does_not_depend_on_a_store_existing_or_on_flags() {
    let scratch = Scratch::new("flags");
    // An explicit store that does not exist, a lock timeout, a json request:
    // the platform answer comes first and is the same.
    let outcome = ckpt(
        &scratch.0,
        &[
            "ws",
            "no-such-verb",
            "--store",
            "no-such-store",
            "--lock-timeout",
            "1",
        ],
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    assert!(outcome
        .stderr
        .contains("REFUSED [cli/unsupported-on-windows]"));
    assert!(!scratch.0.join("no-such-store").exists());
}

#[test]
fn a_usage_error_is_still_a_usage_error_and_help_still_works() {
    let scratch = Scratch::new("usage");
    let unknown_flag = ckpt(&scratch.0, &["ws", "reclaim", "agent", "--dryrun"]);
    assert_eq!(unknown_flag.code, 2, "{}", unknown_flag.stderr);

    let help = ckpt(&scratch.0, &["ws", "--help"]);
    assert_eq!(help.code, 0, "{}", help.stderr);
    assert!(!help.stdout.is_empty());
}

#[test]
fn the_supported_verbs_are_not_affected() {
    let scratch = Scratch::new("supported");
    let project = scratch.0.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), b"hello").unwrap();
    let init = ckpt(&project, &["init"]);
    assert_eq!(init.code, 0, "{}{}", init.stdout, init.stderr);
    let save = ckpt(&project, &["save", "-m", "first"]);
    assert_eq!(save.code, 0, "{}{}", save.stdout, save.stderr);
    let log = ckpt(&project, &["log"]);
    assert_eq!(log.code, 0, "{}{}", log.stdout, log.stderr);
}

#[test]
fn the_workspace_verbs_that_run_are_not_refused() {
    let scratch = Scratch::new("create-only");
    std::fs::create_dir_all(scratch.0.join("some-dir")).unwrap();
    for args in COMMANDS_THAT_RUN {
        let outcome = ckpt(&scratch.0, args);
        assert!(
            !outcome.stderr.contains("unsupported-on-windows"),
            "{args:?}: {}",
            outcome.stderr
        );
    }
}

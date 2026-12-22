//! `ckpt ws reclaim` of a workspace that has a linked Git worktree inside it
//! (docs/HAZARDS.md H208). Real binary, real `git worktree add`.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ws_sandbox::{git, git_available, text, write, Out, Sandbox};

/// `args`, stopped just before the reclaim renames the tree into the trash;
/// `during` runs while it waits there.
fn paused_before_rename(sb: &Sandbox, args: &[&str], during: impl FnOnce()) -> Out {
    let signal = sb.0.join("pause.signal");
    let release = sb.0.join("pause.release");
    let child = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(args)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env(
            "CHECKPOINT_PAUSE_AT",
            "ws-reclaim:intent-recorded-before-rename",
        )
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ckpt");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "the pause seam never engaged");
        std::thread::sleep(Duration::from_millis(5));
    }
    during();
    fs::write(&release, b"go\n").unwrap();
    let output = child.wait_with_output().unwrap();
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// A linked worktree inside a workspace (another agent's `git worktree add
/// .claude/worktrees/x`): the workspace is saved without it, and a reclaim
/// refuses, whether the plan finds it, an ignore rule hides it, or it is added
/// while the reclaim runs.
#[test]
fn a_reclaim_refuses_a_tree_that_holds_a_linked_worktree() {
    if !git_available() {
        return;
    }
    for (when, code) in [
        ("before", "ws/nested-vcs"),
        ("ignored", "ws/nested-vcs-ignored"),
        ("late", "ws/cannot-tell"),
    ] {
        let sb = Sandbox::new(&format!("inner-worktree-{when}"));
        let project = sb.project();
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let tree = sb.ws_dir().join("alpha");
        fs::create_dir_all(sb.ws_dir()).unwrap();
        let add = |from: &Path, to: &Path| {
            git(
                from,
                &["worktree", "add", "-q", "--detach", to.to_str().unwrap()],
            );
        };
        add(&sb.project(), &tree);
        let id = sb.adopt(&tree);
        let inner = tree.join(".claude/worktrees/x");
        let add_inner = || {
            add(&tree, &inner);
            write(&inner, "unsaved.txt", "another agent's work\n");
        };
        if when == "ignored" {
            write(&tree, ".ckptignore", ".claude/\n");
        }
        let reclaim = ["ws", "reclaim", "alpha", "--yes", "--keep-branch", "--json"];
        let out = if when == "late" {
            paused_before_rename(&sb, &reclaim, add_inner)
        } else {
            add_inner();
            let saved = sb.ckpt(&["ws", "save", "alpha"]);
            assert_eq!(saved.code, 0, "{}{}", saved.stdout, saved.stderr);
            assert_eq!(
                saved.stdout.contains("1 nested Git worktree(s) not saved"),
                when == "before",
                "{}",
                saved.stdout
            );
            if when == "before" {
                // Everything else is saved, and still the answer is not "yes".
                let status = sb.ckpt(&["ws", "status", tree.to_str().unwrap()]);
                assert_eq!(status.code, 3, "{}{}", status.stdout, status.stderr);
                assert!(!status.stdout.contains("yes: matches"), "{}", status.stdout);
                assert!(
                    status.stdout.contains("first .claude/worktrees/x"),
                    "{}",
                    status.stdout
                );
            }
            sb.ckpt(&reclaim)
        };
        assert_ne!(out.code, 0, "{when}: {}{}", out.stdout, out.stderr);
        assert!(out.stderr.contains(code), "{when}: {}", out.stderr);
        assert_eq!(
            text(&sb.record(&id), &["state"]),
            "ready",
            "{when}: {}",
            out.stderr
        );
        let left = fs::read_to_string(inner.join("unsaved.txt")).unwrap();
        assert_eq!(left, "another agent's work\n", "{when}");
        assert!(tree.join(".git").is_file(), "{when}");
    }
}

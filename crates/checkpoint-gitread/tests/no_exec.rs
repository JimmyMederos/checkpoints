//! The no-exec test.
//!
//! `api_runs_without_exec_under_strace` re-runs this very test binary as a
//! child under `strace -f -e trace=execve,execveat`, where the child asks the
//! reader every question over a repository with packs, a stash, a linked
//! worktree and an upstream, and over the hostile repository whose config
//! names a program at every hook point. The trace must hold exactly one
//! exec: the test binary itself.
//!
//! A seccomp filter that denies `execve` would make the claim "cannot exec"
//! rather than "did not exec", but needs `unsafe` or a new dependency for
//! `prctl`/`seccomp`; the trace is what this workspace's unsafe policy
//! allows. `no_process_apis_in_the_crate` is the second line: the production
//! sources name no process-spawning API at all.
#![cfg(target_os = "linux")]

mod common;
#[path = "support/source_scan.rs"]
mod source_scan;

use std::path::Path;
use std::process::Command;

use checkpoint_gitread::{ReachOpts, ReflogScope, StatusOptions};
use common::*;

const CHILD_ENV: &str = "CKPT_GITREAD_NOEXEC_CHILD";

fn ask_everything(path: &Path) -> usize {
    let repo = open_repo(path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let mut n = 0;
    for (sec, r) in ours(&repo) {
        r.unwrap_or_else(|e| panic!("{} [{sec}]: {e}", path.display()));
        n += 1;
    }
    repo.status(StatusOptions { untracked: true })
        .expect("status");
    repo.staged_divergent().expect("staged_divergent");
    repo.reflog_only(ReflogScope::AllWorktrees, ReachOpts::default())
        .expect("reflog_only");
    repo.worktrees().expect("worktrees");
    n + 3
}

/// Run as the child of the strace test; a no-op otherwise.
#[test]
fn child_entry() {
    let Ok(paths) = std::env::var(CHILD_ENV) else {
        return;
    };
    let mut total = 0;
    for p in paths.split(':') {
        total += ask_everything(Path::new(p));
    }
    println!("CHILD-OK {total}");
}

/// The `execve`/`execveat` lines of an `strace -f` trace.
fn exec_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| {
            // `-f` prefixes lines with the pid.
            let body = l
                .trim_start()
                .trim_start_matches(|c: char| c.is_ascii_digit())
                .trim_start();
            body.starts_with("execve(") || body.starts_with("execveat(")
        })
        .collect()
}

fn have(cmd: &str) -> bool {
    Command::new(cmd).arg("--version").output().is_ok()
}

#[test]
fn api_runs_without_exec_under_strace() {
    if !have_git() {
        println!("SKIPPED (git is not installed): the fixture is built with it");
        return;
    }
    if !have("strace") {
        println!("SKIPPED (strace is not installed): the no-exec trace cannot run");
        return;
    }
    let scratch = Scratch::new("noexec");
    let fx = scratch.path().join("fx");
    let out = Command::new("bash")
        .arg(scripts_dir().join("mkfixture.sh"))
        .arg(&fx)
        .output()
        .expect("mkfixture.sh");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let hostile = scratch.path().join("hostile");
    let out = Command::new("bash")
        .arg(scripts_dir().join("mkhostile.sh"))
        .arg(&hostile)
        .arg("noinclude")
        .output()
        .expect("mkhostile.sh");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let trace = scratch.path().join("trace.txt");
    let exe = std::env::current_exe().unwrap();
    let paths = format!(
        "{}:{}:{}",
        fx.join("main").display(),
        fx.join("wt").display(),
        hostile.display()
    );
    let out = Command::new("strace")
        .args(["-f", "-qq", "-e", "trace=execve,execveat", "-o"])
        .arg(&trace)
        .arg("--")
        .arg(&exe)
        .args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, paths)
        .output()
        .expect("run strace");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "the traced child failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("CHILD-OK"),
        "the child did not run the API:\n{stdout}"
    );

    let text = std::fs::read_to_string(&trace).expect("trace file");
    let execs = exec_lines(&text);
    println!("trace:\n{text}");
    assert_eq!(
        execs.len(),
        1,
        "expected exactly one exec (the test binary), got:\n{}",
        execs.join("\n")
    );
    assert!(
        execs[0].contains(exe.to_str().unwrap()),
        "the one exec is not the test binary: {}",
        execs[0]
    );
}

/// The detector itself: a program that does spawn another shows up in the
/// same count, so "exactly one" above is not vacuous.
#[test]
fn the_trace_sees_a_spawned_program() {
    if !have("strace") {
        println!("SKIPPED (strace is not installed): the no-exec trace cannot run");
        return;
    }
    let scratch = Scratch::new("noexec-ctl");
    let trace = scratch.path().join("trace.txt");
    let st = Command::new("strace")
        .args(["-f", "-qq", "-e", "trace=execve,execveat", "-o"])
        .arg(&trace)
        .args(["--", "sh", "-c", "exec true"])
        .status()
        .expect("run strace");
    assert!(st.success());
    let text = std::fs::read_to_string(&trace).unwrap();
    assert!(
        exec_lines(&text).len() >= 2,
        "sh -c 'exec true' must show two execs:
{text}"
    );
}

#[test]
fn no_process_apis_in_the_crate() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let banned = [
        "std::process",
        "process::Command",
        "Command::new",
        "libc::",
        "execve",
        "execv(",
        "posix_spawn",
        "unsafe ",
        "extern \"C\"",
        "std::os::unix::process",
    ];
    let hits = source_scan::forbidden_tokens(&src, &banned, true)
        .expect("read every Rust source recursively");
    assert!(
        hits.is_empty(),
        "a process-spawning or unsafe construct in the production sources:\n{}",
        hits.join("\n")
    );
}

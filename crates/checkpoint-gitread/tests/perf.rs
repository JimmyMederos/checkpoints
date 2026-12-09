//! Performance against `git status` on the linux corpus (shallow, ~96k
//! files), when it is present. Numbers are printed; the target is
//! warm <= 3x git.
//!
//! - Run in release for meaningful numbers: `cargo test --release -p
//!   checkpoint-gitread --test perf -- --nocapture`.
//! - `CKPT_GITREAD_PERF_ASSERT=1` turns the 3x target into an assertion
//!   (off by default: a loaded shared box makes ratios noisy).
//! - `CKPT_GITREAD_PERF_COLD=1` requests page-cache eviction before each
//!   measured operation (needs python3). This is advisory, not proof of cold IO.
//! - This benchmark requires a clean tracked corpus with no hidden entries or
//!   gitlinks. Every timed answer is checked; it is not a general status oracle.
//! - Reader status time excludes opening the repository, as in the original
//!   <=3x target. Open and total times are also printed, explicitly.
//! - Git subprocesses discard inherited `GIT_*` overrides while retaining the
//!   test runner's explicit settings, so Git and the reader use the same corpus.
#![cfg(target_os = "linux")]

mod common;

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use checkpoint_gitread::{Limits, Status, StatusOptions};
use common::*;

fn corpus() -> Option<PathBuf> {
    let home = std::env::var_os("CKPT_GITREAD_CORPORA").or_else(|| std::env::var_os("HOME"))?;
    let p = PathBuf::from(home).join("seideas/repos/linux");
    p.join(".git")
        .try_exists()
        .expect("check optional Linux corpus")
        .then_some(p)
}

fn time<T>(f: impl FnOnce() -> T) -> (Duration, T) {
    let t = Instant::now();
    let v = f();
    (t.elapsed(), v)
}

fn git_cmd(dir: &std::path::Path) -> Command {
    use std::os::unix::ffi::OsStrExt;
    let mut command = common::git_cmd(dir);
    for (key, _) in std::env::vars_os() {
        if key.as_bytes().starts_with(b"GIT_")
            && !command.get_envs().any(|(explicit, _)| explicit == key)
        {
            command.env_remove(key);
        }
    }
    command
}

fn git(dir: &std::path::Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = git_cmd(dir).args(args).output().ok()?;
    output.status.success().then_some(output.stdout)
}

fn require_clean_git(output: &Output) {
    assert!(
        output.status.success(),
        "benchmark Git failed: status={}, stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(4096)])
    );
    assert!(
        output.stdout.is_empty(),
        "benchmark requires clean tracked Git status; got {} output bytes",
        output.stdout.len()
    );
}

fn git_status(dir: &std::path::Path) -> Duration {
    let (duration, output) = time(|| {
        git_cmd(dir)
            .args([
                "status",
                "--porcelain=v2",
                "-z",
                "--untracked-files=no",
                "--ignore-submodules=all",
            ])
            .output()
            .expect("git status")
    });
    require_clean_git(&output);
    duration
}

fn require_clean_reader(status: &Status, expected_tracked: u64) {
    assert!(
        expected_tracked > 0,
        "empty corpus is not a useful benchmark"
    );
    assert_eq!(status.tracked, expected_tracked, "reader tracked count");
    assert!(status.staged.is_empty(), "reader reports staged changes");
    assert!(status.unmerged.is_empty(), "reader reports conflicts");
    assert!(
        status.worktree.is_empty(),
        "reader reports worktree changes"
    );
    assert!(
        status.intent_to_add.is_empty(),
        "reader reports intent-to-add"
    );
    assert!(
        status.hidden.is_empty(),
        "hidden paths invalidate clean comparison"
    );
    assert!(
        status.gitlinks.is_empty(),
        "gitlinks are outside this benchmark"
    );
    assert!(
        status.untracked.is_none(),
        "untracked scan was not requested"
    );
}

#[derive(Debug, Clone, Copy)]
struct ReaderTime {
    open: Duration,
    status: Duration,
    total: Duration,
}

fn ours_status(dir: &std::path::Path, threads: usize, expected_tracked: u64) -> ReaderTime {
    let start = Instant::now();
    let (open, repo) = time(|| {
        open_repo_with(
            dir,
            Limits {
                threads,
                ..Limits::default()
            },
        )
        .expect("open")
    });
    let (status, answer) = time(|| {
        repo.status(StatusOptions { untracked: false })
            .expect("status")
    });
    let total = start.elapsed();
    require_clean_reader(&answer, expected_tracked);
    ReaderTime {
        open,
        status,
        total,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Git,
    Single,
    Threaded,
}

fn sample_order(round: usize) -> [Operation; 3] {
    let mut order = [Operation::Git, Operation::Single, Operation::Threaded];
    order.rotate_left(round % 3);
    if round % 2 == 1 {
        order.reverse();
    }
    order
}

#[derive(Clone)]
struct CorpusSnapshot {
    head: Vec<u8>,
    index: Vec<u8>,
    tracked: Vec<u8>,
}

fn snapshot(dir: &std::path::Path) -> CorpusSnapshot {
    let head = git(dir, &["rev-parse", "HEAD"]).expect("read corpus HEAD");
    let index = std::fs::read(dir.join(".git/index")).expect("read corpus index");
    let tracked = git(dir, &["ls-files", "-z"]).expect("read corpus tracked paths");
    CorpusSnapshot {
        head,
        index,
        tracked,
    }
}

fn require_unchanged(before: &CorpusSnapshot, after: &CorpusSnapshot) {
    assert!(
        before.head == after.head,
        "corpus HEAD changed during measurement"
    );
    assert!(
        before.index == after.index,
        "corpus index changed during measurement"
    );
    assert!(
        before.tracked == after.tracked,
        "corpus tracked paths changed during measurement"
    );
}

fn evict(dir: &std::path::Path) -> bool {
    let script = scripts_dir().join("evict.py");
    Command::new("python3")
        .arg("-I")
        .arg(script)
        .arg(dir)
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn status_on_the_linux_corpus_against_git() {
    let enforce_target = std::env::var_os("CKPT_GITREAD_PERF_ASSERT").is_some();
    if !have_git() {
        assert!(
            !enforce_target,
            "performance admission requires trusted Git"
        );
        println!("SKIPPED (git is not installed)");
        return;
    }
    let Some(dir) = corpus() else {
        assert!(
            !enforce_target,
            "performance admission requires the Linux corpus"
        );
        println!("SKIP-LOUD: optional corpus absent for status_on_the_linux_corpus_against_git");
        return;
    };
    assert!(
        !enforce_target || !cfg!(debug_assertions),
        "performance admission requires a release build"
    );
    println!(
        "profile: {}",
        if cfg!(debug_assertions) {
            "DEBUG (numbers are not meaningful; use --release)"
        } else {
            "release"
        }
    );
    println!(
        "manifest: {}; binary: {}",
        env!("CARGO_MANIFEST_DIR"),
        std::env::current_exe().unwrap().display()
    );
    let before = snapshot(&dir);
    let tracked = before.tracked.iter().filter(|byte| **byte == 0).count() as u64;
    println!(
        "corpus HEAD: {}; tracked: {tracked}",
        String::from_utf8_lossy(&before.head).trim()
    );
    // Admit the fixture before asking for any cache eviction.
    let _ = git_status(&dir);
    let _ = ours_status(&dir, 0, tracked);
    if std::env::var_os("CKPT_GITREAD_PERF_COLD").is_some() {
        if evict(&dir) {
            let g = git_status(&dir);
            assert!(evict(&dir), "second cache-eviction request failed");
            let o = ours_status(&dir, 0, tracked);
            println!("cache-drop requested (advisory): git {:.6}s, reader open {:.6}s, status {:.6}s, total {:.6}s", g.as_secs_f64(), o.open.as_secs_f64(), o.status.as_secs_f64(), o.total.as_secs_f64());
        } else {
            assert!(!enforce_target, "requested cache eviction failed");
            println!("SKIP-LOUD: python3 or scripts/evict.py unavailable; cold numbers not taken");
        }
    }
    // Where the time goes (one pass each, warm).
    {
        let repo = open_repo(&dir).expect("open");
        let (t_idx, ix) = time(|| repo.index().expect("index"));
        let (t_hvi, _) = time(|| repo.head_vs_index().expect("head_vs_index"));
        let (t_ut, ut) = time(|| repo.untracked().expect("untracked"));
        println!(
            "breakdown: index {:.3}s ({} entries) | head_vs_index (incl. index) {:.3}s | untracked walk {:.3}s ({} files)",
            t_idx.as_secs_f64(),
            ix.entries.len(),
            t_hvi.as_secs_f64(),
            t_ut.as_secs_f64(),
            ut.len()
        );
    }
    // Warm: best of five of each, after one untimed pass of each.
    let _ = git_status(&dir);
    let _ = ours_status(&dir, 1, tracked);
    let _ = ours_status(&dir, 0, tracked);
    let mut git_samples = Vec::new();
    let mut single_samples = Vec::new();
    let mut threaded_samples = Vec::new();
    for round in 0..5 {
        let order = sample_order(round);
        println!("round {round}: {order:?}");
        for operation in order {
            match operation {
                Operation::Git => {
                    let duration = git_status(&dir);
                    println!("sample {round} git status_ns={}", duration.as_nanos());
                    git_samples.push(duration);
                }
                Operation::Single | Operation::Threaded => {
                    let threads = usize::from(operation == Operation::Single);
                    let sample = ours_status(&dir, threads, tracked);
                    println!(
                        "sample {round} {operation:?} open_ns={} status_ns={} total_ns={}",
                        sample.open.as_nanos(),
                        sample.status.as_nanos(),
                        sample.total.as_nanos()
                    );
                    if operation == Operation::Single {
                        single_samples.push(sample.status);
                    } else {
                        threaded_samples.push(sample.status);
                    }
                }
            }
        }
    }
    require_unchanged(&before, &snapshot(&dir));
    let g = *git_samples.iter().min().unwrap();
    let o1 = *single_samples.iter().min().unwrap();
    let on = *threaded_samples.iter().min().unwrap();
    assert!(!g.is_zero(), "zero Git duration cannot define a ratio");
    let ratio = on.as_secs_f64() / g.as_secs_f64();
    println!(
        "warm (best of 5): git status {:.3}s | ours, 1 thread {:.3}s ({:.2}x) | ours, threaded {:.3}s ({:.2}x)",
        g.as_secs_f64(),
        o1.as_secs_f64(),
        o1.as_secs_f64() / g.as_secs_f64(),
        on.as_secs_f64(),
        ratio
    );
    if enforce_target {
        assert!(ratio <= 3.0, "warm status is {ratio:.2}x git, target <= 3x");
    }
}

#[test]
fn measurement_rejects_a_failed_git_command() {
    assert!(have_git(), "measurement control requires Git");
    let scratch = Scratch::new("perf-failed-git");
    let output = git_cmd(scratch.path()).arg("status").output().unwrap();
    assert!(
        !output.status.success(),
        "control must exercise Git failure"
    );
    assert!(std::panic::catch_unwind(|| require_clean_git(&output)).is_err());
}

#[test]
fn measurement_checks_are_wired_to_real_status_samples() {
    assert!(have_git(), "measurement control requires Git");
    let scratch = Scratch::new("perf-real-answers");
    let root = scratch.path();
    assert!(git(root, &["init", "-q", "-b", "main"]).is_some());
    assert!(git(root, &["config", "core.autocrlf", "false"]).is_some());
    std::fs::write(root.join("tracked"), b"before\n").unwrap();
    assert!(git(root, &["add", "tracked"]).is_some());
    assert!(git(root, &["commit", "-qm", "fixture"]).is_some());
    let _ = git_status(root);
    let _ = ours_status(root, 1, 1);
    assert!(std::panic::catch_unwind(|| ours_status(root, 1, 2)).is_err());
    std::fs::write(root.join("tracked"), b"changed tracked content\n").unwrap();
    assert!(std::panic::catch_unwind(|| git_status(root)).is_err());
    assert!(std::panic::catch_unwind(|| ours_status(root, 1, 1)).is_err());
}

#[test]
fn measurement_rejects_dirty_or_incomplete_answers() {
    use checkpoint_gitread::{ChangeKind, StagedChange, WorktreeChange, WorktreeChangeKind};
    let clean = Status {
        tracked: 1,
        ..Status::default()
    };
    require_clean_reader(&clean, 1);
    assert!(std::panic::catch_unwind(|| require_clean_reader(&Status::default(), 1)).is_err());
    for variant in 0..7 {
        let mut answer = clean.clone();
        match variant {
            0 => answer.staged.push(StagedChange {
                path: b"a".to_vec(),
                kind: ChangeKind::Added,
            }),
            1 => answer.unmerged.push(b"a".to_vec()),
            2 => answer.worktree.push(WorktreeChange {
                path: b"a".to_vec(),
                kind: WorktreeChangeKind::Modified,
            }),
            3 => answer.intent_to_add.push(b"a".to_vec()),
            4 => answer.hidden.push(b"a".to_vec()),
            5 => answer.gitlinks.push(b"a".to_vec()),
            _ => answer.untracked = Some(Vec::new()),
        }
        assert!(
            std::panic::catch_unwind(|| require_clean_reader(&answer, 1)).is_err(),
            "variant {variant}"
        );
    }
    use std::os::unix::process::ExitStatusExt;
    let dirty = Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: b"changed\0".to_vec(),
        stderr: Vec::new(),
    };
    assert!(std::panic::catch_unwind(|| require_clean_git(&dirty)).is_err());
}

#[test]
fn measurement_order_covers_each_operation_and_snapshot_changes_refuse() {
    for round in 0..5 {
        let order = sample_order(round);
        for operation in [Operation::Git, Operation::Single, Operation::Threaded] {
            assert_eq!(order.iter().filter(|item| **item == operation).count(), 1);
        }
    }
    assert_ne!(sample_order(0), sample_order(1));
    let before = CorpusSnapshot {
        head: b"head".to_vec(),
        index: b"index".to_vec(),
        tracked: b"paths".to_vec(),
    };
    require_unchanged(&before, &before);
    for field in 0..3 {
        let mut after = before.clone();
        match field {
            0 => after.head.push(1),
            1 => after.index.push(1),
            _ => after.tracked.push(1),
        }
        assert!(std::panic::catch_unwind(|| require_unchanged(&before, &after)).is_err());
    }
}

#[test]
fn measurement_eviction_script_rejects_missing_corpus() {
    let scratch = Scratch::new("perf-eviction-refusal");
    let output = Command::new("python3")
        .arg("-I")
        .arg(scripts_dir().join("evict.py"))
        .arg(scratch.path().join("does-not-exist"))
        .output()
        .expect("python3 is required for the eviction control");
    assert!(
        !output.status.success(),
        "missing corpus cannot be successful eviction"
    );
}

// Independent measurement review: owned fixtures only, no real corpus/eviction.
fn review_fixture(root: &std::path::Path) {
    std::fs::create_dir_all(root).unwrap();
    assert!(git(root, &["init", "-q", "-b", "main"]).is_some());
    assert!(git(root, &["config", "core.autocrlf", "false"]).is_some());
    std::fs::write(root.join("tracked"), b"fixture\n").unwrap();
    assert!(git(root, &["add", "tracked"]).is_some());
    assert!(git(root, &["commit", "-qm", "fixture"]).is_some());
}

fn review_child(home: &std::path::Path) -> Command {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "status_on_the_linux_corpus_against_git",
            "--nocapture",
        ])
        .env("CKPT_GITREAD_CORPORA", home)
        .env_remove("CKPT_GITREAD_PERF_ASSERT")
        .env_remove("CKPT_GITREAD_PERF_COLD");
    child
}

fn review_panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

#[test]
fn measurement_review_failed_git_sample_guard_is_wired() {
    let scratch = Scratch::new("review-failed-status");
    let failure = std::panic::catch_unwind(|| git_status(scratch.path()))
        .expect_err("real Git failure must reject the timed sample");
    assert!(review_panic_text(failure).contains("benchmark Git failed"));
}

#[test]
fn measurement_review_reader_sample_guard_is_wired() {
    let scratch = Scratch::new("review-reader-count");
    review_fixture(scratch.path());
    let failure = std::panic::catch_unwind(|| ours_status(scratch.path(), 1, 2))
        .expect_err("real reader answer must reject a wrong expected count");
    assert!(review_panic_text(failure).contains("reader tracked count"));
}

#[test]
fn measurement_review_snapshot_guard_is_wired_after_all_samples() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("review-snapshot-wiring");
    let root = scratch.path().join("seideas/repos/linux");
    review_fixture(&root);
    let bin = scratch.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let wrapper = bin.join("git");
    std::fs::write(&wrapper, br#"#!/usr/bin/python3
import os, pathlib, subprocess, sys
base = pathlib.Path(os.environ['REVIEW_CONTROL_ROOT'])
if 'status' in sys.argv[1:]:
    counter = base / 'status-count'
    n = int(counter.read_text()) + 1 if counter.exists() else 1
    counter.write_text(str(n))
    if n == 7:
        subprocess.run(['/usr/bin/git', 'commit', '--allow-empty', '-qm', 'review HEAD change'], check=True)
        (base / 'head-changed').write_text('after seventh Git status')
sys.exit(subprocess.call(['/usr/bin/git'] + sys.argv[1:]))
"#).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = review_child(scratch.path())
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .env("REVIEW_CONTROL_ROOT", scratch.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        scratch.path().join("head-changed").exists(),
        "control never changed HEAD: {stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("sample 4"),
        "control did not reach final sampling: {stdout}\n{stderr}"
    );
    assert!(
        !output.status.success(),
        "changed corpus was accepted: {stdout}\n{stderr}"
    );
    assert!(
        stderr.contains("corpus HEAD changed during measurement"),
        "wrong failure: {stdout}\n{stderr}"
    );
}

#[test]
fn measurement_review_qualification_requires_corpus() {
    let scratch = Scratch::new("review-missing-corpus");
    let output = review_child(scratch.path())
        .env("CKPT_GITREAD_PERF_ASSERT", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("performance admission requires the Linux corpus"));
}

#[test]
#[cfg(debug_assertions)]
fn measurement_review_qualification_requires_release() {
    let scratch = Scratch::new("review-debug-admission");
    review_fixture(&scratch.path().join("seideas/repos/linux"));
    let output = review_child(scratch.path())
        .env("CKPT_GITREAD_PERF_ASSERT", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("performance admission requires a release build"));
}

#[test]
fn measurement_review_qualification_requires_git() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("review-no-git");
    let wrapper = scratch.path().join("git");
    std::fs::write(&wrapper, b"#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = review_child(scratch.path())
        .env("CKPT_GITREAD_PERF_ASSERT", "1")
        .env("PATH", scratch.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("performance admission requires trusted Git"));
}

#[test]
fn measurement_ignores_redirected_git_environment() {
    let scratch = Scratch::new("review-redirected-git");
    let corpus = scratch.path().join("seideas/repos/linux");
    let other = scratch.path().join("other-repository");
    review_fixture(&corpus);
    review_fixture(&other);
    std::fs::write(other.join("tracked"), b"different repository contents\n").unwrap();
    assert!(git(&other, &["add", "tracked"]).is_some());
    assert!(git(&other, &["commit", "-qm", "different repository"]).is_some());
    assert_ne!(
        git(&corpus, &["rev-parse", "HEAD"]),
        git(&other, &["rev-parse", "HEAD"])
    );
    let output = review_child(scratch.path())
        .env("GIT_DIR", other.join(".git"))
        .env("GIT_WORK_TREE", &other)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "sanitized benchmark failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let corpus_head = String::from_utf8(git(&corpus, &["rev-parse", "HEAD"]).unwrap()).unwrap();
    let other_head = String::from_utf8(git(&other, &["rev-parse", "HEAD"]).unwrap()).unwrap();
    assert!(stdout.contains(&format!("corpus HEAD: {}; tracked: 1", corpus_head.trim())));
    assert!(
        !stdout.contains(other_head.trim()),
        "Git used the other repository"
    );
    assert!(stdout.contains("sample 4"), "sampling did not complete");
}

#[test]
fn measurement_ignores_inherited_git_configuration() {
    let scratch = Scratch::new("review-git-config-env");
    review_fixture(&scratch.path().join("seideas/repos/linux"));
    for key in [
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_INDEX_FILE",
    ] {
        let output = review_child(scratch.path())
            .env(key, "invalid")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "inherited {key}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("sample 4"));
    }
}

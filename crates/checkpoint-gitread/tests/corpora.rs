//! Differential test on real repositories, when they are present:
//! `~/seideas/repos/gitea`, `~/seideas/repos/linux` (shallow, ~96k files) and
//! a snapshot of `~/checkpoints` itself (packs, stashes, linked worktrees).
//!
//! A corpus that is absent is skipped LOUDLY (a `SKIP-LOUD` line), not
//! silently. Override the root with `CKPT_GITREAD_CORPORA` (default `$HOME`).
//! The live `~/checkpoints` is only used as a Git transfer source. A mirror
//! transfer supplies a consistent set of refs and their reachable objects;
//! copying a live `.git` directory could mix new refs with older objects.
//! Reflogs and linked-worktree fixtures are created inside the owned clone.
#![cfg(target_os = "linux")]

mod common;

use std::path::{Path, PathBuf};

use checkpoint_gitread::Reason;
use common::*;

fn home() -> PathBuf {
    std::env::var_os("CKPT_GITREAD_CORPORA")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn run_corpus(name: &str, path: &Path, expect: E) {
    let mut report = Vec::new();
    let started = std::time::Instant::now();
    let r = check_case(
        path.parent().expect("parent"),
        &path.file_name().unwrap().to_string_lossy(),
        &expect,
        &mut report,
    );
    for l in &report {
        println!("{l}");
    }
    println!(
        "corpus {name}: compared in {:.1}s",
        started.elapsed().as_secs_f64()
    );
    if let Err(f) = r {
        panic!("corpus {name} differs from git:\n{f}");
    }
}

fn corpus(rel: &str, test: &str) -> Option<PathBuf> {
    let p = home().join(rel);
    if p.join(".git").try_exists().expect("check optional corpus") {
        Some(p)
    } else {
        println!("optional corpus is absent at {}", p.display());
        println!("SKIP-LOUD: optional corpus absent for {test}");
        None
    }
}

#[test]
fn gitea_matches_git() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    if let Some(p) = corpus("seideas/repos/gitea", "gitea_matches_git") {
        // The gitea corpus is a partial clone: the reader refuses it, and says so.
        let partial = git_text(&p, &["config", "--get", "remote.origin.promisor"]).is_some();
        let expect = if partial {
            E::Open(Reason::PartialClone)
        } else {
            E::Same
        };
        run_corpus("gitea", &p, expect);
    }
}

#[test]
fn linux_shallow_matches_git_and_refuses_history() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    if let Some(p) = corpus(
        "seideas/repos/linux",
        "linux_shallow_matches_git_and_refuses_history",
    ) {
        run_corpus("linux", &p, E::HistoryRefused(Reason::Shallow));
    }
}

#[test]
fn checkpoints_snapshot_matches_git() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let Some(src) = corpus("checkpoints", "checkpoints_snapshot_matches_git") else {
        return;
    };
    let scratch = Scratch::new("ckpt-snap");
    let dst = scratch.path().join("ck");
    std::fs::create_dir_all(&dst).unwrap();
    transfer_snapshot(&src, &dst);
    // The copy's refs and objects are real; materialise a work tree from it
    // and make it dirty in a few ways.
    assert!(git(&dst, &["reset", "-q", "--hard", "HEAD"]).is_some());
    // Clone transfer deliberately excludes the source's mutable administrative
    // files. Exercise reflogs and registry discovery using owned fixtures.
    assert!(git(&dst, &["config", "core.logAllRefUpdates", "true"]).is_some());
    assert!(git(
        &dst,
        &["commit", "--allow-empty", "-qm", "corpus snapshot fixture"]
    )
    .is_some());
    let linked = scratch.path().join("linked");
    let linked_status = git_cmd(&dst)
        .args(["worktree", "add", "--detach"])
        .arg(&linked)
        .arg("HEAD")
        .output()
        .unwrap();
    assert!(
        linked_status.status.success(),
        "create owned linked worktree: {}",
        String::from_utf8_lossy(&linked_status.stderr)
    );
    std::fs::write(dst.join("README.md"), b"owned stash fixture\n").unwrap();
    assert!(git(&dst, &["stash", "push", "-qm", "corpus snapshot stash"]).is_some());
    std::fs::write(dst.join("README.md"), b"changed by the corpus test\n").unwrap();
    std::fs::write(dst.join("untracked-by-the-corpus-test.txt"), b"u\n").unwrap();
    std::fs::write(dst.join("staged-by-the-corpus-test.txt"), b"s\n").unwrap();
    assert!(git(&dst, &["add", "staged-by-the-corpus-test.txt"]).is_some());
    std::fs::write(dst.join("staged-by-the-corpus-test.txt"), b"s2\n").unwrap();
    run_corpus("checkpoints (snapshot)", &dst, E::Same);
}

fn transfer_snapshot(src: &Path, dst: &Path) {
    let output = git_cmd(dst)
        .args(["clone", "--mirror", "--no-local", "--no-hardlinks", "--"])
        .arg(src)
        .arg(dst.join(".git"))
        .output()
        .expect("transfer corpus snapshot");
    assert!(
        output.status.success(),
        "transfer {}: {}",
        src.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(git(dst, &["config", "core.bare", "false"]).is_some());
    // All copied refs must have their object closure before comparison starts.
    assert!(git(dst, &["fsck", "--connectivity-only", "--no-reflogs"]).is_some());
}

#[test]
fn transferred_snapshot_has_owned_metadata_and_complete_objects() {
    assert!(have_git(), "snapshot control requires Git");
    let scratch = Scratch::new("snapshot-transfer");
    let source = scratch.path().join("source");
    let destination = scratch.path().join("destination");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&destination).unwrap();
    assert!(git(&source, &["init", "-q", "-b", "main"]).is_some());
    std::fs::write(source.join("tracked"), b"snapshot contents\n").unwrap();
    assert!(git(&source, &["add", "tracked"]).is_some());
    assert!(git(&source, &["commit", "-qm", "source"]).is_some());
    std::fs::write(
        source.join(".git/source-only-runtime-marker"),
        b"source metadata",
    )
    .unwrap();
    let head = git(&source, &["rev-parse", "HEAD"]).unwrap();
    transfer_snapshot(&source, &destination);
    assert_eq!(git(&destination, &["rev-parse", "HEAD"]).unwrap(), head);
    assert_eq!(
        git(&destination, &["show", "HEAD:tracked"]).unwrap(),
        b"snapshot contents\n"
    );
    assert!(!destination.join(".git/source-only-runtime-marker").exists());
    assert!(!destination.join(".git/objects/info/alternates").exists());
    assert!(std::fs::read_dir(destination.join(".git/objects/pack"))
        .unwrap()
        .any(|entry| entry
            .unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "pack")));
    assert!(git(&source, &["status", "--porcelain=v2"])
        .unwrap()
        .is_empty());
    assert_eq!(git(&source, &["rev-parse", "HEAD"]).unwrap(), head);
}

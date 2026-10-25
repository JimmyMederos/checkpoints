//! Public-call control for streamed staging without a virtual directory table.
//! Git builds the index and tree objects; no working-tree directory fanout is
//! needed. The directory count made the former auxiliary table exceed this
//! budget. Streaming still validates every stored tree and returns exact answers.
#![cfg(target_os = "linux")]

mod common;

use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use checkpoint_gitread::{Limits, Oid};
use common::*;

fn git_input(root: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = git_cmd(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start trusted fixture Git");
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn public_head_vs_index_streams_without_a_virtual_directory_table() {
    assert!(have_git(), "this regression requires trusted Git");
    let scratch = Scratch::new("index-tree-budget");
    let root = scratch.path();
    assert!(git(root, &["init", "-q", "-b", "main"]).is_some());
    let blob = git_input(root, &["hash-object", "-w", "--stdin"], b"fixture\n");
    const FILES: usize = 512;
    const DIRS_PER_FILE: usize = 16;
    let suffix = "d/".repeat(DIRS_PER_FILE - 1);
    let mut input = String::new();
    for i in 0..FILES {
        input.push_str(&format!("100644 {blob}\tb{i:04}/{suffix}file\n"));
    }
    git_input(root, &["update-index", "--index-info"], input.as_bytes());

    // write-tree adds a large optional TREE cache to its index. Use a copy so
    // the index under test contains only the validated entries we requested.
    let tree_index = root.join(".git/tree-index");
    std::fs::copy(root.join(".git/index"), &tree_index).unwrap();
    let output = git_cmd(root)
        .env("GIT_INDEX_FILE", &tree_index)
        .arg("write-tree")
        .output()
        .unwrap();
    assert!(output.status.success(), "write-tree must succeed");
    let tree = String::from_utf8(output.stdout).unwrap();
    let commit = git_input(root, &["commit-tree", tree.trim()], b"fixture\n");
    assert!(git(root, &["update-ref", "HEAD", &commit]).is_some());
    let head = Oid::from_hex(commit.as_bytes()).unwrap();
    assert_eq!(
        std::fs::read_dir(root).unwrap().count(),
        1,
        "the fixture must contain only .git, with no materialized worktree"
    );
    let index_bytes = std::fs::metadata(root.join(".git/index")).unwrap().len();
    assert!(index_bytes < 96 * 1024, "fixture index unexpectedly grew");

    let limits = Limits {
        memory: 384 * 1024,
        max_object: 1024 * 1024,
        ..Limits::default()
    };
    let low = open_repo_with(root, limits).unwrap();
    let index = low.index().expect("the small budget must parse this index");
    assert_eq!(index.entries.len(), FILES);
    assert!(index
        .entries
        .iter()
        .all(|e| e.stage == 0 && !e.intent_to_add));
    drop(index); // A separate retained result must not consume this query's headroom.
    assert!(
        low.commit_exists(&head).unwrap(),
        "commit inflation must fit"
    );
    let answer = low
        .head_vs_index()
        .expect("streamed staging fits without the virtual directory table");
    assert!(answer.0.is_empty());
    assert!(answer.1.is_empty());

    let directories = (1 + FILES * DIRS_PER_FILE) as u64;
    assert!(directories * 32 > limits.memory / 2);

    let oracle = git(root, &["diff-index", "--cached", "--name-status", "HEAD"]).unwrap();
    assert!(
        oracle.is_empty(),
        "trusted Git must report no staged changes"
    );
    let generous = open_repo_with(
        root,
        Limits {
            memory: 64 * 1024 * 1024,
            ..limits
        },
    )
    .unwrap();
    assert_eq!(
        &*generous.head_vs_index().unwrap(),
        &(Vec::new(), Vec::new())
    );
    println!(
        "index-tree-budget: files={FILES}, directories={directories}, index_bytes={index_bytes}, \
         low_memory={}, streamed=clean, generous_memory={}",
        limits.memory,
        64 * 1024 * 1024
    );
}

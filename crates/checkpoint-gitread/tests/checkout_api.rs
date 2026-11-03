//! The checkout reader (`resolve_commit`, `commit_tree`, `visit_tree`,
//! `read_blob`), compared with git on repositories built here: every
//! revision form it accepts resolves to git's commit, every other form is
//! `Unsupported` (the caller asks git), and the tree rows and blob bytes
//! are git's (`ls-tree -r`, `cat-file blob`), packed or loose.
#![cfg(target_os = "linux")]

mod common;

use checkpoint_gitread::{Reason, TreeRow};
use common::*;

fn repo() -> (Scratch, std::path::PathBuf) {
    let scratch = Scratch::new("checkout-api");
    let dir = scratch.path().join("r");
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]).unwrap();
    std::fs::create_dir_all(dir.join("src/deep")).unwrap();
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    std::fs::write(dir.join("a-b"), "dash\n").unwrap();
    std::fs::write(dir.join("src/deep/x.rs"), "fn x() {}\n").unwrap();
    std::os::unix::fs::symlink("a.txt", dir.join("link")).unwrap();
    git(&dir, &["add", "-A"]).unwrap();
    git(&dir, &["commit", "-q", "-m", "one"]).unwrap();
    git(&dir, &["tag", "-a", "-m", "t", "v1"]).unwrap();
    git(&dir, &["tag", "light"]).unwrap();
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    git(&dir, &["commit", "-q", "-am", "two"]).unwrap();
    git(&dir, &["branch", "side", "HEAD~1"]).unwrap();
    (scratch, dir)
}

fn rev(dir: &std::path::Path, spec: &str) -> String {
    git_text(dir, &["rev-parse", &format!("{spec}^{{commit}}")])
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn every_accepted_revision_is_git_s_commit() {
    if !have_git() {
        eprintln!("SKIPPED: no git");
        return;
    }
    let (_scratch, dir) = repo();
    let repo = open_repo(&dir).unwrap();
    let full = rev(&dir, "HEAD");
    for spec in [
        "HEAD",
        "@",
        "main",
        "side",
        "v1",
        "light",
        "refs/heads/main",
        "refs/tags/v1",
        full.as_str(),
        &full.to_ascii_uppercase(),
    ] {
        let got = repo.resolve_commit(spec).unwrap().map(|o| o.to_hex());
        assert_eq!(got.as_deref(), Some(rev(&dir, spec).as_str()), "{spec}");
    }
    assert_eq!(repo.resolve_commit("no-such-branch").unwrap(), None);
    assert_eq!(repo.resolve_commit(&"0".repeat(40)).unwrap(), None);
    // A pseudo-ref, and a file in the git directory that shadows a branch
    // (git's first lookup rule): git's to answer.
    git(&dir, &["update-ref", "ORIG_HEAD", "HEAD~1"]).unwrap();
    std::fs::write(dir.join(".git/side"), format!("{full}\n")).unwrap();
    for spec in [
        "HEAD~1",
        "main^",
        "HEAD@{0}",
        &full[..7],
        "-x",
        "a:b",
        "ORIG_HEAD",
        "FETCH_HEAD",
        "side",
    ] {
        let err = repo.resolve_commit(spec).unwrap_err();
        assert_eq!(err.reason, Reason::Unsupported, "{spec}");
    }
}

#[test]
fn tree_rows_and_blobs_are_git_s_packed_or_loose() {
    if !have_git() {
        eprintln!("SKIPPED: no git");
        return;
    }
    let (_scratch, dir) = repo();
    for packed in [false, true] {
        if packed {
            git(&dir, &["gc", "-q", "--aggressive"]).unwrap();
        }
        let repo = open_repo(&dir).unwrap();
        let commit = repo.resolve_commit("HEAD").unwrap().unwrap();
        let tree = repo.commit_tree(&commit).unwrap();
        let want_tree = git_text(&dir, &["rev-parse", "HEAD^{tree}"]).unwrap();
        assert_eq!(tree.to_hex(), want_tree.trim());
        let mut rows: Vec<TreeRow> = Vec::new();
        repo.visit_tree(&tree, &mut |row| {
            rows.push(row);
            Ok(())
        })
        .unwrap();
        let ours: Vec<String> = rows
            .iter()
            .map(|r| {
                format!(
                    "{:06o} {} {}",
                    r.mode,
                    r.oid.to_hex(),
                    String::from_utf8_lossy(&r.path)
                )
            })
            .collect();
        let theirs: Vec<String> = git_text(
            &dir,
            &[
                "ls-tree",
                "-r",
                "--format=%(objectmode) %(objectname) %(path)",
                "HEAD",
            ],
        )
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
        assert_eq!(ours, theirs, "packed: {packed}");
        for row in &rows {
            let bytes = repo.read_blob(&row.oid).unwrap();
            let want = git(&dir, &["cat-file", "blob", &row.oid.to_hex()]).unwrap();
            assert_eq!(bytes, want, "{}", String::from_utf8_lossy(&row.path));
        }
        // A tree is not a blob.
        assert_eq!(
            repo.read_blob(&tree).unwrap_err().reason,
            Reason::CorruptObject
        );
    }
}

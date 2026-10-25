//! A sibling's detached HEAD reflog must not leak into the Current oracle.
#![cfg(target_os = "linux")]

mod common;

use checkpoint_gitread::{Oid, ReachOpts, ReflogScope};
use common::*;

#[test]
fn current_oracle_excludes_sibling_only_history_but_all_worktrees_preserves_it() {
    assert!(have_git(), "this regression requires trusted git");
    let scratch = Scratch::new("reflog-scope");
    let main = scratch.path().join("main");
    let sibling = scratch.path().join("sibling");
    std::fs::create_dir(&main).unwrap();
    assert!(git(&main, &["init", "-q", "-b", "main"]).is_some());
    std::fs::write(main.join("file"), b"base\n").unwrap();
    assert!(git(&main, &["add", "file"]).is_some());
    assert!(git(&main, &["commit", "-qm", "base"]).is_some());
    assert!(git_cmd(&main)
        .args(["worktree", "add", "--detach"])
        .arg(&sibling)
        .arg("HEAD")
        .output()
        .unwrap()
        .status
        .success());
    std::fs::write(sibling.join("file"), b"sibling only\n").unwrap();
    assert!(git(&sibling, &["add", "file"]).is_some());
    assert!(git(&sibling, &["commit", "-qm", "sibling-only"]).is_some());
    let lost = git_text(&sibling, &["rev-parse", "HEAD"]).unwrap();
    let lost = Oid::from_hex(lost.trim().as_bytes()).unwrap();
    // Switch back without deleting files; the commit remains in this generated
    // sibling's HEAD reflog, and never appeared in any shared branch reflog.
    assert!(git(&sibling, &["switch", "--detach", "HEAD^"]).is_some());
    let all_git = git_text(&main, &["rev-list", "--reflog", "--not", "--glob=refs/*"]).unwrap();
    assert_eq!(all_git.trim(), lost.to_hex());
    let current_git = git_text(
        &main,
        &[
            "rev-list",
            "--single-worktree",
            "--reflog",
            "--not",
            "--glob=refs/*",
        ],
    )
    .unwrap();
    assert!(current_git.is_empty());
    let repo = open_repo(&main).unwrap();
    let current = repo
        .reflog_only(ReflogScope::Current, ReachOpts::default())
        .unwrap();
    assert_eq!(current.count, 0);
    assert!(current.ids.is_empty() && !current.ids_truncated);
    let all = repo
        .reflog_only(ReflogScope::AllWorktrees, ReachOpts::default())
        .unwrap();
    assert_eq!(all.count, 1);
    assert_eq!(all.ids, [lost]);
    assert!(!all.ids_truncated);

    // Exercise the actual differential oracle, not only independent commands.
    let mut report = Vec::new();
    check_case(scratch.path(), "main", &E::Same, &mut report).unwrap();
}

//! Inventory is portable even where the Linux activity checks are unavailable.
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_testdir::TestDir;
use std::{fs, process::Command};
use ws_sandbox::{get, git, int, snapshot, text, BIN};

#[test]
fn inventory_reports_logical_sizes_without_activity_decisions_or_store_writes() {
    let base = TestDir::new("cleanup-inventory");
    let main = base.join("main project");
    let tree = base.join("work 'one'");
    fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    fs::write(main.join("tracked"), "base").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "base"]);
    git(
        &main,
        &["worktree", "add", "-qb", "topic", tree.to_str().unwrap()],
    );
    fs::write(tree.join("draft"), [42; 8192]).unwrap();
    let before = snapshot(&base);
    let run = |args: &[&str], code: i32| {
        let out = Command::new(BIN)
            .current_dir(&main)
            .args(["cleanup", "inventory", ".", "--json"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        checkpoint_format::parse_json_bytes(&out.stdout).unwrap()
    };
    let doc = run(&[], 0);
    assert_eq!(text(&doc, &["action"]), "inventory");
    let rows = get(&doc, &["worktrees"]).as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert!(int(row, &["logical_bytes"]) >= 8192);
    assert!(get(row, &["selection"]).is_null());
    assert_eq!(text(row, &["branch"]), "topic");
    run(&["--yes"], 2);
    run(&["--handoff"], 2);
    assert_eq!(snapshot(&base), before);
}

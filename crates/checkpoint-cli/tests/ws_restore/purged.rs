//! A workspace that a stale run deleted comes back (on Linux this needs sudo
//! for `--sudo-scan`, like `ws_stale_lifecycle.rs`), and one with more folders
//! than a process may have files open.

use super::*;

fn sudo_ok(test: &str) -> bool {
    // Windows lists who uses a tree without it.
    if cfg!(windows) {
        return true;
    }
    let ok = std::process::Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        println!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
        eprintln!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
    }
    ok
}

#[test]
fn a_purged_stale_workspace_comes_back_and_a_quarantined_one_is_moved_back() {
    if !sudo_ok("a_purged_stale_workspace_comes_back") {
        return;
    }
    let sb = Sandbox::new("restore-purge");
    let tree = rich_tree(&sb, "w1");
    let id = sb.adopt(&tree);
    let expected = project_snapshot(&tree, &["target"]);
    let stale = |grace: &str| {
        sb.ckpt(&[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
            "--grace",
            grace,
            "--json",
        ])
    };
    let out = stale("0s");
    assert!(
        out.code == 0 || out.code == 3,
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(record_state(&sb, &id), "quarantined", "{}", out.stdout);
    let out = restore(&sb, &["w1", "--yes"]);
    assert_eq!(
        refused_code(&out),
        "ws/restore-quarantined",
        "{}",
        out.stderr
    );
    // The purge: compared with the rescue, deleted, `reclaimed`.
    let out = stale("0s");
    assert!(
        out.code == 0 || out.code == 3,
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(record_state(&sb, &id), "reclaimed", "{}", out.stdout);
    assert!(!tree.exists());
    // The purge's tip is the last (here the only) part, and the counts are
    // that part's (review N1).
    let reclaim = get(&sb.record(&id), &["reclaim"]).clone();
    let parts: Vec<&str> = get(&reclaim, &["rescue_checkpoints"])
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        parts.last().copied(),
        Some(text(&reclaim, &["rescue_checkpoint"]))
    );
    assert_eq!(int(&reclaim, &["saved_files"]) as usize, expected.len());
    let out = restore(&sb, &["w1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(project_snapshot(&tree, &[]), expected);
    assert_eq!(record_state(&sb, &id), "ready");
    // Not released any more: the next timer run does not take it straight
    // back (it was just written, so it is not idle either).
    assert!(sb
        .record(&id)
        .as_object()
        .unwrap()
        .get("released_at")
        .is_none());
}

/// Review item 1: the fresh-tree writer held one descriptor per directory
/// for the whole build, so a workspace with more directories than the open
/// file limit could be parked and never unparked (EMFILE). Under `ulimit -n
/// 1024`, 2,100 directories come back exactly.
#[test]
fn a_tree_with_more_directories_than_open_files_comes_back() {
    let sb = Sandbox::new("restore-many-dirs");
    let tree = sb.tree("alpha");
    for i in 0..2100 {
        write(
            &tree,
            &format!("many/d{:02}/e{i:04}/f.txt", i % 30),
            &format!("{i}\n"),
        );
    }
    sb.adopt(&tree);
    let expected = project_snapshot(&tree, &["target"]);
    reclaim_yes(&sb, "alpha");
    let command = support::ckpt_command(&sb, &["ws", "restore", "alpha", "--yes", "--json"]);
    #[cfg(unix)]
    let command = support::with_fd_limit(&command, 1024);
    let mut command = command;
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(project_snapshot(&tree, &[]), expected);
    assert_eq!(staging_in(&sb.ws_dir()), Vec::<String>::new());
}

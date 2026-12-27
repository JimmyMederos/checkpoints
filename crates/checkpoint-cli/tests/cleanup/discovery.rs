use super::*;

#[test]
fn matching_committed_trees_never_confer_a_handoff_or_hide_edits() {
    let w = World::new();
    for (dir, message) in [(&w.tree, "topic"), (&w.main, "integrated")] {
        fs::write(dir.join("tracked"), "equivalent\n").unwrap();
        git(dir, &["commit", "-qam", message]);
    }
    let other = w.base.join("twin");
    git(
        &w.main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            other.to_str().unwrap(),
            "topic",
        ],
    );
    // Advance main so the match requires a historical lookup.
    fs::write(w.main.join("tracked"), "newer\n").unwrap();
    git(&w.main, &["commit", "-qam", "next"]);
    fs::write(w.tree.join("tracked"), "unpublished\n").unwrap();
    w.run(&["projects", "add", "."], &[0]);
    let plan = w.plan();
    let scan = w.run(&["cleanup", "scan", "--idle", "0s"], &[0, 3]);
    let status = w.run(&["cleanup", "status"], &[0, 3]);
    for report in [&plan, &scan, &status] {
        assert_eq!(
            int(report, &["review", "possible_squashes"]),
            2,
            "{report:?}"
        );
        assert_eq!(int(report, &["review", "shared_snapshot_worktrees"]), 2);
        assert_eq!(int(report, &["review", "local_changes"]), 1);
        for row in array(report, "worktrees") {
            assert_eq!(int(row, &["snapshot", "other_worktrees"]), 1);
            assert_ne!(
                text(row, &["snapshot", "matching_main_commit"]),
                text(row, &["head"])
            );
            assert_ne!(text(row, &["verdict"]), "candidate");
        }
    }
    for row in array(&plan, "worktrees") {
        assert_eq!(get(row, &["merged_handoff"]), &false.into());
        assert_eq!(
            get(row, &["evidence", "merged_into_main_checkout"]),
            &false.into()
        );
    }
    assert_eq!(fs::read(w.tree.join("tracked")).unwrap(), b"unpublished\n");
    w.pristine();
}

#[test]
fn a_session_withdraws_previous_advice_without_leaking_its_task() {
    let w = World::new();
    w.run(&["projects", "add", "."], &[0]);
    w.run(&["cleanup", "scan", "--idle", "0s"], &[0, 3]);
    let started = w.run(
        &[
            "agent",
            "start",
            "--task",
            "private ticket",
            w.tree.to_str().unwrap(),
        ],
        &[0],
    );
    let id = text(&started, &["session", "session_id"]);
    let cached = w.run(&["cleanup", "status"], &[3]);
    assert!(array(&cached, "worktrees").is_empty());
    assert_eq!(get(&cached, &["ownership_changed"]), &true.into());
    let scan = w.run(&["cleanup", "scan", "--idle", "0s"], &[0, 3]);
    for report in [cached, scan, w.plan()] {
        assert_eq!(int(&report, &["review", "active_sessions"]), 1);
        let debug = format!("{report:?}");
        assert!(!debug.contains("private ticket") && !debug.contains(id));
    }
    let raw = fs::read_to_string(w.base.join("state/ckpt/cleanup.json")).unwrap();
    assert!(!raw.contains("private ticket") && !raw.contains(id));
    w.run(&["agent", "finish", id], &[0]);
    let stale = w.run(&["cleanup", "status"], &[3]);
    assert!(array(&stale, "worktrees").is_empty());
    assert_eq!(int(&stale, &["review", "active_sessions"]), 0);
    let refreshed = w.run(&["cleanup", "scan"], &[0, 3]);
    assert_eq!(int(&refreshed, &["reused"]), 0);
    w.pristine();
}

#[test]
fn plain_cleanup_has_a_short_read_only_overview_and_plan_keeps_details() {
    let w = World::new();
    let before = snapshot(&w.base);
    let plain = |args: &[&str]| {
        let out = Command::new(BIN)
            .current_dir(&w.main)
            .env("HOME", &*w.base)
            .env("XDG_STATE_HOME", w.base.join("state"))
            .env_remove("CKPT_SUDO_SCAN")
            .args(args)
            .output()
            .unwrap();
        assert!(matches!(out.status.code(), Some(0 | 3)));
        String::from_utf8(out.stdout).unwrap()
    };
    let summary = plain(&["cleanup"]);
    assert!(summary.contains("ckpt cleanup -i") && summary.contains("ckpt cleanup history"));
    assert!(summary.contains("ckpt cleanup plan") && !summary.contains("--yes"));
    assert!(summary.lines().count() < 20);
    assert!(plain(&["cleanup", "plan"]).contains("work 'one'"));
    assert_eq!(before, snapshot(&w.base));
}

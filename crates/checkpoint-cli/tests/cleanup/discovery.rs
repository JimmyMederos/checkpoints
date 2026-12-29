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
        let groups = array(get(report, &["review"]), "shared_snapshots");
        assert_eq!(groups.len(), 1);
        assert_eq!(array(&groups[0], "worktrees").len(), 2);
        assert_eq!(int(&groups[0], &["local_changes"]), 1);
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

#[test]
fn remote_default_is_local_bounded_evidence_even_when_primary_is_on_another_branch() {
    let w = World::new();
    for (path, message) in [(&w.main, "squash"), (&w.tree, "topic")] {
        fs::write(path.join("tracked"), "new work").unwrap();
        git(path, &["commit", "-qam", message]);
    }
    git(
        &w.main,
        &["update-ref", "refs/remotes/origin/trunk", "HEAD"],
    );
    git(
        &w.main,
        &["update-ref", "refs/remotes/origin/topic", "topic"],
    );
    git(&w.main, &["switch", "-qc", "another", "HEAD~"]);
    assert!(get(&w.only(), &["snapshot", "default_branch"]).is_null());
    git(
        &w.main,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    );
    w.run(&["projects", "add", "."], &[0]);
    for doc in [
        w.plan(),
        w.run(&["cleanup", "scan", "--idle", "0s"], &[0, 3]),
        w.run(&["cleanup", "status"], &[0, 3]),
    ] {
        assert_eq!(int(&doc, &["review", "default_branch_matches"]), 1);
        let row = &array(&doc, "worktrees")[0];
        assert_eq!(
            text(row, &["snapshot", "default_branch", "name"]),
            "origin/trunk"
        );
        assert_eq!(
            get(row, &["snapshot", "default_branch", "ancestor_observed"]),
            &false.into()
        );
        assert_eq!(get(row, &["snapshot", "possible_squash"]), &true.into());
        assert_eq!(int(row, &["triage", "rank"]), 1);
        if text(row, &["verdict"]) == "handoff_required" {
            assert_eq!(text(row, &["triage", "group"]), "matched");
        }
    }
    git(
        &w.main,
        &["update-ref", "refs/remotes/origin/trunk", "topic"],
    );
    fs::write(w.tree.join("draft"), "unique").unwrap();
    let row = w.only();
    assert_eq!(
        get(&row, &["snapshot", "default_branch", "ancestor_observed"]),
        &true.into()
    );
    assert_eq!(get(&row, &["merged_handoff"]), &false.into());
    assert_ne!(text(&row, &["triage", "group"]), "matched");
    assert_ne!(text(&row, &["verdict"]), "candidate");
    w.pristine();
}

#[test]
fn attribution_counts_only_untracked_single_link_blocks_and_does_not_change_policy() {
    use std::os::unix::fs::MetadataExt;
    let w = World::new();
    let mut total = 0;
    for path in [
        "package.json",
        "node_modules/x/__pycache__/x.pyc",
        "__pycache__/z.pyc",
        "venv/pyvenv.cfg",
        "pom.xml",
        "target/classes/Test.class",
        "client.csproj",
        "obj/project.assets.json",
        "go.mod",
        "vendor/modules.txt",
        "out/CMakeCache.txt",
        "out/CMakeFiles/a.o",
        "sub/build.gradle.kts",
        "sub/build/classes/test",
        "src/build/classes/real.java",
        "versioned/package.json",
        "versioned/node_modules/tracked.js",
    ] {
        let file = w.tree.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, [1; 4096]).unwrap();
        if path.contains('/')
            && !path.starts_with("versioned/")
            && !path.starts_with("src/")
            && !path.ends_with(".kts")
        {
            total += fs::metadata(&file).unwrap().blocks() * 512;
        }
    }
    git(&w.tree, &["add", "-f", "versioned/node_modules/tracked.js"]);
    fs::hard_link(w.tree.join("tracked"), w.tree.join("node_modules/link")).unwrap();
    w.run(&["projects", "add", "."], &[0]);
    for doc in [
        w.plan(),
        w.run(&["cleanup", "scan"], &[0, 3]),
        w.run(&["cleanup", "status"], &[0, 3]),
    ] {
        let groups = array(get(&doc, &["review"]), "storage");
        assert_eq!(groups.len(), 8, "{groups:?}");
        assert_eq!(
            groups
                .iter()
                .map(|r| int(r, &["allocated_bytes"]) as u64)
                .sum::<u64>(),
            total
        );
        assert_ne!(
            text(&array(&doc, "worktrees")[0], &["triage", "group"]),
            "matched"
        );
    }
    assert_eq!(int(&w.only(), &["evidence", "output_bytes"]), 0);
    w.pristine();
}

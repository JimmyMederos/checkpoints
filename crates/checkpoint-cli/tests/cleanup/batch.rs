use super::*;

fn review(w: &World) -> Value {
    w.run(&["cleanup", "review", "--idle", "0s"], &[0, 3])
}

#[test]
fn local_paths_include_both_drafts_and_ignored_names_without_copying_contents() {
    let w = World::new();
    w.drafts();
    git(&w.tree, &["add", "tracked"]);
    fs::write(w.tree.join("tracked"), "second draft").unwrap();
    fs::write(w.tree.join("a\nb"), "secret example").unwrap();
    let before = snapshot(&w.base);
    let doc = review(&w);
    let row = &array(&doc, "worktrees")[0];
    let changes = get(row, &["local", "paths"]).as_array().unwrap();
    for (kind, path) in [
        ("ignored", ".env"),
        ("staged", "tracked"),
        ("modified", "tracked"),
        ("untracked", "notes"),
        ("untracked", "a\nb"),
    ] {
        assert!(
            changes
                .iter()
                .any(|e| text(e, &["kind"]) == kind && text(e, &["path"]) == path),
            "{doc:?}"
        );
    }
    assert_eq!(int(&doc, &["batch", "count"]), 0);
    assert!(!format!("{doc:?}").contains("secret example"));
    assert_eq!(array(row, "excluded_roots").len(), 1);
    assert_eq!(before, snapshot(&w.base));
}

#[test]
fn shared_commits_never_look_exclusive_and_the_branch_delta_has_paths() {
    let w = World::new();
    fs::write(w.tree.join("tracked"), "change").unwrap();
    git(&w.tree, &["commit", "-qam", "first"]);
    let sibling = w.base.join("another");
    git(
        &w.tree,
        &[
            "worktree",
            "add",
            "--detach",
            sibling.to_str().unwrap(),
            "HEAD",
        ],
    );
    let doc = review(&w);
    for r in array(&doc, "worktrees") {
        assert!(array(r, "exclusive_commits").is_empty());
    }
    fs::write(w.tree.join("more work"), "new").unwrap();
    git(&w.tree, &["add", "more work"]);
    git(&w.tree, &["commit", "-qm", "next"]);
    let doc = review(&w);
    for r in array(&doc, "worktrees") {
        if text(r, &["path"]) == w.tree.to_str().unwrap() {
            assert_eq!(array(r, "exclusive_commits"), &[get(r, &["head"]).clone()]);
            let paths = get(r, &["branch_changes", "paths"]).as_array().unwrap();
            assert_eq!(paths.len(), 2);
            assert!(paths
                .iter()
                .any(|p| text(p, &["path"]) == "more work" && text(p, &["kind"]) == "added"));
        } else {
            assert!(array(r, "exclusive_commits").is_empty());
        }
    }
    git(&w.tree, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(
        &w.tree,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let doc = review(&w);
    for r in array(&doc, "worktrees") {
        assert!(array(r, "exclusive_commits").is_empty());
        assert!(get(r, &["branch_changes", "paths"])
            .as_array()
            .unwrap()
            .is_empty());
    }
    assert_eq!(
        int(&doc, &["batch", "count"]),
        0,
        "remote default is advisory"
    );
}

#[test]
fn bounded_review_is_explicitly_partial_and_never_overrides_handoff() {
    let w = World::new();
    let doc = review(&w);
    let batch = get(&doc, &["batch"]);
    assert_eq!(get(&w.plan(), &["batch"]), batch);
    if int(batch, &["count"]) != 0 {
        assert_eq!(int(batch, &["handoffs"]), 1);
        let id = array(batch, "selections")[0].as_str().unwrap();
        let refused = w.run(&["cleanup", "apply", id, "--idle", "0s", "--yes"], &[1]);
        assert_eq!(text(&refused, &["code"]), "cleanup/handoff-required");
    }
    for i in 0..129 {
        fs::write(w.tree.join(format!("draft {i}")), "one").unwrap();
    }
    let doc = w.run(&["cleanup", "review", "--idle", "0s"], &[3]);
    let local = get(&array(&doc, "worktrees")[0], &["local"]);
    assert_eq!(array(local, "paths").len(), 128);
    assert_eq!(get(local, &["partial"]).as_bool(), Some(true));
    assert_eq!(int(&doc, &["batch", "count"]), 0);
    w.pristine();
}

#[test]
fn review_distinguishes_a_divergent_primary_from_local_default_ancestry() {
    let w = World::new();
    fs::write(w.main.join("tracked"), "main branch work").unwrap();
    git(&w.main, &["commit", "-qam", "elsewhere"]);
    fs::write(w.tree.join("tracked"), "published").unwrap();
    git(&w.tree, &["commit", "-qam", "topic"]);
    git(
        &w.main,
        &["update-ref", "refs/remotes/origin/trunk", "topic"],
    );
    git(
        &w.main,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    );
    let before = snapshot(&w.base);
    let doc = review(&w);
    let project = &array(&doc, "projects")[0];
    assert_eq!(text(project, &["default_branch"]), "origin/trunk");
    for key in ["ahead", "behind"] {
        assert_eq!(int(project, &["primary_vs_default", key]), 1);
    }
    let row = &array(&doc, "worktrees")[0];
    let facts = get(row, &["integration"]);
    assert_eq!(text(facts, &["group"]), "default_ancestor");
    assert_eq!(get(facts, &["primary_ancestor"]), &false.into());
    assert_eq!(get(facts, &["default_ancestor"]), &true.into());
    assert!(get(facts, &["changed_paths_match_tip"]).is_null());
    assert_eq!(
        int(
            &doc,
            &["integration_groups", "default_ancestor", "worktrees"]
        ),
        1
    );
    assert_eq!(int(&doc, &["batch", "count"]), 0);
    let plan = w.only();
    if text(&plan, &["triage", "group"]) == "matched" {
        assert_eq!(
            text(&plan, &["triage", "reason"]),
            "in local default history"
        );
    }
    assert_eq!(before, snapshot(&w.base));
}

#[test]
fn review_distinguishes_a_historical_tree_match_from_later_edits() {
    let w = World::new();
    for (dir, message) in [(&w.main, "squash"), (&w.tree, "topic")] {
        fs::write(dir.join("tracked"), "merged").unwrap();
        git(dir, &["commit", "-qam", message]);
    }
    let squash = git(&w.main, &["rev-parse", "HEAD"]);
    fs::write(w.main.join("tracked"), "changed again").unwrap();
    git(&w.main, &["commit", "-qam", "later"]);
    let doc = review(&w);
    let r = &array(&doc, "worktrees")[0];
    let evidence = get(r, &["integration"]);
    assert_eq!(text(evidence, &["group"]), "matching_snapshot");
    assert_eq!(text(evidence, &["matching_primary_commit"]), squash.trim());
    assert!(get(evidence, &["default_ancestor"]).is_null());
    assert_eq!(get(evidence, &["changed_paths_match_tip"]), &false.into());
    assert!(array(r, "blockers").contains(&"ws/unpushed-commits".into()));
    assert_eq!(int(&doc, &["batch", "count"]), 0);
}

#[test]
fn review_matches_the_entire_squashed_delta_despite_unrelated_changes() {
    let w = World::new();
    fs::write(w.main.join("unrelated"), "separate edit").unwrap();
    git(&w.main, &["add", "."]);
    git(&w.main, &["commit", "-qm", "unrelated"]);
    for dir in [&w.tree, &w.main] {
        fs::remove_file(dir.join("tracked")).unwrap();
        fs::write(dir.join(":(glob)*"), "new file").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-qm", "change"]);
    }
    git(
        &w.main,
        &["update-ref", "refs/remotes/origin/topic", "topic"],
    );
    let doc = review(&w);
    let facts = get(&array(&doc, "worktrees")[0], &["integration"]);
    assert_eq!(text(facts, &["group"]), "matching_paths");
    assert_eq!(get(facts, &["changed_paths_match_tip"]), &true.into());
    assert!(get(facts, &["matching_primary_commit"]).is_null());
    assert_eq!(int(&doc, &["batch", "count"]), 0);

    // The branch deleted a file. A directory at that path is different.
    fs::create_dir(w.main.join("tracked")).unwrap();
    fs::write(w.main.join("tracked/child"), "new work").unwrap();
    git(&w.main, &["add", "."]);
    git(&w.main, &["commit", "-qm", "reused name"]);
    let doc = review(&w);
    let facts = get(&array(&doc, "worktrees")[0], &["integration"]);
    assert_eq!(get(facts, &["changed_paths_match_tip"]), &false.into());
    assert_eq!(int(&doc, &["batch", "count"]), 0);
}

#[test]
fn a_partial_branch_listing_never_becomes_a_path_match() {
    let w = World::new();
    fs::write(w.main.join("unrelated"), "separate edit").unwrap();
    for dir in [&w.tree, &w.main] {
        for n in 0..129 {
            fs::write(dir.join(format!("entry-{n}")), "same").unwrap();
        }
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "many changes"]);
    }
    let doc = w.run(&["cleanup", "review", "--idle", "0s"], &[3]);
    let row = &array(&doc, "worktrees")[0];
    assert_eq!(get(row, &["branch_changes", "partial"]), &true.into());
    assert!(get(row, &["integration", "changed_paths_match_tip"]).is_null());
    assert_eq!(text(row, &["integration", "group"]), "unknown");
    assert_eq!(int(&doc, &["batch", "count"]), 0);
}

#[test]
fn a_reported_merge_is_only_a_hint_and_an_open_pr_takes_priority() {
    let w = World::new();
    fs::write(w.tree.join("tracked"), "my work").unwrap();
    git(&w.tree, &["commit", "-qam", "topic"]);
    let head = git(&w.tree, &["rev-parse", "HEAD"]);
    let path = w.base.join("context.json");
    for (state, group) in [("CLOSED", "reported_merged"), ("OPEN", "open_pr")] {
        fs::write(
            &path,
            format!(
                r#"{{"schema":1,"project":{1:?},"sessions":[],"pull_requests":[
                {{"number":12,"state":"MERGED","headRefName":"topic","headRefOid":"{0}"}},
                {{"number":14,"state":"{state}","headRefName":"topic","headRefOid":"{0}"}},
                {{"number":15,"state":"OPEN","headRefName":"topic","headRefOid":"stale"}}
            ]}}"#,
                head.trim(),
                w.main
            ),
        )
        .unwrap();
        let doc = w.run(
            &[
                "cleanup",
                "review",
                "--idle",
                "0s",
                "--context",
                path.to_str().unwrap(),
            ],
            &[0, 3],
        );
        let row = &array(&doc, "worktrees")[0];
        assert_eq!(text(row, &["integration", "group"]), group);
        assert_eq!(array(row, "pull_requests").len(), 2);
        assert_eq!(int(&doc, &["batch", "count"]), 0);
    }
}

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

//! Git's index can hold a third version, in neither HEAD nor the rescue.
use super::*;

fn stage_draft(tree: &Path, working: &str) -> String {
    write(tree, "src/main.rs", "staged draft\n");
    git(tree, &["add", "src/main.rs"]);
    let oid = git(tree, &["rev-parse", ":src/main.rs"]);
    write(tree, "src/main.rs", working);
    oid
}

fn assert_draft(w: &World, tree: &Path, oid: &str, working: &str) {
    assert!(w.admin.as_ref().unwrap().join("index").is_file());
    assert_eq!(git(tree, &["symbolic-ref", "HEAD"]), "refs/heads/feature\n");
    assert_eq!(git(tree, &["rev-parse", ":src/main.rs"]), oid);
    assert_eq!(git(tree, &["show", ":src/main.rs"]), "staged draft\n");
    assert_eq!(
        fs::read_to_string(tree.join("src/main.rs")).unwrap(),
        working
    );
}

#[test]
fn a_released_worktree_keeps_both_drafts_even_when_the_working_file_matches_head() {
    if !git_available() {
        return;
    }
    let w = git_world("staged-release");
    let base = git(&w.tree, &["show", "HEAD:src/main.rs"]);
    for working in ["later draft\n", &base] {
        let oid = stage_draft(&w.tree, working);
        assert_eq!(w.sb.ckpt(&["ws", "release", w.name]).code, 0);
        for args in [&["--dry-run"][..], &["--yes"], &["--yes", "--keep-branch"]] {
            let mut cmd = vec!["ws", "reclaim", w.name, "--json"];
            cmd.extend_from_slice(args);
            let out = w.sb.ckpt(&cmd);
            assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
            assert!(out.stdout.contains("ws/reclaim-staged"), "{}", out.stdout);
            assert_draft(&w, &w.tree, &oid, working);
        }
        let out = w.sb.ckpt(&[
            "ws",
            "reclaim",
            "--stale",
            "--dry-run",
            "--released-only",
            "--idle",
            "0s",
            "--json",
        ]);
        assert!(matches!(out.code, 0 | 3), "{}{}", out.stdout, out.stderr);
        let doc = json(&out);
        let rows = get(&doc, &["workspaces"]).as_array().unwrap();
        assert_eq!(rows.len(), 1);
        let reasons = get(&rows[0], &["reasons"]).as_array().unwrap();
        assert!(
            reasons
                .iter()
                .any(|r| text(r, &["code"]) == "ws/reclaim-staged"),
            "{}",
            out.stdout
        );
        assert_draft(&w, &w.tree, &oid, working);
        assert!(!facts(&w).head_exists && !w.sb.ws_dir().join(".ckpt-trash").exists());
    }
}

#[test]
fn a_standalone_index_is_protected_even_before_the_first_commit() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("staged-unborn");
    let tree = sb.tree("alpha");
    git(&tree, &["init", "-q", "-b", "main"]);
    write(&tree, ".gitignore", "target/\n");
    sb.adopt(&tree);
    let clean = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run"]);
    assert_eq!(clean.code, 0, "{}{}", clean.stdout, clean.stderr);
    let oid = stage_draft(&tree, "later draft\n");
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--keep-branch"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("ws/reclaim-staged"), "{}", out.stderr);
    assert_eq!(git(&tree, &["rev-parse", ":src/main.rs"]), oid);
}

#[test]
fn a_busy_or_unreadable_index_is_not_a_clean_index() {
    if !git_available() {
        return;
    }
    let w = git_world("staged-busy");
    let admin = w.admin.as_ref().unwrap();
    for name in ["index.lock", "index"] {
        write(admin, name, "incomplete");
        let out = w.sb.ckpt(&reclaim_args(&w));
        assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
        assert!(out.stdout.contains("ws/vcs-unknown"), "{}", out.stdout);
        assert!(w.tree.exists() && admin.join(name).is_file());
        fs::remove_file(admin.join(name)).unwrap();
    }
}

#[test]
fn a_draft_staged_in_the_trash_stops_a_resume_before_it_removes_files() {
    if !git_available() {
        return;
    }
    for seam in [
        "ws-reclaim:trash-verified-rescue-unstamped",
        "ws-reclaim:deleting-recorded-nothing-deleted",
        "ws-reclaim:delete-started-rescue-unstamped",
    ] {
        let w = git_world("staged-resume");
        crash(&w, seam, &reclaim_args(&w));
        let trash = facts(&w).trash_tree.unwrap();
        let oid = stage_draft(&trash, "later draft\n");
        let out = w.sb.ckpt(&reclaim_args(&w));
        assert_eq!(out.code, 1, "{seam}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stdout.contains("ws/reclaim-staged"),
            "{seam}: {}",
            out.stdout
        );
        let tree = facts(&w).trash_tree.unwrap_or_else(|| w.tree.clone());
        assert_draft(&w, &tree, &oid, "later draft\n");
        assert!(tree.join("notes/todo.md").exists());
    }
}

#[test]
fn a_draft_staged_after_the_tree_went_keeps_the_registration() {
    if !git_available() {
        return;
    }
    let w = git_world("staged-admin");
    let admin = w.admin.as_ref().unwrap();
    let oid = git(&w.tree, &["hash-object", "-w", "src/main.rs"]);
    crash(
        &w,
        "ws-reclaim:tree-gone-record-unfinished",
        &reclaim_args(&w),
    );
    git(
        admin,
        &[
            "--git-dir=.",
            "update-index",
            "--cacheinfo",
            "100644",
            oid.trim(),
            "src/main.rs",
        ],
    );
    let out = w.sb.ckpt(&reclaim_args(&w));
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("ws/reclaim-staged"), "{}", out.stdout);
    assert_eq!(facts(&w).state, "reclaiming");
    assert_eq!(
        git(admin, &["--git-dir=.", "rev-parse", ":src/main.rs"]),
        oid
    );
}

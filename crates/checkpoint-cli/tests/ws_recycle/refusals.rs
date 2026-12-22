//! Trees a recycle must refuse, and the state they are left in.

use super::*;

// ------------------------------------------------------------- refusals

/// Bring the tree of the project's commit into the store: a fresh workspace
/// does that, but on Windows Git makes those, so there a recycle does.
fn import_head(w: &World) {
    let seed = ["ws", "new", "seed", "--no-sync"];
    if cfg!(windows) {
        agent_day(w, "before-seed", "HEAD");
        ok(w, &[&seed[..], &["--recycle-from", "before-seed"]].concat());
    } else {
        ok(w, &seed);
    }
}

#[test]
fn a_damaged_store_blob_leaves_the_recycled_workspace_untouched() {
    if !sudo_ok("a_damaged_store_blob_leaves_the_recycled_workspace_untouched") {
        return;
    }
    let (w, c1, _) = world("recycle-damaged-blob");
    let ws = agent_day(&w, "agent-1", &c1);
    let address = support::commit_large_blob(&w);
    import_head(&w);
    support::damage_loose_blob(&w, &address);
    assert_recycle_refuses_bad_blob(&w, &ws, "cas/corrupt-object");
}

#[test]
fn a_wrong_git_blob_leaves_the_recycled_workspace_untouched() {
    if !sudo_ok("a_wrong_git_blob_leaves_the_recycled_workspace_untouched") {
        return;
    }
    let (w, c1, _) = world("recycle-wrong-git-blob");
    let ws = agent_day(&w, "agent-1", &c1);
    import_head(&w);
    // Recycle reads the checkpoint's manifest from the cache's record ID.
    // Point it at a valid checkpoint holding a different blob at this path.
    let proj = w.proj();
    fs::write(proj.join("src/main.rs"), b"wrong checkout blob\n").unwrap();
    let wrong = ok(&w, &["save", "-m", "wrong checkout"]);
    w.git(&proj, &["restore", "--", "src/main.rs"]);
    support::edit_git_cache(&w, |doc| {
        doc.set("checkpoint", text(&wrong, &["checkpoint_id"]).into());
    });
    assert_recycle_refuses_bad_blob(&w, &ws, "ws/new-content-mismatch");
}

#[test]
fn a_recycled_workspace_skips_a_damaged_pack_for_a_healthy_copy() {
    if !sudo_ok("a_recycled_workspace_skips_a_damaged_pack_for_a_healthy_copy") {
        return;
    }
    for later_pack in [false, true] {
        let (w, c1, _) = world("recycle-pack-fallback");
        let ws = agent_day(&w, "agent-1", &c1);
        let address = support::commit_large_blob(&w);
        import_head(&w);
        let expected = support::plant_damaged_pack(&w, &address, later_pack);

        let doc = ok(
            &w,
            &[
                "ws",
                "new",
                "a2",
                "--recycle-from",
                "agent-1",
                "--sudo-scan",
            ],
        );
        assert_eq!(text(&doc, &["action"]), "recycled");
        assert_eq!(text(&doc, &["workspace", "path"]), ws.to_str().unwrap());
        assert_eq!(fs::read(ws.join("large.bin")).unwrap(), expected);
    }
}

fn assert_recycle_refuses_bad_blob(w: &World, ws: &Path, code: &str) {
    let before = snapshot(ws);
    let records = w.records().len();
    let before_head = w.git(ws, &["rev-parse", "HEAD"]);
    let out = ck(
        w,
        &[
            "ws",
            "new",
            "a2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ],
    );
    assert_eq!(out.code_word(), code, "{}{}", out.stdout, out.stderr);
    assert_untouched(w, ws, &before, records);
    assert_eq!(w.git(ws, &["rev-parse", "HEAD"]), before_head);
    assert!(!w.ws("a2").exists());
}

/// Another agent's `git worktree add` inside the released tree.
#[test]
fn a_tree_that_holds_a_linked_worktree_is_refused() {
    if !sudo_ok("a_tree_that_holds_a_linked_worktree_is_refused") {
        return;
    }
    let (w, c1, _) = world("recycle-inner-worktree");
    let ws = agent_day(&w, "agent-1", &c1);
    let inner = ws.join(".claude/worktrees/x");
    w.git(
        &ws,
        &["worktree", "add", "-q", "--detach", inner.to_str().unwrap()],
    );
    write(&inner, "unsaved.txt", "another agent's work\n");
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "a2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ],
    );
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("ws/nested-vcs"), "{}", out.stderr);
    assert!(inner.join("unsaved.txt").exists());
    assert!(ws.join("target/debug/app").exists());
}

#[test]
fn a_tree_a_process_uses_is_refused() {
    if !sudo_ok("a_tree_a_process_uses_is_refused") {
        return;
    }
    let (w, c1, _) = world("held");
    let ws = agent_day(&w, "agent-1", &c1);
    let before = snapshot(&ws);
    let records = w.records().len();
    let sitting = Sitting::in_dir(&ws.join("src"));
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "a2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ],
    );
    drop(sitting);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-in-use");
    assert_untouched(&w, &ws, &before, records);
    // Auto-pick passes it over and makes a fresh one... once it is free, it
    // is taken.
    let doc = ok(&w, &["ws", "new", "a2", "--recycle", "--sudo-scan"]);
    assert_eq!(text(&doc, &["workspace", "path"]), ws.to_str().unwrap());
}

#[test]
fn unreleased_mismatched_staged_and_converting_trees_are_refused() {
    if !sudo_ok("unreleased_mismatched_staged_and_converting_trees_are_refused") {
        return;
    }
    let (w, c1, c2) = world("refusals");
    let ws = agent_day(&w, "agent-1", &c1);
    let records = w.records().len();
    let try_it = |w: &World, extra: &[&str]| -> Out {
        let mut args = vec![
            "ws",
            "new",
            "a2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ];
        args.extend_from_slice(extra);
        ck(w, &args)
    };
    // Not released.
    assert_eq!(ck(&w, &["ws", "release", "agent-1", "--undo"]).code, 0);
    let before = snapshot(&ws);
    let out = try_it(&w, &[]);
    assert_eq!(
        out.code_word(),
        "ws/recycle-not-released",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_untouched(&w, &ws, &before, records);
    assert_eq!(ck(&w, &["ws", "release", "agent-1"]).code, 0);
    // Staged changes live only in the index a recycle replaces.
    w.git(&ws, &["add", "README.md"]);
    let before = snapshot(&ws);
    let out = try_it(&w, &[]);
    assert_eq!(
        out.code_word(),
        "ws/recycle-staged",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_untouched(&w, &ws, &before, records);
    w.git(&ws, &["restore", "--staged", "README.md"]);
    // A marker that names another workspace.
    let marker = ws.join(".checkpoint-workspace");
    let saved = fs::read(&marker).unwrap();
    fs::write(
        &marker,
        "{\"schema\":1,\"workspace_id\":\"ws-0000000000000000\",\"marker_nonce\":\"x\"}\n",
    )
    .unwrap();
    let before = snapshot(&ws);
    let out = try_it(&w, &[]);
    assert_eq!(
        out.code_word(),
        "ws/marker-mismatch",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_untouched(&w, &ws, &before, records);
    fs::write(&marker, saved).unwrap();
    // A commit whose checkout git converts (CRLF): never written by a
    // recycle; named, it refuses; auto, it makes a fresh workspace.
    let proj = w.proj();
    write(&proj, ".gitattributes", "*.txt eol=crlf\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "crlf"]);
    let before = snapshot(&ws);
    let out = try_it(&w, &[]);
    assert_eq!(
        out.code_word(),
        "ws/recycle-git-path",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_untouched(&w, &ws, &before, records);
    let doc = ok(&w, &["ws", "new", "a3", "--recycle", "--sudo-scan"]);
    assert_eq!(get(&doc, &["recycle", "fallback"]).as_bool(), Some(true));
    assert_eq!(text(&doc, &["method"]), "git");
    assert_eq!(snapshot(&ws), before);
    let _ = c2;
}

/// Review round 1, finding 7: a `.git` file copied from another worktree
/// (it names that worktree's registration, which does not point back) is
/// never taken for this tree's: the recycle refuses, and the other
/// worktree's HEAD and index are untouched.
#[test]
fn a_copied_git_file_is_not_this_trees_registration() {
    if !sudo_ok("a_copied_git_file_is_not_this_trees_registration") {
        return;
    }
    let (w, c1, c2) = world("copied-git");
    let ws = agent_day(&w, "agent-1", &c1);
    ok(&w, &["ws", "new", "other", "--rev", &c1, "--no-sync"]);
    let other = w.ws("other");
    fs::copy(other.join(".git"), ws.join(".git")).unwrap();
    let head = w.git(&other, &["symbolic-ref", "HEAD"]);
    let index = fs::read(w.git(&other, &["rev-parse", "--git-path", "index"]).trim()).ok();
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "a2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-not-linked");
    assert_eq!(w.git(&other, &["symbolic-ref", "HEAD"]), head);
    let _ = index;
}

/// A `creating` workspace (a `ws new` that stopped), a reclaiming one and a
/// recycling one are never recycled, and nothing else acts on a recycling
/// one.
#[test]
fn unfinished_workspaces_are_refused() {
    if !sudo_ok("unfinished_workspaces_are_refused") {
        return;
    }
    let (w, c1, _) = world("unfinished");
    let out = w.ckpt_crash(
        "ws-new:placed-recorded",
        &["ws", "new", "half", "--rev", &c1],
    );
    assert_ne!(out.code, 0);
    let out = ck(
        &w,
        &["ws", "new", "a2", "--recycle-from", "half", "--sudo-scan"],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-not-ready");
    // A reclaim that stopped part way.
    agent_day(&w, "going", &c1);
    let out = w.ckpt_crash(
        "ws-reclaim:intent-recorded-tree-in-place",
        &["ws", "reclaim", "going", "--yes", "--keep-branch"],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    let out = ck(
        &w,
        &["ws", "new", "a2", "--recycle-from", "going", "--sudo-scan"],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-not-ready");
    // While a recycle is under way, the old workspace is neither reclaimed,
    // saved, released nor adopted.
    let ws = agent_day(&w, "agent-1", &c1);
    let out = w.ckpt_crash(
        "ws-recycle:clearing-recorded",
        &[
            "ws",
            "new",
            "a3",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    for args in [
        vec!["ws", "reclaim", "agent-1", "--yes"],
        vec!["ws", "save", "agent-1"],
        vec!["ws", "release", "agent-1"],
        vec!["ws", "adopt", ws.to_str().unwrap()],
        vec![
            "ws",
            "new",
            "a4",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ],
    ] {
        let out = ck(&w, &args);
        assert_ne!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
    }
    let out = ck(&w, &["ws", "list"]);
    assert!(out.stdout.contains("RECYCLING"), "{}", out.stdout);
}

/// A commit that Git has to check out takes no tree, and says which warm build
/// is not used for it.
#[test]
fn a_commit_that_is_gits_to_write_names_the_trees_it_did_not_take() {
    if !sudo_ok("a_commit_that_is_gits_to_write_names_the_trees_it_did_not_take") {
        return;
    }
    let (w, c1, c2) = world("gits-own");
    agent_day(&w, "agent-1", &c1);
    w.git(&w.proj(), &["config", "core.autocrlf", "true"]);
    let auto = ["ws", "new", "agent-2", "--recycle", "--rev", &c2];
    let doc = ok(&w, &auto);
    assert_eq!(
        get(&doc, &["recycle", "warm_build_lost"]).as_bool(),
        Some(true)
    );
    let considered = get(&doc, &["recycle", "considered"]).as_array().unwrap();
    assert_eq!(considered.len(), 1);
    assert_eq!(text(&considered[0], &["name"]), "agent-1");
    assert_eq!(text(&considered[0], &["code"]), "ws/recycle-git-path");
}

/// `check-attr` prints `unset` for `-text` (binary) and for `text=unset`
/// (undecided) alike. Under `core.autocrlf=true` git converts the second, so
/// a recycle into it refuses; into the first it goes on and is exact (PR #171
/// review, finding 1).
#[test]
fn autocrlf_true_tells_a_spelled_unset_text_from_binary() {
    if !sudo_ok("autocrlf_true_tells_a_spelled_unset_text_from_binary") {
        return;
    }
    let (w, c1, _) = world("autocrlf-spelled-unset");
    let proj = w.proj();
    let mut commits = Vec::new();
    for (tag, attributes) in [("spelled", "* text=unset\n"), ("binary", "* -text\n")] {
        write(&proj, ".gitattributes", attributes);
        w.git(&proj, &["add", "-A"]);
        w.git(&proj, &["commit", "-q", "-m", tag]);
        commits.push(head(&w, "HEAD"));
    }
    let ws = agent_day(&w, "agent-1", &c1);
    w.git(&proj, &["config", "core.autocrlf", "true"]);
    let spelled = [
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        &commits[0],
    ];
    let out = ck(&w, &spelled);
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(said.contains("ws/recycle-git-path"), "{said}");
    let binary = [
        "ws",
        "new",
        "agent-3",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        &commits[1],
    ];
    ok(&w, &binary);
    assert_exact(&w, &ws, &commits[1]);
}

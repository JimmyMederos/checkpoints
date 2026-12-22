//! A recycled workspace starts with the per-worktree Git state a fresh one
//! has, not the previous agent's (HAZARDS H205): `config.worktree`,
//! `refs/worktree/*`, sparse-checkout patterns, a squash message. What only a
//! per-worktree ref names is never dropped: the tree is refused.

use super::*;

/// The Git directory of the worktree at `ws`.
fn admin(w: &World, ws: &Path) -> PathBuf {
    PathBuf::from(w.git(ws, &["rev-parse", "--absolute-git-dir"]).trim())
}

fn config(w: &World, ws: &Path, key: &str) -> String {
    w.git_out(ws, &["config", "--get", key])
        .stdout
        .trim()
        .to_string()
}

fn worktree_refs(w: &World, ws: &Path) -> String {
    w.git(
        ws,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/worktree",
            "refs/bisect",
            "refs/rewritten",
        ],
    )
}

/// `agent-1` leaves an identity, a hook and refs of its worktree; the project
/// has a per-worktree setting of its own, which every new worktree copies.
fn leave_state(w: &World, ws: &Path) {
    let proj = w.proj();
    w.git(&proj, &["config", "extensions.worktreeConfig", "true"]);
    w.git(&proj, &["config", "--worktree", "ckpt.kept", "project"]);
    let hooks = w.base.join("agent-1-hooks");
    write(&hooks, "commit-msg", "#!/bin/sh\necho agent-1 >> \"$1\"\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(hooks.join("commit-msg"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    for (key, value) in [
        ("user.email", "agent-1@example.com"),
        ("core.hooksPath", hooks.to_str().unwrap()),
        ("ckpt.kept", "agent-1"),
    ] {
        w.git(ws, &["config", "--worktree", key, value]);
    }
    w.git(ws, &["update-ref", "refs/worktree/mine", "HEAD"]);
    w.git(ws, &["update-ref", "refs/bisect/good-old", "HEAD"]);
    // A symbolic one: dropping it must not drop the branch it names.
    let main = "refs/heads/main";
    w.git(ws, &["symbolic-ref", "refs/worktree/alias", main]);
    let admin = admin(w, ws);
    write(&admin, "info/sparse-checkout", "/keep/\n");
    write(&admin, "SQUASH_MSG", "agent-1's message\n");
}

#[test]
fn a_recycled_workspace_has_a_fresh_ones_worktree_state() {
    if !sudo_ok("a_recycled_workspace_has_a_fresh_ones_worktree_state") {
        return;
    }
    let (w, c1, c2) = world("clean-start");
    let ws = agent_day(&w, "agent-1", &c1);
    leave_state(&w, &ws);
    let branch = w.git(&w.proj(), &["rev-parse", "main", "agent-1"]);
    let args = ["ws", "new", "agent-2", "--recycle-from", "agent-1"];
    let doc = ok(&w, &[&args[..], &["--sudo-scan", "--rev", &c2]].concat());
    assert_eq!(text(&doc, &["action"]), "recycled");
    ok(&w, &["ws", "new", "agent-3", "--fresh", "--rev", &c2]);
    let fresh = w.ws("agent-3");
    let settings = |ws: &Path| fs::read_to_string(admin(&w, ws).join("config.worktree")).unwrap();
    assert_eq!(settings(&ws), settings(&fresh));
    assert_eq!(config(&w, &ws, "ckpt.kept"), "project");
    assert_eq!(config(&w, &ws, "user.email"), "");
    assert_eq!(config(&w, &ws, "core.hooksPath"), "");
    assert_eq!(worktree_refs(&w, &ws), "");
    for gone in ["info/sparse-checkout", "SQUASH_MSG"] {
        assert!(!admin(&w, &ws).join(gone).exists(), "{gone}");
    }
    assert_eq!(
        w.git(&w.proj(), &["rev-parse", "main", "agent-1"]),
        branch,
        "a branch moved"
    );
    assert_exact(&w, &ws, &c2);
    // The next agent's commit is its own.
    w.git(&ws, &["commit", "-q", "--allow-empty", "-m", "by agent-2"]);
    let last = w.git(&ws, &["log", "-1", "--format=%B"]);
    assert_eq!(last.trim(), "by agent-2");
}

/// Without `extensions.worktreeConfig` a fresh worktree has no
/// `config.worktree`; one the previous agent left would come into force as
/// soon as somebody turned the extension on.
#[test]
fn a_config_worktree_git_does_not_read_now_goes_too() {
    if !sudo_ok("a_config_worktree_git_does_not_read_now_goes_too") {
        return;
    }
    let (w, c1, c2) = world("clean-start-off");
    let ws = agent_day(&w, "agent-1", &c1);
    leave_state(&w, &ws);
    let proj = w.proj();
    w.git(&proj, &["config", "extensions.worktreeConfig", "false"]);
    let args = ["ws", "new", "agent-2", "--recycle-from", "agent-1"];
    ok(&w, &[&args[..], &["--sudo-scan", "--rev", &c2]].concat());
    assert!(!admin(&w, &ws).join("config.worktree").exists());
}

/// The excludes file that decides whether carried output is ignored is the one
/// the new workspace will have, not one the previous agent set for itself.
#[test]
fn the_previous_agents_excludes_file_does_not_count() {
    if !sudo_ok("the_previous_agents_excludes_file_does_not_count") {
        return;
    }
    let (w, c1, _) = world("clean-start-excludes");
    let proj = w.proj();
    write(&proj, ".gitignore", "node_modules/\n.env\n*.local\n");
    w.git(&proj, &["commit", "-q", "-a", "-m", "c3"]);
    let c3 = head(&w, "HEAD");
    let ws = agent_day(&w, "agent-1", &c1);
    w.git(&proj, &["config", "extensions.worktreeConfig", "true"]);
    let excludes = w.base.join("agent-1-excludes");
    fs::write(&excludes, "target/\n").unwrap();
    let own = excludes.to_str().unwrap();
    w.git(&ws, &["config", "--worktree", "core.excludesFile", own]);
    let before = snapshot(&ws);
    let args = ["ws", "new", "agent-2", "--recycle-from", "agent-1"];
    let out = ck(&w, &[&args[..], &["--sudo-scan", "--rev", &c3]].concat());
    assert_eq!(
        out.code_word(),
        "ws/recycle-root-not-ignored",
        "{}",
        out.stderr
    );
    assert_untouched(&w, &ws, &before, 1);
}

/// A commit, and a blob, that only a per-worktree ref names: refused with
/// everything kept, at plan time and in the last look, and taken once a
/// branch holds it.
#[test]
fn what_only_a_worktree_ref_names_refuses() {
    if !sudo_ok("what_only_a_worktree_ref_names_refuses") {
        return;
    }
    let (w, c1, c2) = world("clean-start-held");
    let ws = agent_day(&w, "agent-1", &c1);
    let tree = "HEAD^{tree}";
    let commit = w.git(&ws, &["commit-tree", tree, "-p", "HEAD", "-m", "kept"]);
    let commit = commit.trim();
    let blob = w.git(&ws, &["hash-object", "-w", ".env"]);
    let args = ["ws", "new", "agent-2", "--recycle-from", "agent-1"];
    let args = [&args[..], &["--sudo-scan", "--rev", &c2]].concat();
    for named in [commit, blob.trim()] {
        w.git(&ws, &["update-ref", "refs/worktree/only", named]);
        let before = snapshot(&ws);
        let out = ck(&w, &args);
        assert_eq!(out.code_word(), "ws/worktree-ref-commits", "{}", out.stderr);
        assert!(out.stderr.contains("refs/worktree/only"), "{}", out.stderr);
        assert_untouched(&w, &ws, &before, 1);
        assert_eq!(
            w.git(&ws, &["rev-parse", "refs/worktree/only"]).trim(),
            named
        );
    }
    w.git(&ws, &["update-ref", "-d", "refs/worktree/only"]);
    // Made after the plan looked: undone, as every refusal of the last look.
    let before = snapshot(&ws);
    let out = paused_recycle(&w, &c2, || {
        w.git(&ws, &["update-ref", "refs/worktree/only", commit]);
    });
    assert_eq!(out.code_word(), "ws/worktree-ref-commits", "{}", out.stderr);
    assert_untouched(&w, &ws, &before, 1);
    w.git(&ws, &["branch", "kept", "refs/worktree/only"]);
    ok(&w, &args);
    assert_eq!(worktree_refs(&w, &ws), "");
    assert_eq!(w.git(&w.proj(), &["rev-parse", "kept"]).trim(), commit);
}

/// A cherry-pick of several commits that was reset, not aborted: Git still has
/// it in progress, and the next agent's `--continue` would go on with it.
#[test]
fn a_sequence_in_progress_refuses() {
    if !sudo_ok("a_sequence_in_progress_refuses") {
        return;
    }
    let (w, c1, c2) = world("clean-start-sequence");
    let ws = agent_day(&w, "agent-1", &c1);
    write(&admin(&w, &ws), "sequencer/todo", "pick 0123456 later\n");
    let before = snapshot(&ws);
    let args = ["ws", "new", "agent-2", "--recycle-from", "agent-1"];
    let out = ck(&w, &[&args[..], &["--sudo-scan", "--rev", &c2]].concat());
    assert_eq!(out.code_word(), "ws/vcs-in-progress", "{}", out.stderr);
    assert_untouched(&w, &ws, &before, 1);
}

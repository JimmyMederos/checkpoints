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

/// HAZARDS H213: the id of `ckpt protect` says which workspace a worktree is,
/// and a recycled tree is another one's.
#[cfg(target_os = "linux")]
#[test]
fn a_recycled_workspace_does_not_go_on_with_the_old_ones_id() {
    if !sudo_ok("a_recycled_workspace_does_not_go_on_with_the_old_ones_id") {
        return;
    }
    let (w, c1, c2) = world("clean-start-id");
    let ws = agent_day(&w, "agent-1", &c1);
    ok(&w, &["ws", "release", "agent-1", "--undo"]);
    let id_file = admin(&w, &ws).join("ckpt-id");
    let id = || fs::read_to_string(&id_file).unwrap();
    ok(&w, &["protect", "--run"]);
    let old = id();
    ok(&w, &["ws", "release", "agent-1"]);
    let args = ["ws", "new", "agent-2", "--recycle-from", "agent-1"];
    let doc = ok(&w, &[&args[..], &["--sudo-scan", "--rev", &c2]].concat());
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert!(!id_file.exists());
    let run = ok(&w, &["protect", "--run"]);
    assert_ne!(id(), old);
    let new = text(&doc, &["workspace", "workspace_id"]);
    assert!(id().starts_with(new), "{}", id());
    assert_eq!(get(&run, &["registered"]).as_int(), Some(0));
    assert_exact(&w, &ws, &c2);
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

/// `agent-2` from `agent-1`'s tree at `rev`, with `more` flags.
fn recycle(w: &World, rev: &str, more: &[&str]) -> Out {
    let args = ["ws", "new", "agent-2", "--recycle-from", "agent-1"];
    let args = [&args[..], &["--sudo-scan", "--rev", rev], more].concat();
    ck(w, &args)
}

/// What a new worktree has nothing like, and what is not known to be safe to
/// drop, keeps the tree from being recycled: it is named, and nothing changes.
#[test]
fn an_entry_a_new_worktree_does_not_have_refuses() {
    if !sudo_ok("an_entry_a_new_worktree_does_not_have_refuses") {
        return;
    }
    let (w, c1, c2) = world("clean-start-entries");
    let ws = agent_day(&w, "agent-1", &c1);
    let admin = admin(&w, &ws);
    let entry = "ws/recycle-git-entry";
    for (path, code) in [
        // A cherry-pick of several commits that was reset, not aborted.
        ("sequencer/todo", entry),
        ("MERGE_AUTOSTASH", entry),
        ("BISECT_START", entry),
        ("info/something", entry),
        ("a-tool-of-theirs/state", entry),
        // A ref's older values: they may alone name commits.
        ("logs/refs/worktree/mine", entry),
        ("refs/heads/odd", entry),
        ("refs/worktree/garbled", entry),
        ("config.worktree.lock", "ws/recycle-git-locked"),
        ("refs/worktree/mine.lock", "ws/recycle-git-locked"),
    ] {
        write(&admin, path, "left\n");
        let before = snapshot(&ws);
        let git = snapshot(&admin);
        let out = recycle(&w, &c2, &[]);
        assert_eq!(
            out.code_word(),
            code,
            "{path}: {}{}",
            out.stdout,
            out.stderr
        );
        let named = path.split('/').next().unwrap();
        assert!(out.stderr.contains(named), "{path}: {}", out.stderr);
        assert_untouched(&w, &ws, &before, 1);
        assert_eq!(snapshot(&admin), git, "{path}");
        fs::remove_file(admin.join(path)).unwrap();
        let folder = Path::new(path).parent().unwrap();
        if named != "refs" && named != "logs" && !folder.as_os_str().is_empty() {
            fs::remove_dir(admin.join(folder)).unwrap();
        }
    }
    let out = recycle(&w, &c2, &[]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    // Nothing is left but what a new worktree has, and HEAD's reflog.
    let left: Vec<String> = snapshot(&admin)
        .into_iter()
        .filter(|(_, entry)| !matches!(entry, Entry::Dir(_)))
        .map(|(path, _)| path)
        .collect();
    assert_eq!(left, ["HEAD", "commondir", "gitdir", "index", "logs/HEAD"]);
    assert_exact(&w, &ws, &c2);
}

/// A submodule's repository outlives `git submodule deinit`: its hooks would
/// run for the next agent, and it can hold commits nothing else does.
#[test]
fn a_submodules_repository_is_never_deleted_or_passed_on() {
    if !sudo_ok("a_submodules_repository_is_never_deleted_or_passed_on") {
        return;
    }
    let (w, c1, c2) = world("clean-start-submodule");
    let ws = agent_day(&w, "agent-1", &c1);
    let module = w.base.join("module");
    fs::create_dir(&module).unwrap();
    w.git(&module, &["init", "-q", "-b", "main"]);
    w.git(&module, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
    let from = module.to_str().unwrap();
    let allow = ["-c", "protocol.file.allow=always"];
    let add = ["submodule", "--quiet", "add", from, "sub"];
    w.git(&ws, &[&allow[..], &add].concat());
    let sub = ws.join("sub");
    w.git(&sub, &["commit", "-q", "--allow-empty", "-m", "unpushed"]);
    let unpushed = w.git(&sub, &["rev-parse", "HEAD"]);
    w.git(&ws, &["submodule", "--quiet", "deinit", "-f", "sub"]);
    w.git(&ws, &["rm", "-q", "-r", "--cached", "sub", ".gitmodules"]);
    fs::remove_file(ws.join(".gitmodules")).unwrap();
    let _ = fs::remove_dir(&sub);
    let repository = admin(&w, &ws).join("modules/sub");
    assert!(repository.is_dir());

    let before = snapshot(&ws);
    let out = recycle(&w, &c2, &[]);
    assert_eq!(
        out.code_word(),
        "ws/recycle-git-entry",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(out.stderr.contains("modules"), "{}", out.stderr);
    assert_untouched(&w, &ws, &before, 1);
    // The automatic route makes a fresh workspace, and says why.
    super::auto_route::warm(&ws);
    let args = ["ws", "new", "agent-2", "--rev", &c2, "--sudo-scan"];
    let doc = ok(&w, &args);
    assert_eq!(
        text(super::auto_route::route(&doc), &["taken"]),
        "fresh",
        "{doc:?}"
    );
    let row = &super::auto_route::considered(&doc)[0];
    assert_eq!(text(row, &["code"]), "ws/recycle-git-entry");
    assert_ne!(w.ws("agent-2"), ws);
    // So does `--recycle` that names no tree; without that it refuses.
    let args = ["ws", "new", "agent-3", "--recycle", "--rev", &c2];
    let args = [&args[..], &["--sudo-scan"]].concat();
    let out = ck(&w, &[&args[..], &["--no-fallback"]].concat());
    assert_eq!(out.code_word(), "ws/recycle-none", "{}", out.stderr);
    assert!(out.stderr.contains("modules"), "{}", out.stderr);
    let out = ck(&w, &args);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("modules"), "{}", out.stdout);
    let tip = w.git(&repository, &["rev-parse", "HEAD"]);
    assert_eq!(tip, unpushed, "the submodule's commit");
}

/// A real sparse checkout: the setting goes with `config.worktree`, so the
/// tree is judged and written by the next agent's settings.
#[test]
fn a_sparse_checkout_is_recycled_whole() {
    if !sudo_ok("a_sparse_checkout_is_recycled_whole") {
        return;
    }
    for (tag, more) in [("cone", &[][..]), ("index", &["--sparse-index"][..])] {
        let (w, c1, c2) = world(&format!("clean-start-sparse-{tag}"));
        let ws = agent_day(&w, "agent-1", &c1);
        let set = [&["sparse-checkout", "set"][..], more, &["keep"]].concat();
        w.git(&ws, &set);
        assert!(!ws.join("src").exists(), "it is sparse");
        let out = recycle(&w, &c2, &[]);
        assert_eq!(out.code, 0, "{tag}: {}{}", out.stdout, out.stderr);
        assert_eq!(config(&w, &ws, "core.sparseCheckout"), "", "{tag}");
        assert_exact(&w, &ws, &c2);
        let flags = w.git(&ws, &["ls-files", "-v"]);
        assert!(flags.lines().all(|l| l.starts_with("H ")), "{tag}: {flags}");
    }
}

/// `core.symlinks=false` in the previous agent's own settings: a link of the
/// commit was a plain file in its tree, and is a link in the next one's.
#[cfg(unix)]
#[test]
fn a_file_written_under_the_old_settings_is_judged_by_its_content() {
    if !sudo_ok("a_file_written_under_the_old_settings_is_judged_by_its_content") {
        return;
    }
    let (w, c1, _c2) = world("clean-start-links");
    let ws = agent_day(&w, "agent-1", &c1);
    let proj = w.proj();
    w.git(&proj, &["config", "extensions.worktreeConfig", "true"]);
    w.git(&ws, &["config", "--worktree", "core.symlinks", "false"]);
    w.git(&ws, &["config", "--worktree", "core.autocrlf", "true"]);
    for path in ["main-link", "keep/k01.txt"] {
        fs::remove_file(ws.join(path)).unwrap();
        w.git(&ws, &["checkout", "--", path]);
    }
    assert!(ws.join("main-link").symlink_metadata().unwrap().is_file());
    assert_eq!(fs::read(ws.join("keep/k01.txt")).unwrap(), b"kept 1\r\n");
    let out = recycle(&w, &c1, &[]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_exact(&w, &ws, &c1);
}

/// A symbolic ref that leads nowhere, or to itself, is not among what `git
/// for-each-ref` lists. It holds nothing, and goes.
#[test]
fn a_symbolic_ref_that_leads_nowhere_goes() {
    if !sudo_ok("a_symbolic_ref_that_leads_nowhere_goes") {
        return;
    }
    let (w, c1, c2) = world("clean-start-dangling");
    let ws = agent_day(&w, "agent-1", &c1);
    let itself = "refs/worktree/round";
    for (name, to) in [
        ("refs/worktree/nowhere", "refs/heads/none"),
        (itself, itself),
    ] {
        w.git(&ws, &["symbolic-ref", name, to]);
    }
    let refs = admin(&w, &ws).join("refs/worktree");
    assert_eq!(support::names(&refs).len(), 2);
    let out = recycle(&w, &c2, &[]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        support::names(&refs).is_empty(),
        "{:?}",
        support::names(&refs)
    );
}

/// A ref that is made, or moved, between the last judgement and the drop is
/// not dropped: the run stops, and `--continue` judges again.
#[test]
fn a_ref_made_or_moved_after_the_judgement_is_kept() {
    if !sudo_ok("a_ref_made_or_moved_after_the_judgement_is_kept") {
        return;
    }
    for name in ["refs/worktree/made", "refs/worktree/mine"] {
        let (w, c1, c2) = world(&format!("clean-start-late-{}", &name[14..]));
        let ws = agent_day(&w, "agent-1", &c1);
        w.git(&ws, &["update-ref", "refs/worktree/mine", "HEAD"]);
        let commit = ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "late"];
        let commit = w.git(&ws, &commit);
        let commit = commit.trim();
        let at = "ws-recycle:worktree-state-judged";
        let out = paused_at(at, &w, &c2, || {
            w.git(&ws, &["update-ref", name, commit]);
        });
        assert_ne!(out.code, 0, "{name}: {}{}", out.stdout, out.stderr);
        assert_eq!(w.git(&ws, &["rev-parse", name]).trim(), commit, "{name}");
        let args = ["ws", "new", "agent-2", "--continue", "--sudo-scan"];
        let out = ck(&w, &args);
        assert_eq!(out.code_word(), "ws/worktree-ref-commits", "{}", out.stderr);
        assert_eq!(w.git(&ws, &["rev-parse", name]).trim(), commit, "{name}");
        w.git(&ws, &["branch", "kept", name]);
        let out = ck(&w, &args);
        assert_eq!(out.code, 0, "{name}: {}{}", out.stdout, out.stderr);
        assert_eq!(worktree_refs(&w, &ws), "", "{name}");
        assert_exact(&w, &ws, &c2);
    }
}

/// The settings of the previous agent's worktree are in no rescue: the plan,
/// the report and `--json` say which ones go. One the new workspace has too
/// is not among them, nor is any value.
#[test]
fn the_settings_that_are_dropped_are_named() {
    if !sudo_ok("the_settings_that_are_dropped_are_named") {
        return;
    }
    let (w, c1, c2) = world("clean-start-told");
    let ws = agent_day(&w, "agent-1", &c1);
    let proj = w.proj();
    w.git(&proj, &["config", "extensions.worktreeConfig", "true"]);
    w.git(&proj, &["config", "--worktree", "ckpt.same", "s"]);
    let own = [("ckpt.same", "s"), ("user.email", "agent-1@example.com")];
    for (key, value) in own {
        w.git(&ws, &["config", "--worktree", key, value]);
    }
    let named = |notes: &str| {
        let line = notes.lines().find(|l| l.contains("config.worktree"));
        let line = line.unwrap_or_else(|| panic!("{notes}")).to_string();
        assert!(line.contains("user.email"), "{line}");
        assert!(line.contains("not saved"), "{line}");
        assert!(!line.contains("ckpt.same"), "{line}");
        assert!(!line.contains("example.com"), "{line}");
    };
    let notes = |doc: &checkpoint_format::JsonValue| {
        let notes = get(doc, &["notes"]).as_array().unwrap().iter();
        let notes: Vec<&str> = notes.map(|n| n.as_str().unwrap()).collect();
        assert_eq!(
            notes.iter().filter(|n| n.contains("user.email")).count(),
            1,
            "{notes:?}"
        );
        notes.join("\n")
    };
    named(&recycle(&w, &c2, &["--dry-run"]).stdout);
    named(&notes(&recycle(&w, &c2, &["--dry-run", "--json"]).json()));
    let out = recycle(&w, &c2, &["--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    named(&notes(&out.json()));
    // Nothing of its own: nothing to tell.
    ok(&w, &["ws", "release", "agent-2"]);
    let args = ["ws", "new", "agent-3", "--recycle-from", "agent-2"];
    let out = ck(&w, &[&args[..], &["--sudo-scan", "--rev", &c1]].concat());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!out.stdout.contains("config.worktree"), "{}", out.stdout);
}

/// What everyday Git commands leave when they are done or given up does not
/// stop a recycle, also with a reflog for every ref.
#[test]
fn what_git_leaves_behind_every_day_is_recycled() {
    if !sudo_ok("what_git_leaves_behind_every_day_is_recycled") {
        return;
    }
    let (w, c1, c2) = world("clean-start-everyday");
    let ws = agent_day(&w, "agent-1", &c1);
    let proj = w.proj();
    w.git(&proj, &["config", "core.logAllRefUpdates", "always"]);
    let admin = admin(&w, &ws);
    // Given up in the editor (one of the environment's would be asked first),
    // each of these leaves its text.
    for given_up in [
        "branch --edit-description",
        "tag -a given-up",
        "add -e",
        "notes add",
        "replace --edit HEAD",
    ] {
        let alias = format!("alias.given-up=!GIT_EDITOR=false git {given_up}");
        assert_ne!(w.git_out(&ws, &["-c", &alias, "given-up"]).code, 0);
    }
    // A notes merge that was given up leaves its empty folder.
    w.git(&ws, &["notes", "add", "-m", "one"]);
    w.git(&ws, &["notes", "--ref=other", "add", "-m", "two"]);
    assert_ne!(w.git_out(&ws, &["notes", "merge", "other"]).code, 0);
    w.git(&ws, &["notes", "merge", "--abort"]);
    // A merge, and a stash that is taken back.
    let readme = "README.md";
    let edited = fs::read(ws.join(readme)).unwrap();
    w.git(&ws, &["stash", "push", "-q"]);
    let merge = ["merge", "-q", "--no-ff", "-m", "merged", &c2];
    w.git(&ws, &merge);
    w.git(&ws, &["reset", "-q", "--hard", &c1]);
    w.git(&ws, &["stash", "pop", "-q"]);
    assert_eq!(fs::read(ws.join(readme)).unwrap(), edited);
    // Only the reflog of ORIG_HEAD names this one.
    let commit = ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "only"];
    let commit = w.git(&ws, &commit);
    for named in [commit.trim(), "HEAD"] {
        w.git(&ws, &["update-ref", "ORIG_HEAD", named]);
    }
    // Of a `git gc` in the background, and of `git subtree split`.
    write(&admin, "gc.log", "warning: too many loose objects\n");
    write(&admin, "subtree-cache/4711/notree/a", "a\n");
    for left in [
        "EDIT_DESCRIPTION",
        "TAG_EDITMSG",
        "ADD_EDIT.patch",
        "NOTES_EDITMSG",
        "REPLACE_EDITOBJ",
        "NOTES_MERGE_WORKTREE",
        "logs/ORIG_HEAD",
        "logs/AUTO_MERGE",
    ] {
        assert!(admin.join(left).exists(), "git left no {left}");
    }
    let out = recycle(&w, &c2, &[]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_exact(&w, &ws, &c2);
    for gone in [
        "EDIT_DESCRIPTION",
        "TAG_EDITMSG",
        "ADD_EDIT.patch",
        "gc.log",
    ] {
        assert!(!admin.join(gone).exists(), "{gone}");
    }
    w.git(&proj, &["gc", "-q", "--prune=now"]);
    assert_eq!(w.git(&proj, &["cat-file", "-t", commit.trim()]), "commit\n");
}

/// A lock that somebody put on the worktree after the plan was made says that
/// it is not to be touched. Before the clearing nothing changes; after it the
/// run stops, and goes on when the lock is off.
#[test]
fn a_worktree_locked_after_the_plan_refuses() {
    if !sudo_ok("a_worktree_locked_after_the_plan_refuses") {
        return;
    }
    // A reason that begins as ckpt's own locks do is the user's all the same.
    for reason in ["", "mine", "ckpt is not to touch this"] {
        let (w, c1, c2) = world("clean-start-locked");
        let ws = agent_day(&w, "agent-1", &c1);
        let lock = ["worktree", "lock", "--reason", reason, ws.to_str().unwrap()];
        let unlock = ["worktree", "unlock", ws.to_str().unwrap()];
        let locked = admin(&w, &ws).join("locked");
        let before = snapshot(&ws);
        let out = paused_recycle(&w, &c2, || {
            w.git(&w.proj(), &lock);
        });
        assert_eq!(out.code_word(), "ws/worktree-locked", "{}", out.stdout);
        assert!(out.stderr.contains(reason), "{}", out.stderr);
        assert_untouched(&w, &ws, &before, 1);
        assert!(locked.exists());
        // And one that was there before the plan.
        let out = recycle(&w, &c2, &[]);
        assert_eq!(out.code_word(), "ws/worktree-locked", "{}", out.stdout);
        assert_untouched(&w, &ws, &before, 1);
        w.git(&w.proj(), &unlock);

        let at = "ws-recycle:worktree-state-judged";
        let out = paused_at(at, &w, &c2, || {
            w.git(&w.proj(), &lock);
        });
        assert_eq!(out.code_word(), "ws/worktree-locked", "{}", out.stdout);
        let args = ["ws", "new", "agent-2", "--continue", "--sudo-scan"];
        let out = ck(&w, &args);
        assert_eq!(out.code_word(), "ws/worktree-locked", "{}", out.stdout);
        assert!(locked.exists());
        w.git(&w.proj(), &unlock);
        let out = ck(&w, &args);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_exact(&w, &ws, &c2);
        assert!(!locked.exists());
    }
}

/// The lock that a stopped `ws new` left on its own ready workspace is ckpt's:
/// it goes first, and if it cannot be removed nothing else is done.
#[cfg(unix)]
#[test]
fn ckpts_own_lock_goes_or_the_recycle_does_not_begin() {
    use std::os::unix::fs::PermissionsExt;
    if !sudo_ok("ckpts_own_lock_goes_or_the_recycle_does_not_begin") {
        return;
    }
    let (w, c1, c2) = world("clean-start-own-lock");
    let ws = agent_day(&w, "agent-1", &c1);
    let admin = admin(&w, &ws);
    let record = record_by_name(&w, "agent-1");
    let own = format!("ckpt {}\n", text(&record, &["marker_nonce"]));
    write(&admin, "locked", &own);
    let before = snapshot(&ws);
    let mode = |bits| fs::set_permissions(&admin, fs::Permissions::from_mode(bits)).unwrap();
    mode(0o555);
    let out = recycle(&w, &c2, &[]);
    mode(0o755);
    assert_eq!(out.code_word(), "ws/worktree-locked", "{}", out.stderr);
    assert_untouched(&w, &ws, &before, 1);
    let out = recycle(&w, &c2, &[]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!admin.join("locked").exists());
}

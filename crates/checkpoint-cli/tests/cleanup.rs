//! First use, including projects and worktrees that have never been saved.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::JsonValue as Value;
use checkpoint_testdir::TestDir;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use ws_sandbox::{get, git, int, snapshot, text, BIN};

struct World {
    base: TestDir,
    main: PathBuf,
    tree: PathBuf,
}

impl World {
    fn new() -> Self {
        let base = TestDir::new("cleanup");
        let main = base.join("main project");
        let tree = base.join("work 'one'");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        fs::write(main.join(".gitignore"), ".env\ntarget/\n").unwrap();
        fs::write(main.join("tracked"), "base\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", "base"]);
        git(&main, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(
            &main,
            &["worktree", "add", "-qb", "topic", tree.to_str().unwrap()],
        );
        Self { base, main, tree }
    }
    fn drafts(&self) {
        let target = self.tree.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(
            target.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        fs::write(target.join("object"), [42; 8192]).unwrap();
        fs::write(self.tree.join(".env"), "ignored by Git").unwrap();
        fs::write(self.tree.join("notes"), "keep this too").unwrap();
        fs::write(self.tree.join("tracked"), "local edit").unwrap();
    }
    fn run(&self, args: &[&str], codes: &[i32]) -> Value {
        let out = Command::new(BIN)
            .current_dir(&self.main)
            .env("HOME", &*self.base)
            .env("XDG_STATE_HOME", self.base.join("state"))
            .env_remove("CKPT_SUDO_SCAN")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert!(
            codes.contains(&out.status.code().unwrap()),
            "{args:?}: {} {} {}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        checkpoint_format::parse_json_bytes(&out.stdout).unwrap()
    }
    fn plan(&self) -> Value {
        self.run(&["cleanup", "--idle", "0s"], &[0, 3])
    }
    fn only(&self) -> Value {
        let doc = self.plan();
        let trees = array(&doc, "worktrees");
        assert_eq!(trees.len(), 1, "{doc:?}");
        trees[0].clone()
    }
    fn pristine(&self) {
        assert!(!self.main.join(".checkpoints").exists());
        assert!(!self.tree.join(".checkpoint-workspace").exists());
        assert!(!self.main.join(".ckptignore").exists());
    }
}

fn array<'a>(doc: &'a Value, key: &str) -> &'a [Value] {
    get(doc, &[key]).as_array().unwrap()
}
fn reason(row: &Value, code: &str) -> bool {
    array(row, "reasons")
        .iter()
        .any(|r| text(r, &["code"]) == code)
}
fn argv<'a>(row: &'a Value, key: &str) -> Vec<&'a str> {
    array(row, key)
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect()
}

#[test]
fn cold_start_without_a_store_preserves_index_files_and_registration() {
    let w = World::new();
    w.drafts();
    let before = snapshot(&w.base);
    let doc = w.plan();
    assert_eq!(array(&doc, "projects").len(), 1);
    let tree = &array(&doc, "worktrees")[0];
    assert_eq!(text(tree, &["ownership"]), "external");
    assert_eq!(text(tree, &["assessment"]), "review_work");
    assert_eq!(int(tree, &["evidence", "modified"]), 1);
    assert_eq!(int(tree, &["evidence", "untracked"]), 1);
    assert_eq!(int(tree, &["evidence", "ignored"]), 1);
    assert_eq!(int(tree, &["evidence", "rescue_files"]), 4);
    assert_eq!(
        get(tree, &["evidence", "merged_into_main_checkout"]),
        &true.into()
    );
    assert_eq!(
        int(tree, &["evidence", "output_bytes"]),
        int(&doc, &["totals", "detected_output_bytes"])
    );
    assert_eq!(
        text(&array(get(tree, &["evidence"]), "excluded")[0], &["path"]),
        "target"
    );
    assert_eq!(array(&doc, "filesystems").len(), 1);
    assert!(!format!("{doc:?}").contains("keep this too"));
    let history = w.run(&["cleanup", "history"], &[0]);
    assert!(array(&history, "receipts").is_empty());
    assert_eq!(snapshot(&w.base), before);
    w.pristine();
}

#[test]
fn catalog_scans_new_worktrees_and_reports_stale_projects_without_hiding_good_ones() {
    let w = World::new();
    let extra = w.base.join("other");
    fs::create_dir(&extra).unwrap();
    git(&extra, &["init", "-q", "-b", "main"]);
    w.run(&["projects", "add", ".", extra.to_str().unwrap()], &[0]);
    git(&w.main, &["worktree", "add", "-q", "--detach", "../later"]);
    fs::rename(&extra, w.base.join("moved")).unwrap();
    let doc = w.run(&["cleanup"], &[3]);
    assert_eq!(array(&doc, "projects").len(), 2);
    assert_eq!(array(&doc, "worktrees").len(), 2);
    assert_eq!(get(&doc, &["incomplete"]), &true.into());
    let one = w.run(&["cleanup", "plan", ".", w.tree.to_str().unwrap()], &[0, 3]);
    assert_eq!(array(&one, "projects").len(), 1);
    assert_eq!(array(&one, "worktrees").len(), 2);
    assert!(array(&one, "worktrees")
        .iter()
        .all(|r| reason(r, "stale/recent-change")));
    w.pristine();
}

#[test]
fn drafts_git_locks_operations_custom_rules_and_local_commits_are_never_selectable() {
    let w = World::new();
    w.drafts();
    git(&w.tree, &["add", "tracked"]);
    fs::write(w.tree.join("tracked"), "base\n").unwrap();
    fs::write(w.tree.join(".ckptignore"), "notes\n").unwrap();
    git(&w.main, &["worktree", "lock", w.tree.to_str().unwrap()]);
    let row = w.only();
    for code in [
        "ws/reclaim-staged",
        "ws/worktree-locked",
        "cleanup/exclusions",
    ] {
        assert!(reason(&row, code), "{row:?}");
    }
    assert!(get(&row, &["selection"]).is_null());
    git(&w.main, &["worktree", "unlock", w.tree.to_str().unwrap()]);
    git(&w.tree, &["commit", "-qm", "local draft"]);
    let row = w.only();
    assert!(reason(&row, "ws/unpushed-commits"));
    assert_eq!(int(&row, &["evidence", "unpushed"]), 1);
    let admin = PathBuf::from(git(&w.tree, &["rev-parse", "--absolute-git-dir"]).trim());
    fs::write(
        admin.join("MERGE_HEAD"),
        git(&w.tree, &["rev-parse", "HEAD"]),
    )
    .unwrap();
    assert!(reason(&w.only(), "ws/vcs-in-progress"));
    w.pristine();
}

#[test]
fn an_open_worktree_is_never_selectable() {
    let w = World::new();
    let mut child = Command::new("sleep")
        .current_dir(&w.tree)
        .arg("60")
        .spawn()
        .unwrap();
    let row = w.only();
    let retried = w.run(&["cleanup", "--idle", "0s", "--sudo-scan"], &[0, 3]);
    let _ = child.kill();
    child.wait().unwrap();
    let held = &array(&retried, "worktrees")[0];
    assert!(get(held, &["selection"]).is_null());
    assert!(reason(held, "stale/in-use") || reason(held, "stale/process-unreadable"));
    assert!(get(&row, &["selection"]).is_null(), "{row:?}");
    assert!(
        reason(&row, "stale/in-use") || reason(&row, "stale/process-unreadable"),
        "{row:?}"
    );
    w.pristine();
}

#[test]
fn stale_identity_and_invalid_stores_fail_closed() {
    let w = World::new();
    fs::write(w.tree.join(".checkpoint-workspace"), "wrong").unwrap();
    let row = w.only();
    assert!(reason(&row, "cleanup/identity"));
    assert!(get(&row, &["selection"]).is_null());
    fs::remove_file(w.tree.join(".checkpoint-workspace")).unwrap();
    fs::write(w.main.join(".checkpoints"), "not a directory").unwrap();
    let row = w.only();
    assert!(reason(&row, "cleanup/store"));
    assert!(get(&row, &["selection"]).is_null());
}

#[test]
fn no_implicit_apply_or_wildcards() {
    let w = World::new();
    let id = "tree-000000000000000000000000";
    for args in [
        &["cleanup", "--yes"][..],
        &["cleanup", "apply", "--yes"],
        &["cleanup", "apply", id],
        &["cleanup", "apply", "*", "--yes"],
        &["cleanup", "apply", id, id, "--yes"],
        &["cleanup", "history", "--handoff"],
        &["cleanup", "history", "--idle", "7d"],
        &["cleanup", "--idle", "1fortnight"],
    ] {
        assert_eq!(text(&w.run(args, &[2]), &["code"]), "cli/usage");
    }
    w.pristine();
}

// A host with unreadable same-account processes cannot exercise writes. Run
// in a private PID namespace to exercise the complete path without sudo.
#[test]
fn first_use_requires_fresh_selection_and_recovers_ignored_notes() {
    let w = World::new();
    w.drafts();
    git(&w.main, &["worktree", "add", "-q", "--detach", "../other"]);
    let pick = || {
        let doc = w.plan();
        array(&doc, "worktrees")
            .iter()
            .find(|r| Path::new(text(r, &["path"])) == w.tree)
            .unwrap()
            .clone()
    };
    let first = pick();
    if reason(&first, "stale/process-unreadable") {
        assert!(get(&first, &["selection"]).is_null());
        assert!(
            std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none(),
            "{first:?}"
        );
        return;
    }
    assert_eq!(text(&first, &["verdict"]), "handoff_required", "{first:?}");
    let id = text(&first, &["selection"]);
    let apply = ["cleanup", "apply", id, "--idle", "0s", "--yes"];
    assert_eq!(
        text(&w.run(&apply, &[1]), &["code"]),
        "cleanup/handoff-required"
    );
    assert_eq!(
        text(
            &w.run(
                &[
                    "cleanup",
                    "apply",
                    id,
                    "tree-000000000000000000000000",
                    "--idle",
                    "0s",
                    "--yes",
                    "--handoff"
                ],
                &[1]
            ),
            &["code"]
        ),
        "cleanup/changed"
    );
    let args = argv(&first, "apply_argv");
    fs::write(w.tree.join("notes"), "late edit").unwrap();
    assert_eq!(text(&w.run(&args[1..], &[1]), &["code"]), "cleanup/changed");
    w.pristine();
    let fresh = pick();
    let actions = w.run(&argv(&fresh, "apply_argv")[1..], &[0]);
    let action = &array(&actions, "actions")[0];
    assert_eq!(text(action, &["result"]), "quarantined");
    assert!(int(action, &["receipt", "objects_verified"]) > 0);
    assert!(!w.tree.exists());
    assert!(w.base.join("other/tracked").exists());
    assert!(!w.base.join("other/.checkpoint-workspace").exists());
    assert!(!w.main.join(".ckptignore").exists());
    let history = w.run(&["cleanup", "history"], &[0]);
    let entry = &array(&history, "receipts")[0];
    assert_eq!(text(entry, &["state"]), "quarantined");
    let found = w.run(&["find", "notes"], &[0]);
    let saved = array(&found, "matches")
        .iter()
        .find(|r| text(r, &["source"]) == "rescue")
        .unwrap();
    assert_eq!(text(saved, &["checkpoint"]), text(action, &["checkpoint"]));
    w.run(&argv(saved, "recovery_argv")[1..], &[0]);
    assert_eq!(
        fs::read(w.base.join("ckpt-recovered/notes")).unwrap(),
        b"late edit"
    );
    assert_eq!(text(entry, &["checkpoint"]), text(action, &["checkpoint"]));
    assert_eq!(argv(entry, "recovery_argv"), argv(action, "recovery_argv"));
    assert!(!format!("{history:?}").contains("marker_nonce"));
    let back = argv(entry, "move_back_argv");
    w.run(&back[1..], &[0]);
    assert_eq!(fs::read(w.tree.join("notes")).unwrap(), b"late edit");
    assert_eq!(fs::read(w.tree.join(".env")).unwrap(), b"ignored by Git");
    assert_eq!(fs::read(w.tree.join("tracked")).unwrap(), b"local edit");
    assert!(!w.tree.join("target").exists());
}

#[test]
fn git_visible_output_is_saved_and_a_conflicting_exclusion_blocks_handoff() {
    let w = World::new();
    w.drafts();
    fs::write(w.tree.join(".gitignore"), ".env\n!target/\n!target/**\n").unwrap();
    let automatic = w.only();
    assert_eq!(int(&automatic, &["evidence", "output_bytes"]), 0);
    assert_eq!(int(&automatic, &["evidence", "rescue_files"]), 6);
    fs::write(w.tree.join(".ckptignore"), "target/\n").unwrap();
    let row = w.only();
    assert!(int(&row, &["evidence", "untracked_excluded"]) >= 1);
    assert!(reason(&row, "ws/untracked-ignored"));
    assert!(get(&row, &["selection"]).is_null());
    w.pristine();
}

#[test]
fn protected_only_and_released_worktrees_have_different_permissions() {
    let w = World::new();
    w.run(&["protect"], &[0]);
    let old = w.only();
    assert_eq!(text(&old, &["ownership"]), "protected", "{old:?}");
    assert_eq!(text(&old, &["checkpoint"]).len(), 64);
    assert!(!w.tree.join(".checkpoint-workspace").exists());
    let id = text(&old, &["workspace_id"]);
    w.run(&["ws", "adopt", w.tree.to_str().unwrap()], &[0]);
    let owned = w.only();
    assert_eq!(text(&owned, &["ownership"]), "managed", "{owned:?}");
    w.run(&["ws", "release", id], &[0]);
    let released = w.only();
    assert_eq!(text(&released, &["released"]), "explicit");
    if reason(&released, "stale/process-unreadable") {
        assert!(get(&released, &["selection"]).is_null());
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    assert_eq!(text(&old, &["verdict"]), "handoff_required", "{old:?}");
    assert_eq!(text(&owned, &["verdict"]), "handoff_required", "{owned:?}");
    assert_eq!(text(&released, &["verdict"]), "candidate", "{released:?}");
    let args = argv(&released, "apply_argv");
    assert!(!args.contains(&"--handoff"));
    w.run(&["ws", "release", id, "--undo"], &[0]);
    assert_eq!(text(&w.run(&args[1..], &[1]), &["code"]), "cleanup/changed");
    assert!(w.tree.is_dir());
    w.run(&["ws", "release", id], &[0]);
    w.run(&argv(&w.only(), "apply_argv")[1..], &[0]);
    assert!(!w.tree.exists());
}

#[test]
fn a_batch_quarantines_only_the_two_selected_external_trees() {
    let w = World::new();
    git(&w.main, &["worktree", "add", "-q", "--detach", "../other"]);
    git(&w.main, &["worktree", "add", "-q", "--detach", "../keep"]);
    w.run(&["projects", "add", "."], &[0]);
    let doc = w.plan();
    let rows = array(&doc, "worktrees");
    assert_eq!(rows.len(), 3);
    if rows.iter().any(|r| reason(r, "stale/process-unreadable")) {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    let mut args = vec!["cleanup", "apply", "--yes", "--handoff", "--idle", "0s"];
    for row in rows {
        if !Path::new(text(row, &["path"])).ends_with("keep") {
            args.push(text(row, &["selection"]));
        }
    }
    let doc = w.run(&args, &[0]);
    assert_eq!(array(&doc, "actions").len(), 2);
    assert!(!w.tree.exists());
    assert!(!w.base.join("other").exists());
    assert!(w.base.join("keep/tracked").exists());
    assert!(!w.base.join("keep/.checkpoint-workspace").exists());
    assert_eq!(
        array(&w.run(&["cleanup", "history"], &[0]), "receipts").len(),
        2
    );
    let matching = w.run(&["cleanup", "history", "--find", "OtHeR"], &[0]);
    assert_eq!(array(&matching, "receipts").len(), 1);
    assert!(text(&array(&matching, "receipts")[0], &["path"]).ends_with("/other"));
    assert!(array(
        &w.run(&["cleanup", "history", "--find", "unmatched"], &[0]),
        "receipts"
    )
    .is_empty());
    assert_eq!(int(&w.plan(), &["totals", "measured"]), 1);
}

#[test]
fn handoff_of_a_protected_tree_keeps_its_id_and_saves_late_edits() {
    let w = World::new();
    w.run(&["protect"], &[0]);
    let saved = w.only();
    fs::write(w.tree.join("notes"), "after protection").unwrap();
    let row = w.only();
    if reason(&row, "stale/process-unreadable") {
        assert!(get(&row, &["selection"]).is_null());
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    let args = argv(&row, "apply_argv");
    assert!(args.contains(&"--handoff"));
    let result = w.run(&args[1..], &[0]);
    let done = &array(&result, "actions")[0];
    assert_eq!(
        text(done, &["workspace_id"]),
        text(&saved, &["workspace_id"])
    );
    assert_ne!(text(done, &["checkpoint"]), text(&saved, &["checkpoint"]));
    w.run(&argv(done, "move_back_argv")[1..], &[0]);
    assert_eq!(fs::read(w.tree.join("notes")).unwrap(), b"after protection");
}

#[test]
fn a_removed_worktrees_save_is_history_even_if_another_tree_reuses_its_path() {
    let w = World::new();
    fs::write(w.tree.join(".env"), "removed").unwrap();
    w.run(&["protect"], &[0]);
    let saved = w.only();
    let path = w.tree.to_str().unwrap();
    git(&w.main, &["worktree", "remove", path]);
    w.run(&["protect", "--run"], &[0]);
    git(&w.main, &["worktree", "add", "-q", "--detach", path]);
    let current = w.only();
    assert_eq!(text(&current, &["ownership"]), "external");
    assert!(get(&current, &["checkpoint"]).is_null());
    let history = w.run(&["cleanup", "history"], &[0]);
    let old = &array(&history, "receipts")[0];
    assert_eq!(text(old, &["state"]), "removed");
    assert_eq!(text(old, &["checkpoint"]), text(&saved, &["checkpoint"]));
    assert!(argv(old, "recovery_argv").contains(&text(old, &["checkpoint"])));
}

#[test]
fn interactive_cleanup_refuses_nonterminal_and_machine_streams() {
    let w = World::new();
    for flag in ["-i", "--interactive"] {
        let plain = Command::new(BIN)
            .current_dir(&w.main)
            .args(["cleanup", flag, "."])
            .output()
            .unwrap();
        assert_eq!(plain.status.code(), Some(2));
        assert!(plain.stdout.is_empty());
        assert!(String::from_utf8_lossy(&plain.stderr).contains("terminal"));
        let doc = w.run(&["cleanup", flag, "."], &[2]);
        assert_eq!(text(&doc, &["code"]), "cli/usage");
    }
    w.pristine();
}

#[test]
fn output_only_binds_the_mode_and_leaves_the_tree_and_git_in_place() {
    let w = World::new();
    w.drafts();
    let preview = || w.run(&["cleanup", "--output-only", "--idle", "0s"], &[0, 3]);
    let plan = preview();
    let row = &array(&plan, "worktrees")[0];
    assert!(int(&plan, &["totals", "detected_output_bytes"]) > 0);
    if reason(row, "stale/process-unreadable") {
        assert!(get(row, &["selection"]).is_null());
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    let args = argv(row, "apply_argv");
    assert!(args.contains(&"--output-only"));
    let without = args
        .iter()
        .copied()
        .skip(1)
        .filter(|&s| s != "--output-only")
        .collect::<Vec<_>>();
    assert_eq!(text(&w.run(&without, &[1]), &["code"]), "cleanup/changed");
    let before = git(&w.tree, &["status", "--porcelain"]);
    fs::write(w.tree.join("target/late"), "new").unwrap();
    assert_eq!(text(&w.run(&args[1..], &[1]), &["code"]), "cleanup/changed");
    assert!(w.tree.join("target/late").exists());
    let refreshed = preview();
    let args = argv(&array(&refreshed, "worktrees")[0], "apply_argv");
    let receipt = w.run(&args[1..], &[0]);
    let result = &array(&receipt, "actions")[0];
    assert_eq!(text(result, &["result"]), "output_removed");
    assert_eq!(int(result, &["removed_files"]), 3);
    let volume = &array(&receipt, "filesystems")[0];
    assert_eq!(
        int(volume, &["available_after"]) - int(volume, &["available_before"]),
        int(volume, &["change_bytes"])
    );
    assert!(!w.tree.join("target").exists());
    assert_eq!(git(&w.tree, &["status", "--porcelain"]), before);
    assert_eq!(
        fs::read_to_string(w.tree.join(".env")).unwrap(),
        "ignored by Git"
    );
    assert_eq!(
        fs::read_to_string(w.tree.join("notes")).unwrap(),
        "keep this too"
    );
    assert_eq!(
        fs::read_to_string(w.tree.join("tracked")).unwrap(),
        "local edit"
    );
    assert!(reason(
        &array(&preview(), "worktrees")[0],
        "cleanup/no-output"
    ));
    w.pristine();
}

#[test]
fn cleanup_obeys_the_existing_holder_scan_opt_in_only_when_scanning() {
    let w = World::new();
    git(&w.main, &["worktree", "remove", w.tree.to_str().unwrap()]);
    let run = |args: &[&str], setting: &str, exit| {
        let out = Command::new(BIN)
            .current_dir(&w.main)
            .env("HOME", &*w.base)
            .env("XDG_STATE_HOME", w.base.join("state"))
            .env("CKPT_SUDO_SCAN", setting)
            .arg("cleanup")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(exit), "{out:?}");
        checkpoint_format::parse_json_bytes(&out.stdout).unwrap()
    };
    for (args, setting, on) in [
        (&["plan"][..], "0", false),
        (&["plan"][..], "1", true),
        (&["plan", "--sudo-scan"][..], "invalid", true),
    ] {
        assert_eq!(get(&run(args, setting, 0), &["sudo_scan"]), &on.into());
    }
    assert_eq!(text(&run(&["plan"], "invalid", 2), &["code"]), "cli/usage");
    run(&["history"], "invalid", 0);
    w.pristine();
}

fn cargo_output(w: &World) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::write(w.tree.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(w.tree.join(".ckptignore"), "target/\n").unwrap();
    git(&w.tree, &["add", "."]);
    git(&w.tree, &["commit", "-qm", "custom cargo exclusion"]);
    git(
        &w.tree,
        &["update-ref", "refs/remotes/origin/topic", "HEAD"],
    );
    let path = w.tree.join("target/debug/demo");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut bytes = vec![7; 2 << 20];
    bytes[..20].copy_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\x3e\0");
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    // Ordinary linker padding must not count as reclaimable blocks.
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(3 << 20)
        .unwrap();
    path
}

fn archive_plan(w: &World) -> Value {
    w.run(&["cleanup", "--archive-output", "--idle", "0s"], &[0, 3])
}

#[test]
fn archive_is_separate_from_trim_and_never_accepts_a_mixed_directory() {
    use std::os::unix::fs::symlink;
    let w = World::new();
    let file = cargo_output(&w);
    let reject = || {
        let plan = archive_plan(&w);
        let row = &array(&plan, "worktrees")[0];
        assert!(reason(row, "cleanup/no-archive"));
        assert!(get(row, &["selection"]).is_null());
    };
    assert!(reason(&w.only(), "cleanup/exclusions"));
    let trim = w.run(&["cleanup", "--output-only", "--idle", "0s"], &[0, 3]);
    assert!(get(&array(&trim, "worktrees")[0], &["selection"]).is_null());
    w.run(&["cleanup", "--archive-output", "--output-only"], &[2]);
    let note = w.tree.join("target/.env");
    fs::write(&note, "private").unwrap();
    reject();
    fs::remove_file(note).unwrap();
    fs::hard_link(&file, w.base.join("copy")).unwrap();
    reject();
    fs::remove_file(w.base.join("copy")).unwrap();
    fs::rename(&file, w.base.join("moved")).unwrap();
    symlink(w.base.join("moved"), &file).unwrap();
    reject();
    fs::remove_file(&file).unwrap();
    fs::rename(w.base.join("moved"), &file).unwrap();
    fs::write(w.tree.join(".gitignore"), "").unwrap();
    reject();
    fs::write(w.tree.join(".gitignore"), "target/\n").unwrap();
    git(&w.tree, &["add", "-f", "target/debug/demo"]);
    reject();
    w.pristine();
}

#[test]
fn archive_requires_fresh_handoff_then_gzip_recovers_every_byte() {
    use std::os::unix::fs::MetadataExt;
    let w = World::new();
    let file = cargo_output(&w);
    let before = snapshot(&w.base);
    let doc = archive_plan(&w);
    assert_eq!(snapshot(&w.base), before);
    let row = &array(&doc, "worktrees")[0];
    assert_eq!(
        argv(get(row, &["evidence"]), "archive_files"),
        ["target/debug/demo"]
    );
    assert_eq!(get(row, &["recommended"]), &false.into());
    assert_eq!(
        int(row, &["evidence", "archive_input_bytes"]) as u64,
        fs::metadata(&file).unwrap().blocks() * 512
    );
    if reason(row, "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    assert_eq!(text(row, &["verdict"]), "handoff_required");
    let args = argv(row, "apply_argv");
    assert!(args.contains(&"--archive-output"));
    for flag in ["--handoff", "--archive-output"] {
        let bad: Vec<_> = args[1..].iter().copied().filter(|s| *s != flag).collect();
        w.run(&bad, &[1]);
        assert!(file.exists());
    }
    let note = w.tree.join("target/debug/note");
    fs::write(&note, "late").unwrap();
    assert_eq!(text(&w.run(&args[1..], &[1]), &["code"]), "cleanup/changed");
    assert!(file.exists());
    fs::remove_file(note).unwrap();
    let original = fs::read(&file).unwrap();
    let fresh = archive_plan(&w);
    let state = w.base.join("state");
    std::os::unix::fs::symlink(&w.tree, &state).unwrap();
    let refused = w.run(
        &argv(&array(&fresh, "worktrees")[0], "apply_argv")[1..],
        &[1],
    );
    assert_eq!(
        text(&array(&refused, "actions")[0], &["code"]),
        "cleanup/archive"
    );
    assert!(!w.tree.join("ckpt").exists() && file.exists());
    fs::remove_file(state).unwrap();
    let applied = w.run(
        &argv(&array(&fresh, "worktrees")[0], "apply_argv")[1..],
        &[0],
    );
    let action = &array(&applied, "actions")[0];
    assert_eq!(text(action, &["result"]), "output_archived");
    let receipt = get(action, &["archive"]);
    let dir = Path::new(text(receipt, &["directory"]));
    let entry = &array(receipt, "files")[0];
    assert_eq!(text(entry, &["source"]), "target/debug/demo");
    assert_eq!(text(entry, &["mode"]), "0755");
    assert_eq!(
        text(entry, &["sha256"]),
        checkpoint_format::sha256_hex(&original)
    );
    assert_eq!(
        fs::read(dir.join("manifest.json")).unwrap(),
        checkpoint_format::canonical_bytes(receipt).unwrap()
    );
    assert_eq!(fs::metadata(dir).unwrap().mode() & 0o077, 0);
    let gz = dir.join(text(entry, &["gzip"]));
    assert_eq!(
        argv(entry, "unpack_argv"),
        ["gzip", "-dk", "--", gz.to_str().unwrap()]
    );
    let recovered = Command::new("/usr/bin/gzip")
        .arg("-dc")
        .arg(gz)
        .output()
        .unwrap();
    assert!(recovered.status.success() && recovered.stdout == original);
    assert!(!file.exists());
    assert!(w.tree.join("tracked").exists() && w.tree.join(".git").is_file());
    let history = w.run(&["cleanup", "history"], &[0]);
    let archives = array(&array(&history, "projects")[0], "archives");
    assert_eq!(archives.len(), 1);
    assert_eq!(
        argv(&archives[0], "recovery_argv"),
        argv(action, "recovery_argv")
    );
    let recovered = w.run(&argv(action, "recovery_argv")[1..], &[0]);
    assert_eq!(int(&recovered, &["files"]), 1);
    assert!(fs::read(w.main.join("ckpt-recovered/target/debug/demo")).unwrap() == original);
    assert_eq!(
        Path::new(text(
            &array(&history, "projects")[0],
            &["archive_directory"]
        )),
        dir.parent().unwrap()
    );
    w.pristine();
}

#[test]
fn a_second_binary_that_would_not_save_space_keeps_both_originals() {
    let w = World::new();
    let good = cargo_output(&w);
    let other = good.with_file_name("uncompressible");
    fs::copy(&good, &other).unwrap();
    let mut bytes = fs::read(&other).unwrap();
    let mut seed = 123456789u32;
    for chunk in bytes[20..].as_chunks_mut::<4>().0 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        chunk.copy_from_slice(&seed.to_le_bytes());
    }
    fs::write(&other, &bytes).unwrap();
    let plan = archive_plan(&w);
    let row = &array(&plan, "worktrees")[0];
    if reason(row, "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    let stopped = w.run(&argv(row, "apply_argv")[1..], &[1]);
    let action = &array(&stopped, "actions")[0];
    assert_eq!(text(action, &["code"]), "cleanup/archive");
    assert!(text(action, &["message"]).contains("compression"));
    assert!(good.exists() && fs::read(&other).unwrap() == bytes);
    let dir = text(&array(&plan, "projects")[0], &["archive_directory"]);
    for _ in 0..2 {
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
        w.run(&argv(row, "apply_argv")[1..], &[1]);
    }
    assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    assert!(good.exists() && fs::read(&other).unwrap() == bytes);
    let history = w.run(&["cleanup", "history"], &[0]);
    assert!(array(&array(&history, "projects")[0], "archives").is_empty());
    w.pristine();
}

#[test]
fn moving_the_main_checkout_invalidates_a_merged_handoff() {
    let w = World::new();
    git(&w.tree, &["commit", "--allow-empty", "-qm", "topic"]);
    git(
        &w.tree,
        &["update-ref", "refs/remotes/origin/topic", "HEAD"],
    );
    git(&w.main, &["merge", "--ff-only", "topic"]);
    let first = w.only();
    if reason(&first, "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    assert_eq!(get(&first, &["merged_handoff"]), &true.into());
    git(&w.main, &["checkout", "-q", "--detach", "HEAD^"]);
    assert_eq!(get(&w.only(), &["merged_handoff"]), &false.into());
    let result = w.run(&argv(&first, "apply_argv")[1..], &[1]);
    assert_eq!(text(&result, &["code"]), "cleanup/changed");
    w.pristine();
}

#[test]
fn a_tracked_fixture_requires_handoff_and_is_part_of_the_verified_rescue() {
    let w = World::new();
    let root = w.tree.join("demo");
    for name in ["objects", "heads", "records"] {
        fs::create_dir_all(root.join(name)).unwrap();
        fs::write(root.join(name).join("one"), "contents").unwrap();
    }
    fs::write(root.join("store.json"), "{}").unwrap();
    git(&w.tree, &["add", "."]);
    git(&w.tree, &["commit", "-qm", "a sample store"]);
    git(&w.main, &["merge", "--ff-only", "topic"]);
    git(
        &w.tree,
        &["update-ref", "refs/remotes/origin/topic", "HEAD"],
    );
    let first = w.only();
    assert_eq!(int(&first, &["evidence", "tracked_stores"]), 1);
    assert_eq!(int(&first, &["evidence", "rescue_files"]), 6);
    assert!(!reason(&first, "cleanup/nested"));
    if reason(&first, "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    assert_eq!(text(&first, &["verdict"]), "handoff_required");
    let batch = w.run(&["cleanup", "review", "--idle", "0s"], &[0]);
    assert_eq!(int(&batch, &["batch", "handoffs"]), 1);
    let late = root.join("objects/.env");
    fs::write(&late, "keep").unwrap();
    let changed = w.run(&argv(&first, "apply_argv")[1..], &[1]);
    assert_eq!(text(&changed, &["code"]), "cleanup/changed");
    assert_eq!(fs::read(&late).unwrap(), b"keep");
    assert!(reason(&w.only(), "cleanup/nested"));
    w.pristine();
    fs::remove_file(late).unwrap();
    let actions = w.run(&argv(&w.only(), "apply_argv")[1..], &[0]);
    let done = &array(&actions, "actions")[0];
    assert_eq!(text(done, &["result"]), "quarantined");
    assert!(int(done, &["receipt", "objects_verified"]) > 0);
    assert!(!w.tree.exists());
    w.run(&argv(done, "move_back_argv")[1..], &[0]);
    assert_eq!(fs::read(root.join("objects/one")).unwrap(), b"contents");
    assert_eq!(fs::read(root.join("store.json")).unwrap(), b"{}");
}

#[test]
fn distinguish_manual_exclusions_nested_stores_and_automatic_output() {
    let w = World::new();
    w.drafts();
    fs::write(w.tree.join(".ckptignore"), "target/\n").unwrap();
    for child in ["heads", "objects", "records"] {
        fs::create_dir_all(w.tree.join("fixtures/sample").join(child)).unwrap();
    }
    fs::write(w.tree.join("fixtures/sample/store.json"), "{}").unwrap();
    let plan = w.run(&["cleanup", "--output-only", "--idle", "0s"], &[0, 3]);
    let row = &array(&plan, "worktrees")[0];
    assert!(get(row, &["selection"]).is_null());
    assert_eq!(text(row, &["evidence", "nested_path"]), "fixtures/sample");
    assert_eq!(int(&plan, &["totals", "detected_output_bytes"]), 0);
    assert!(int(&plan, &["totals", "custom_excluded_bytes"]) > 0);
    assert!(reason(row, "cleanup/exclusions") && reason(row, "cleanup/nested"));
    assert!(!array(&plan, "blockers").is_empty());
    w.pristine();
}

#[test]
fn session_and_hosting_evidence_restrict_but_never_authorize_cleanup() {
    let w = World::new();
    w.drafts();
    let head = git(&w.tree, &["rev-parse", "HEAD"]).trim().to_owned();
    let report = w.base.join("sessions.json");
    let file = report.to_str().unwrap();
    let write = |state: &str, oid: &str| {
        fs::write(
            &report,
            format!(
                r#"{{
        "schema":1,"project":{:?},
        "sessions":[{{"path":{:?},"head":"{oid}","agent":"worker","state":"{state}"}}],
        "pull_requests":[
          {{"number":13,"state":"MERGED","headRefName":"topic","headRefOid":"{head}"}},
          {{"number":42,"state":"OPEN","headRefName":"other","headRefOid":"{head}"}}]
        }}"#,
                w.main, w.tree
            ),
        )
        .unwrap();
    };
    let row = || {
        array(
            &w.run(&["cleanup", "--context", file, "--idle", "0s"], &[0, 3]),
            "worktrees",
        )[0]
        .clone()
    };
    write("active", &head);
    let active = row();
    assert!(reason(&active, "cleanup/session"));
    assert!(get(&active, &["selection"]).is_null());
    write("ended", "old");
    assert!(reason(&row(), "cleanup/context-stale"));
    write("ended", &head);
    let ended = row();
    assert_eq!(text(&ended, &["agent"]), "worker");
    assert_eq!(array(&ended, "pull_requests").len(), 1);
    assert_eq!(int(&array(&ended, "pull_requests")[0], &["number"]), 13);
    if !reason(&ended, "stale/process-unreadable") {
        let args = argv(&ended, "apply_argv");
        assert!(args.contains(&"--handoff") && args.contains(&"--context"));
        assert_ne!(
            text(&ended, &["selection"]),
            text(&w.only(), &["selection"])
        );
        write("active", &head);
        assert_eq!(text(&w.run(&args[1..], &[1]), &["code"]), "cleanup/changed");
    }
    fs::write(&report, b"{}").unwrap();
    w.run(&["cleanup", "--context", file], &[2]);
    w.pristine();
}

#[path = "cleanup/report.rs"]
mod report;

#[path = "cleanup/builds.rs"]
mod builds;

#[path = "cleanup/discovery.rs"]
mod discovery;

#[path = "cleanup/find.rs"]
mod find;

#[path = "cleanup/accounting.rs"]
mod accounting;
#[path = "cleanup/recommend.rs"]
mod recommend;

#[path = "cleanup/batch.rs"]
mod batch;

#[path = "cleanup/dependencies.rs"]
mod dependencies;

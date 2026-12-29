//! Real Git checkouts, a private catalog, and no checkpoint store.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::{parse_json_bytes, JsonValue as Value};
use checkpoint_testdir::TestDir;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use ws_sandbox::{get, git, int, snapshot, text, BIN};

struct World {
    base: TestDir,
    main: PathBuf,
    tree: PathBuf,
}

impl World {
    fn new() -> Self {
        let base = TestDir::new("agent");
        let main = base.join("main project");
        let tree = base.join("work 'one'");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        fs::write(main.join("tracked"), "base").unwrap();
        fs::write(main.join(".gitignore"), ".env\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", "base"]);
        git(
            &main,
            &["worktree", "add", "-qb", "topic", tree.to_str().unwrap()],
        );
        git(&main, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let w = Self { base, main, tree };
        w.run(&["projects", "add", "."], 0);
        w
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&self.main)
            .env("HOME", &*self.base)
            .env("XDG_STATE_HOME", self.base.join("state"))
            .env_remove("CKPT_AGENT_SESSION")
            .env_remove("CKPT_SUDO_SCAN")
            .args(args);
        cmd
    }

    fn run(&self, args: &[&str], code: i32) -> Value {
        run(self.cmd(args), code)
    }

    fn target(&self) -> PathBuf {
        let parent = self.base.join("Cargo targets");
        let target = parent.join("dedicated");
        fs::create_dir_all(&target).unwrap();
        self.run(&["builds", "add", ".", parent.to_str().unwrap()], 0);
        target
    }
}

fn run(mut cmd: Command, code: i32) -> Value {
    let out = cmd.arg("--json").output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{cmd:?}: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_json_bytes(&out.stdout).unwrap()
}
fn rows<'a>(doc: &'a Value, key: &str) -> &'a [Value] {
    get(doc, &[key]).as_array().unwrap()
}
fn id(doc: &Value) -> &str {
    text(doc, &["session", "session_id"])
}
fn active(doc: &Value) -> bool {
    text(doc, &["session", "state"]) == "active"
}

#[test]
fn linked_session_reports_changes_and_never_modifies_the_checkout_or_index() {
    let w = World::new();
    let tree = w.tree.to_str().unwrap();
    fs::write(w.tree.join("tracked"), "edits").unwrap();
    fs::write(w.tree.join("new"), "untracked").unwrap();
    fs::write(w.tree.join(".env"), "ignored").unwrap();
    let index = git(
        &w.tree,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    );
    let before_index = fs::read(index.trim()).unwrap();
    let before = (snapshot(&w.main), snapshot(&w.tree));
    let start = w.run(
        &[
            "agent",
            "start",
            "--agent",
            "worker 7",
            "--task",
            "quiet draft",
            tree,
        ],
        0,
    );
    assert!(active(&start));
    assert_eq!(text(&start, &["session", "checkout"]), tree);
    assert_eq!(
        text(&start, &["session", "project"]),
        w.main.to_str().unwrap()
    );
    assert_eq!(text(&start, &["session", "agent"]), "worker 7");
    assert_eq!(text(&start, &["session", "task"]), "quiet draft");
    assert_eq!(
        text(&start, &["session", "head"]),
        text(&start, &["git", "head"])
    );
    assert_eq!(text(&start, &["env", "CKPT_AGENT_SESSION"]), id(&start));
    assert_eq!(int(&start, &["git", "modified"]), 1);
    assert_eq!(int(&start, &["git", "untracked"]), 1);
    assert_eq!(rows(&start, "finish_argv")[3].as_str(), Some(id(&start)));
    w.run(&["agent", "status"], 1);
    let mut status = w.cmd(&["agent", "status"]);
    status.current_dir(&w.tree);
    assert_eq!(id(&run(status, 0)), id(&start));
    let end = w.run(&["agent", "finish", id(&start)], 0);
    assert!(!active(&end));
    assert_eq!(text(&end, &["cleanup_review", "state"]), "preserve");
    assert_eq!(
        get(&end, &["cleanup_review", "head_changed"]),
        &false.into()
    );
    assert_eq!(
        get(&end, &["cleanup_review", "outstanding"])
            .as_array()
            .unwrap(),
        &[Value::from("modified"), Value::from("untracked")]
    );
    assert_eq!(int(&end, &["actions", "linked"]), 0);
    assert_eq!(int(&end, &["actions", "pending"]), 0);
    assert!(!w.base.join("state/ckpt/actions").exists());
    assert!(!w.main.join(".checkpoints").exists());
    assert_eq!(
        get(&end, &["session"]),
        get(&w.run(&["agent", "finish", id(&start)], 0), &["session"])
    );
    assert_eq!(before_index, fs::read(index.trim()).unwrap());
    assert_eq!(before, (snapshot(&w.main), snapshot(&w.tree)));
}

#[test]
fn finish_needs_explicit_ownership_and_retries_cannot_release_a_reused_path() {
    let w = World::new();
    let start = w.run(&["agent", "start", "--task", "original"], 0);
    w.run(&["agent", "finish"], 2);
    assert!(!w
        .cmd(&["agent", "finish"])
        .stdin(Stdio::null())
        .output()
        .unwrap()
        .status
        .success());
    w.run(&["agent", "start", "--task", "duplicate"], 1);
    let mut finish = w.cmd(&["agent", "finish"]);
    finish.env("CKPT_AGENT_SESSION", id(&start));
    assert!(!active(&run(finish, 0)));
    let next = w.run(&["agent", "start", "--task", "replacement"], 0);
    assert_ne!(id(&start), id(&next));
    w.run(&["agent", "finish", id(&start)], 1);
    let mut stale = w.cmd(&["agent", "finish"]);
    stale.env("CKPT_AGENT_SESSION", id(&start));
    run(stale, 1);
    let current = w.run(&["agent", "status"], 0);
    assert!(active(&current));
    assert_eq!(id(&current), id(&next));
    assert_eq!(rows(&w.run(&["agent", "list"], 0), "sessions").len(), 1);
}

#[test]
fn a_session_and_its_optional_build_claim_are_one_transaction() {
    let w = World::new();
    let path = w.target();
    let target = path.to_str().unwrap();
    let tree = w.tree.to_str().unwrap();
    fs::write(path.join("artifacts"), "build output").unwrap();
    let before = snapshot(&path);
    let start = w.run(
        &[
            "agent", "start", "--task", "compile", "--target", target, tree,
        ],
        0,
    );
    assert_eq!(text(&start, &["env", "CARGO_TARGET_DIR"]), target);
    let claim = text(&start, &["session", "claim_id"]);
    let list = w.run(&["builds", "list"], 0);
    assert_eq!(text(&rows(&list, "claims")[0], &["claim_id"]), claim);
    w.run(&["builds", "release", claim], 1);
    w.run(
        &["agent", "start", "--task", "competing", "--target", target],
        1,
    );
    assert_eq!(rows(&w.run(&["agent", "list"], 0), "sessions").len(), 1);
    let end = w.run(&["agent", "finish", id(&start)], 0);
    assert!(!active(&end));
    let list = w.run(&["builds", "list"], 0);
    assert!(get(&rows(&list, "claims")[0], &["released_at"])
        .as_str()
        .is_some());
    assert_eq!(snapshot(&path), before);
    // The second session uses a different checkout. Only an empty
    // target may cross that boundary, even after an explicit release.
    fs::remove_file(path.join("artifacts")).unwrap();
    let empty = snapshot(&path);
    let other = w.run(
        &[
            "agent",
            "start",
            "--task",
            "another user",
            "--target",
            target,
        ],
        0,
    );
    assert_ne!(text(&other, &["session", "claim_id"]), claim);
    w.run(&["agent", "finish", id(&start)], 0);
    assert!(get(
        &rows(&w.run(&["builds", "list"], 0), "claims")[0],
        &["released_at"]
    )
    .is_null());
    assert_eq!(snapshot(&path), empty);
}

#[test]
fn bad_arguments_or_an_unavailable_tree_do_not_leave_reservations() {
    let w = World::new();
    for args in [
        &["agent", "start"][..],
        &["agent", "start", "--task", "  "],
        &["agent", "start", "--task", "bad\ntext"],
        &["agent", "list", "--agent", "other"],
        &["agent", "start", "--task", "task", "--json", "--", "id"],
    ] {
        w.run(args, 2);
    }
    let link = w.base.join("link");
    std::os::unix::fs::symlink(&w.tree, &link).unwrap();
    w.run(
        &["agent", "start", "--task", "link", link.to_str().unwrap()],
        1,
    );
    let lock = fs::File::open(&w.main).unwrap();
    lock.lock().unwrap();
    w.run(&["agent", "start", "--task", "locked"], 1);
    drop(lock);
    w.run(&["projects", "remove", "."], 0);
    w.run(&["agent", "start", "--task", "unregistered"], 1);
    assert!(rows(&w.run(&["agent", "list"], 0), "sessions").is_empty());
}

#[test]
fn a_moved_tree_stays_owned_and_can_be_closed_by_id() {
    let w = World::new();
    let tree = w.tree.to_str().unwrap();
    let start = w.run(&["agent", "start", "--task", "mover", tree], 0);
    let moved = w.base.join("moved");
    git(
        &w.main,
        &["worktree", "move", tree, moved.to_str().unwrap()],
    );
    fs::create_dir(&w.tree).unwrap();
    fs::write(w.tree.join("new"), "other checkout").unwrap();
    assert_claimed(&plan(&w));
    let status = w.run(&["agent", "status", id(&start)], 0);
    assert!(get(&status, &["git"]).is_null());
    w.run(
        &["agent", "start", "--task", "moved", moved.to_str().unwrap()],
        1,
    );
    assert!(!active(&w.run(&["agent", "finish", id(&start)], 0)));
    assert!(w.tree.join("new").is_file());
}

fn plan(w: &World) -> Value {
    let output = w
        .cmd(&["cleanup", "plan", "--idle", "0s", "--json"])
        .output()
        .unwrap();
    assert!(matches!(output.status.code(), Some(0 | 3)), "{output:?}");
    parse_json_bytes(&output.stdout).unwrap()
}

fn assert_claimed(plan: &Value) {
    let tree = &rows(plan, "worktrees")[0];
    assert!(
        rows(tree, "reasons")
            .iter()
            .any(|r| text(r, &["code"]) == "cleanup/claimed"),
        "{tree:?}"
    );
    assert!(get(tree, &["selection"]).is_null());
    assert!(tree.as_object().unwrap().get("apply_argv").is_none());
}

#[test]
fn a_session_alone_blocks_cleanup_and_finish_invalidates_earlier_plans() {
    let w = World::new();
    let before = plan(&w);
    let start = w.run(
        &[
            "agent",
            "start",
            "--task",
            "private draft",
            w.tree.to_str().unwrap(),
        ],
        0,
    );
    let during = plan(&w);
    assert_claimed(&during);
    assert!(!format!("{during:?}").contains("private draft"));
    assert!(!format!("{during:?}").contains(id(&start)));
    w.run(&["agent", "finish", id(&start)], 0);
    let after = plan(&w);
    let tree = &rows(&before, "worktrees")[0];
    if rows(tree, "reasons")
        .iter()
        .any(|r| text(r, &["code"]) == "stale/process-unreadable")
    {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    assert_ne!(
        text(tree, &["selection"]),
        text(&rows(&after, "worktrees")[0], &["selection"])
    );
    let argv: Vec<_> = rows(tree, "apply_argv")
        .iter()
        .skip(1)
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(text(&w.run(&argv, 1), &["code"]), "cleanup/changed");
    assert!(w.tree.join("tracked").is_file());
}

#[test]
fn simultaneous_starts_share_one_winner_and_one_claim() {
    let w = World::new();
    let target = w.target();
    let launch = |name| {
        w.cmd(&[
            "agent",
            "start",
            "--task",
            name,
            "--target",
            target.to_str().unwrap(),
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
    };
    let a = launch("first");
    let b = launch("second");
    let outputs = [a.wait_with_output().unwrap(), b.wait_with_output().unwrap()];
    let mut result = outputs
        .iter()
        .map(|out| out.status.code().unwrap())
        .collect::<Vec<_>>();
    result.sort_unstable();
    assert_eq!(result, [0, 1]);
    let winner = outputs.iter().find(|out| out.status.success()).unwrap();
    let start = parse_json_bytes(&winner.stdout).unwrap();
    let list = w.run(&["agent", "list"], 0);
    let sessions = rows(&list, "sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(text(&sessions[0], &["session_id"]), id(&start));
    let builds = w.run(&["builds", "list"], 0);
    let claims = rows(&builds, "claims");
    assert_eq!(claims.len(), 1);
    assert_eq!(
        text(&claims[0], &["claim_id"]),
        text(&start, &["session", "claim_id"])
    );
}

#[test]
fn guide_is_read_only_before_install_registration_or_git() {
    let home = TestDir::new("agent-guide");
    let invoke = || {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&*home)
            .env_clear()
            .env("HOME", &*home)
            .env("PATH", "")
            .arg("agent");
        cmd
    };
    let guide = include_str!("../../../skills/checkpoints/SKILL.md");
    let out = invoke().output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, guide.as_bytes());
    let doc = run(invoke(), 0);
    assert_eq!(text(&doc, &["action"]), "guide");
    assert_eq!(text(&doc, &["instructions"]), guide);
    assert!(std::path::Path::new(text(&doc, &["executable"])).is_absolute());
    for flags in [&["--task", "test"][..], &["--", "start"]] {
        let out = invoke().args(flags).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
    assert_eq!(fs::read_dir(&*home).unwrap().count(), 0);
}

#[test]
fn portable_handoff_runs_returned_arguments_from_another_directory() {
    let w = World::new();
    // The tool is outside the checkout, the agent starts inside a linked
    // tree, and its next shell opens in a third directory.
    let tools = w.base.join("tools 'one'");
    fs::create_dir(&tools).unwrap();
    let binary = tools.join("ckpt");
    fs::copy(BIN, &binary).unwrap();
    let state = w.base.join("new account");
    let cmd = |args: &[&str], dir: &std::path::Path| {
        let mut command = Command::new(&binary);
        command
            .current_dir(dir)
            .env("HOME", &*w.base)
            .env("XDG_STATE_HOME", &state)
            .env_remove("CKPT_AGENT_SESSION")
            .env_remove("CKPT_SUDO_SCAN")
            .args(args);
        command
    };
    for n in [1, 0] {
        let registered = run(cmd(&["projects", "add", "."], &w.tree), 0);
        assert_eq!(int(&registered, &["changed"]), n);
    }
    let start = run(cmd(&["agent", "start", "--task", "test"], &w.tree), 0);
    let follow = |doc: &Value, key: &str| {
        let args = rows(doc, key)
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(args[0], binary.to_str().unwrap());
        assert_eq!(args.last(), Some(&"--json"));
        let out = cmd(&args[1..], &w.base).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        parse_json_bytes(&out.stdout).unwrap()
    };
    let status = follow(&start, "status_argv");
    assert!(active(&status));
    assert_eq!(id(&status), id(&start));
    let finished = follow(&status, "finish_argv");
    assert!(!active(&finished));
    assert_eq!(id(&finished), id(&start));
    assert_eq!(rows(&finished, "plan_argv")[0].as_str(), binary.to_str());
}

#[test]
fn handoff_is_read_only_and_never_attributes_a_replacement_checkout_to_the_old_job() {
    let w = World::new();
    let start = w.run(
        &[
            "agent",
            "start",
            "--task",
            "draft",
            w.tree.to_str().unwrap(),
        ],
        0,
    );
    let before = snapshot(&w.base);
    let check = w.run(&["agent", "handoff", id(&start)], 0);
    assert_eq!(int(&check, &["actions", "linked"]), 0);
    assert_eq!(text(&check, &["cleanup_review", "state"]), "active");
    assert_eq!(snapshot(&w.base), before);
    fs::rename(&w.tree, w.base.join("moved")).unwrap();
    fs::create_dir(&w.tree).unwrap();
    let report = w.run(&["agent", "handoff", id(&start)], 3);
    assert!(get(&report, &["workspace"]).is_null());
    assert!(get(&report, &["git"]).is_null());
    assert_eq!(get(&report, &["checkout_current"]), &false.into());
    assert_eq!(text(&report, &["session", "state"]), "active");
    assert!(!report.as_object().unwrap().contains_key("plan_argv"));
    let end = w.run(&["agent", "finish", id(&start)], 0);
    assert_eq!(text(&end, &["cleanup_review", "state"]), "unknown");
    assert_eq!(get(&end, &["incomplete"]), &true.into());
    assert!(get(&end, &["git"]).is_null());
    assert!(!end.as_object().unwrap().contains_key("plan_argv"));
}

#[test]
fn finish_points_out_head_movement_and_unpublished_work_without_releasing_a_workspace() {
    let w = World::new();
    let start = w.run(
        &[
            "agent",
            "start",
            "--task",
            "commit",
            w.tree.to_str().unwrap(),
        ],
        0,
    );
    fs::write(w.tree.join("tracked"), "work").unwrap();
    git(&w.tree, &["commit", "-qam", "work"]);
    let end = w.run(&["agent", "finish", id(&start)], 0);
    assert_eq!(get(&end, &["cleanup_review", "head_changed"]), &true.into());
    assert_eq!(
        get(&end, &["cleanup_review", "outstanding"])
            .as_array()
            .unwrap(),
        &[Value::from("local_commits")]
    );
    assert_eq!(text(&end, &["workspace", "ownership"]), "external");
    assert!(get(&end, &["workspace", "released_at"]).is_null());
    let check = w.run(&["agent", "handoff", id(&start)], 0);
    assert_eq!(
        get(&check, &["cleanup_review"]),
        get(&end, &["cleanup_review"])
    );
}

#[test]
fn finish_surfaces_an_unpaired_capture_without_finishing_it() {
    let w = World::new();
    let start = w.run(
        &["agent", "start", "--task", "work", w.tree.to_str().unwrap()],
        0,
    );
    let mut begin = w.cmd(&["action", "start", "--task", "private label"]);
    begin
        .current_dir(&w.tree)
        .env("CKPT_AGENT_SESSION", id(&start));
    let before = run(begin, 0);
    let end = w.run(&["agent", "finish", id(&start)], 0);
    assert_eq!(text(&end, &["cleanup_review", "state"]), "preserve");
    assert_eq!(int(&end, &["actions", "before_only"]), 1);
    assert_eq!(int(&end, &["actions", "pending"]), 1);
    assert!(!format!("{end:?}").contains("private label"));
    let recent = &rows(get(&end, &["actions"]), "recent")[0];
    assert_eq!(text(recent, &["id"]), text(&before, &["id"]));
    assert_eq!(text(recent, &["before"]), text(&before, &["before"]));
    assert!(get(recent, &["after"]).is_null());
    assert_eq!(text(recent, &["state"]), "pending");
}

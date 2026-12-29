//! Linux agent runner. Each job has a fresh private account and linked checkout.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::{parse_json_bytes, JsonValue as Value};
use checkpoint_testdir::TestDir;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use ws_sandbox::{get, git, int, text, BIN};

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}
fn rows<'a>(doc: &'a Value, name: &str) -> &'a [Value] {
    get(doc, &[name]).as_array().unwrap()
}
fn receipt(out: &Output, code: i32) -> Value {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    parse_json_bytes(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
}

struct Job {
    base: TestDir,
    main: PathBuf,
    tree: PathBuf,
}

impl Job {
    fn new() -> Self {
        let base = TestDir::new("agent-run");
        let main = base.join("main project");
        let tree = base.join("linked 'tree'");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-qb", "main"]);
        fs::write(main.join("file"), "base").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", "base"]);
        git(&main, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&main, &["worktree", "add", "-qb", "topic", s(&tree)]);
        Self { base, main, tree }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .current_dir(&self.tree)
            .env("HOME", &*self.base)
            .env("XDG_STATE_HOME", self.base.join("state"))
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("CKPT_AGENT_SESSION")
            .env_remove("CKPT_SUDO_SCAN")
            .args(args);
        command
    }

    fn json(&self, args: &[&str], code: i32) -> Value {
        let (verb, rest) = args.split_first().unwrap();
        let output = self.cmd(&[verb, "--json"]).args(rest).output().unwrap();
        receipt(&output, code)
    }

    fn target(&self) -> PathBuf {
        let parent = self.base.join("Cargo targets");
        let target = parent.join("job 42");
        fs::create_dir_all(&target).unwrap();
        self.json(&["projects", "add", "."], 0);
        self.json(&["builds", "add", s(&self.main), s(&parent)], 0);
        target
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.cmd(&["agent", "run"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn reconcile(&self, id: &str) {
        let status = self.json(&["agent", "status", id], 0);
        assert_eq!(text(&status, &["session", "state"]), "active");
        assert_eq!(get(&status, &["runner_active"]), &false.into());
        assert_eq!(rows(&status, "finish_argv")[3].as_str(), Some(id));
        let finished = self.json(&["agent", "finish", id], 0);
        assert_eq!(text(&finished, &["session", "state"]), "finished");
    }
}

#[test]
fn first_run_registers_only_on_request_and_keeps_argv_and_streams_separate() {
    let w = Job::new();
    let sub = w.tree.join("sub dir");
    fs::create_dir(&sub).unwrap();
    for args in [
        &["agent", "run", "--register"][..],
        &["agent", "run", "--register", "--", ""],
        &["agent", "status", "--register"],
        &["agent", "run", "--register", ".", ".", "--", "true"],
        &["agent", "run", "--register", "--task", " ", "--", "true"],
    ] {
        w.json(args, 2);
    }
    w.json(&["agent", "run", "--", "touch", "should-not-run"], 1);
    assert!(!w.tree.join("should-not-run").exists());
    assert!(!w.base.join("state/ckpt/projects.json").exists());
    let private = "private $(touch injected) --json";
    let script = r#"
        printf 'stdout %s\n' "$1"
        printf 'stderr %s\n' "$CKPT_AGENT_SESSION" >&2
        pwd
        exit 17
    "#;
    let out = w
        .cmd(&[
            "agent",
            "run",
            "--json",
            "--register",
            "--",
            "sh",
            "-c",
            script,
            "sh",
            private,
        ])
        .current_dir(&sub)
        .output()
        .unwrap();
    let doc = receipt(&out, 17);
    assert_eq!(text(&doc, &["action"]), "run");
    assert_eq!(get(&doc, &["registered"]), &true.into());
    assert_eq!(text(&doc, &["session", "task"]), "Wrapped command");
    assert_eq!(text(&doc, &["session", "checkout"]), s(&w.tree));
    assert_eq!(text(&doc, &["session", "project"]), s(&w.main));
    assert_eq!(text(&doc, &["session", "state"]), "finished");
    assert_eq!(int(&doc, &["exit_code"]), 17);
    assert_eq!(text(&doc, &["cleanup_review", "state"]), "review");
    assert_eq!(int(&doc, &["actions", "linked"]), 0);
    assert_eq!(get(&doc, &["release_pending"]), &false.into());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains(private) && stderr.contains(s(&sub)),
        "{stderr}"
    );
    assert!(stderr.contains(text(&doc, &["session", "session_id"])));
    assert!(!format!("{doc:?}").contains("injected"));
    assert!(!fs::read_to_string(w.base.join("state/ckpt/builds.json"))
        .unwrap()
        .contains("injected"));
    assert!(!sub.join("injected").exists());
    let second = w
        .cmd(&["agent", "run", "--register", s(&sub), "--", "pwd"])
        .current_dir(&*w.base)
        .output()
        .unwrap();
    assert!(second.status.success(), "{second:?}");
    assert!(second.stderr.is_empty(), "{second:?}");
    assert_eq!(
        String::from_utf8(second.stdout).unwrap(),
        format!("{}\n", s(&sub))
    );
    assert_eq!(rows(&w.json(&["projects", "list"], 0), "projects").len(), 1);
}

#[test]
fn a_portable_child_can_find_its_runner_without_path_or_an_install() {
    let w = Job::new();
    let output = w
        .cmd(&[
            "agent",
            "run",
            "--register",
            "--",
            "/bin/sh",
            "-c",
            r#"exec "$CKPT_AGENT_BIN" agent status --json"#,
        ])
        .env("CKPT_AGENT_BIN", "unused")
        .output()
        .unwrap();
    let status = receipt(&output, 0);
    assert_eq!(text(&status, &["session", "state"]), "active");
    assert_eq!(get(&status, &["runner_active"]), &true.into());
    assert_eq!(text(&status, &["session", "checkout"]), s(&w.tree));
    let state = fs::read(w.base.join("state/ckpt/builds.json")).unwrap();
    assert_eq!(int(&parse_json_bytes(&state).unwrap(), &["schema"]), 3);
}

#[test]
fn a_runner_holds_both_reservations_until_the_command_finishes() {
    let w = Job::new();
    let target = w.target();
    let script = r#"
        if "$1" agent finish --json >/dev/null 2>&1; then exit 42; fi
        printf '%s\n%s\n' "$CKPT_AGENT_SESSION" "$CARGO_TARGET_DIR"
        read -r line
        echo "$line"
    "#;
    let mut runner = w.spawn(&[
        "--agent",
        "tester",
        "--task",
        "fixture",
        "--target",
        s(&target),
        "--",
        "sh",
        "-c",
        script,
        "sh",
        BIN,
    ]);
    let mut output = BufReader::new(runner.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let id = line.trim();
    assert!(id.starts_with("agent-"), "{line:?}");
    let mut dir = String::new();
    output.read_line(&mut dir).unwrap();
    assert_eq!(dir.trim(), s(&target));
    let status = w.json(&["agent", "status", id], 0);
    assert_eq!(text(&status, &["session", "agent"]), "tester");
    assert_eq!(text(&status, &["session", "task"]), "fixture");
    assert_eq!(get(&status, &["runner_active"]), &true.into());
    assert!(status.as_object().unwrap().get("finish_argv").is_none());
    let claim = text(&status, &["session", "claim_id"]);
    let refused = w.json(&["agent", "finish", id], 1);
    assert_eq!(text(&refused, &["code"]), "agent/running");
    w.json(&["builds", "release", claim], 1);
    w.json(&["agent", "run", "--", "touch", "contender"], 1);
    assert!(!w.tree.join("contender").exists());
    let plan = w
        .cmd(&["cleanup", "plan", "--idle", "0s", "--json"])
        .output()
        .unwrap();
    assert!(matches!(plan.status.code(), Some(0 | 3)), "{plan:?}");
    let doc = parse_json_bytes(&plan.stdout).unwrap();
    let tree = &rows(&doc, "worktrees")[0];
    assert!(rows(tree, "reasons")
        .iter()
        .any(|r| text(r, &["code"]) == "cleanup/claimed"));
    assert!(get(tree, &["selection"]).is_null());
    writeln!(runner.stdin.take().unwrap(), "resumed").unwrap();
    let done = runner.wait_with_output().unwrap();
    assert!(done.status.success(), "{done:?}");
    let mut rest = String::new();
    output.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "resumed\n");
    let status = w.json(&["agent", "status", id], 0);
    assert_eq!(text(&status, &["session", "state"]), "finished");
    let builds = w.json(&["builds", "list"], 0);
    let released = &rows(&builds, "claims")[0];
    assert_eq!(text(released, &["claim_id"]), claim);
    assert!(!get(released, &["released_at"]).is_null());
}

#[test]
fn spawn_failure_preserves_the_previous_handoff() {
    let w = Job::new();
    let target = w.target();
    let first = w.json(&["builds", "claim", ".", s(&target), "previous"], 0);
    w.json(
        &["builds", "release", text(&first, &["claim", "claim_id"])],
        0,
    );
    let prior = w.json(&["builds", "list"], 0);
    w.json(
        &[
            "agent",
            "run",
            "--target",
            s(&target),
            "--",
            "./missing-program",
        ],
        1,
    );
    assert_eq!(w.json(&["builds", "list"], 0), prior);
    let list = w.json(&["agent", "list"], 0);
    assert!(rows(&list, "sessions")
        .iter()
        .all(|r| text(r, &["state"]) != "active"));
}

#[test]
fn signaled_command_retains_the_session_for_reconciliation() {
    let w = Job::new();
    let doc = w.json(
        &[
            "agent",
            "run",
            "--register",
            "--",
            "sh",
            "-c",
            "kill -TERM $$",
        ],
        143,
    );
    assert_eq!(int(&doc, &["exit_code"]), 143);
    assert_eq!(text(&doc, &["cleanup_review", "state"]), "active");
    assert_eq!(get(&doc, &["release_pending"]), &true.into());
    w.reconcile(text(&doc, &["session", "session_id"]));
}

#[test]
fn killing_the_runner_does_not_release_the_session_or_build() {
    let w = Job::new();
    let target = w.target();
    let mut runner = w.spawn(&[
        "--target",
        s(&target),
        "--",
        "sh",
        "-c",
        r#"echo "$CKPT_AGENT_SESSION"; read -r line; echo done"#,
    ]);
    let mut output = BufReader::new(runner.stdout.take().unwrap());
    let mut id = String::new();
    output.read_line(&mut id).unwrap();
    assert!(id.starts_with("agent-"));
    runner.kill().unwrap();
    runner.wait().unwrap(); // closes stdin, so the surviving child can finish
    let mut rest = String::new();
    output.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "done\n");
    let list = w.json(&["builds", "list"], 0);
    assert!(get(&rows(&list, "claims")[0], &["released_at"]).is_null());
    w.reconcile(id.trim());
    let list = w.json(&["builds", "list"], 0);
    assert!(!get(&rows(&list, "claims")[0], &["released_at"]).is_null());
}

#[test]
fn a_background_writer_surviving_the_command_keeps_ownership_without_hanging() {
    let w = Job::new();
    // The background shell keeps an explicit copy of stdin even when sh
    // gives asynchronous commands /dev/null. Dropping it always allows exit.
    let mut runner = w.spawn(&[
        "--register",
        "--json",
        "--",
        "sh",
        "-c",
        "exec 3<&0; (read line <&3; echo done >&2) & exit 0",
    ]);
    let input = runner.stdin.take().unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while runner.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < until,
            "runner waited for a detached descendant"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(input);
    let out = runner.wait_with_output().unwrap();
    let doc = receipt(&out, 0);
    assert!(String::from_utf8_lossy(&out.stderr).contains("done"));
    assert_eq!(get(&doc, &["release_pending"]), &true.into());
    w.reconcile(text(&doc, &["session", "session_id"]));
}

#[test]
fn replaced_target_blocks_automatic_release_even_after_success() {
    let w = Job::new();
    let target = w.target();
    let doc = w.json(
        &[
            "agent",
            "run",
            "--target",
            s(&target),
            "--",
            "sh",
            "-ec",
            r#"mv "$CARGO_TARGET_DIR" "$CARGO_TARGET_DIR.old"; mkdir "$CARGO_TARGET_DIR""#,
        ],
        0,
    );
    assert_eq!(get(&doc, &["release_pending"]), &true.into());
    assert!(get(&doc, &["git"]).is_null());
    let builds = w.json(&["builds", "list"], 0);
    assert!(get(&rows(&builds, "claims")[0], &["released_at"]).is_null());
    w.reconcile(text(&doc, &["session", "session_id"]));
}

#[test]
fn runner_handoff_connects_only_explicit_captures_for_this_checkout() {
    let w = Job::new();
    let target = w.target();
    let script = r#"
        set -eu
        "$CKPT_AGENT_BIN" action run -- sh -c 'echo changed > file'
        "$CKPT_AGENT_BIN" action run --root "$1" -- true
        "$CKPT_AGENT_BIN" agent handoff --json > "$2"
    "#;
    let inside = w.base.join("inside");
    let result = w.json(
        &[
            "agent",
            "run",
            "--task",
            "private task",
            "--target",
            s(&target),
            "--",
            "sh",
            "-c",
            script,
            "sh",
            s(&w.main),
            s(&inside),
        ],
        0,
    );
    let before = parse_json_bytes(&fs::read(inside).unwrap()).unwrap();
    assert_eq!(text(&before, &["build_claim"]), "held");
    assert_eq!(text(&before, &["workspace", "ownership"]), "external");
    assert_eq!(text(&before, &["session", "state"]), "active");
    assert_eq!(int(&before, &["actions", "linked"]), 1);
    assert!(!format!("{before:?}").contains("private task"));
    let id = text(&result, &["session", "session_id"]);
    let argv = rows(&result, "handoff_argv")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(argv[1..], ["agent", "handoff", id, "--json"]);
    let after = w.json(&["agent", "handoff", id], 0);
    assert_eq!(text(&after, &["session", "state"]), "finished");
    assert_eq!(text(&after, &["build_claim"]), "released");
    assert!(get(&after, &["workspace", "released_at"]).is_null());
    assert_eq!(get(&after, &["actions"]), get(&before, &["actions"]));
    assert_eq!(get(&after, &["actions"]), get(&result, &["actions"]));
    assert_eq!(text(&result, &["build_claim"]), "released");
    assert_eq!(text(&result, &["cleanup_review", "state"]), "preserve");
    assert_eq!(int(&result, &["actions", "before_only"]), 0);
    assert_eq!(int(&result, &["git", "modified"]), 1);
    let other = w.json(&["action", "history", "--root", s(&w.main)], 0);
    assert!(get(&rows(&other, "actions")[0], &["session_key"]).is_null());
    assert_eq!(fs::read(w.tree.join("file")).unwrap(), b"changed\n");
    assert!(!w.main.join(".checkpoints").exists());
}

#[test]
fn a_busy_action_history_cannot_change_the_child_status_or_look_like_zero_captures() {
    let w = Job::new();
    w.json(&["action", "run", "--", "true"], 0);
    let path = w
        .base
        .join("state/ckpt/actions")
        .join(checkpoint_format::sha256_hex(s(&w.tree).as_bytes()));
    let held = fs::File::open(path).unwrap();
    held.try_lock().unwrap();
    let result = w.json(
        &["agent", "run", "--register", "--", "sh", "-c", "exit 23"],
        23,
    );
    assert_eq!(int(&result, &["exit_code"]), 23);
    assert_eq!(get(&result, &["release_pending"]), &false.into());
    assert_eq!(get(&result, &["incomplete"]), &true.into());
    assert_eq!(text(&result, &["cleanup_review", "state"]), "unknown");
    assert!(get(&result, &["actions"]).is_null());
}

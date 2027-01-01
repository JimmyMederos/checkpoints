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
fn a_failed_catalog_finish_keeps_the_child_status_and_reports_pending_release() {
    for code in [0, 23] {
        let w = Job::new();
        let out = w
            .cmd(&[
                "agent",
                "run",
                "--register",
                "--json",
                "--",
                "sh",
                "-ec",
                r#"cd "$XDG_STATE_HOME/ckpt"
               mv builds.json held.json
               exit "$1""#,
                "test",
                &code.to_string(),
            ])
            .output()
            .unwrap();
        let doc = receipt(&out, code);
        assert_eq!(int(&doc, &["exit_code"]), i64::from(code));
        assert_eq!(get(&doc, &["release_pending"]), &true.into());
        assert!(text(&doc, &["pending_reason"]).contains("release"));
        assert_eq!(get(&doc, &["incomplete"]), &true.into());
        assert_eq!(text(&doc, &["cleanup_review", "state"]), "unknown");
        let id = text(&doc, &["session", "session_id"]);
        assert!(String::from_utf8_lossy(&out.stderr).contains(id));
        let dir = w.base.join("state/ckpt");
        fs::rename(dir.join("held.json"), dir.join("builds.json")).unwrap();
        w.reconcile(id);
    }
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

#[test]
fn handoff_can_verify_one_recorded_file_without_disclosing_or_restoring_it() {
    let w = Job::new();
    let sub = w.tree.join("sub dir");
    fs::create_dir(&sub).unwrap();
    let note = w.tree.join("my note");
    fs::write(&note, "a unique draft").unwrap();
    fs::write(w.tree.join(".env"), "private").unwrap();
    fs::write(w.tree.join("file"), "staged").unwrap();
    git(&w.tree, &["add", "file"]);
    fs::write(w.tree.join("file"), "working").unwrap();
    let index = w
        .tree
        .join(git(&w.tree, &["rev-parse", "--git-path", "index"]).trim());
    let staged = fs::read(&index).unwrap();
    let preview = w.json(&["action", "preview"], 0);
    assert!(rows(&preview, "included").contains(&"my note".into()));
    assert!(rows(&preview, "excluded")
        .iter()
        .any(|x| text(x, &["path"]) == ".env"));
    assert!(!w.base.join("state/ckpt/actions").exists());

    let result = w
        .cmd(&[
            "agent",
            "run",
            "--register",
            "--record",
            "--json",
            s(&sub),
            "--",
            "sh",
            "-ec",
            r#"test -n "$CKPT_AGENT_RECORDING"
            echo captured
            rm "../my note" ../.env
            printf revised > ../file
            exit 17"#,
        ])
        .output()
        .unwrap();
    let doc = receipt(&result, 17);
    assert_eq!(String::from_utf8(result.stderr).unwrap(), "captured\n");
    assert_eq!(int(&doc, &["exit_code"]), 17);
    assert_eq!(get(&doc, &["release_pending"]), &false.into());
    assert_eq!(text(&doc, &["action_capture"]), "recorded");
    let id = text(&doc, &["session", "session_id"]);
    let action = text(&doc, &["recorded_action"]);
    let before = w.json(&["agent", "handoff", id, "--path", "my note"], 0);
    let file = get(&before, &["file_coverage"]);
    assert_eq!(text(file, &["state"]), "verified");
    assert_eq!(text(file, &["action_id"]), action);
    assert!(!format!("{before:?}").contains("a unique draft"));
    assert!(!note.exists());
    let argv = rows(file, "preview_argv")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>();
    let dest = w.base.join("recovered");
    let recovered = w
        .cmd(&argv[1..])
        .args(["--into", s(&dest), "--json"])
        .current_dir(&*w.base)
        .output()
        .unwrap();
    assert_eq!(text(&receipt(&recovered, 0), &["verification"]), "verified");
    assert_eq!(
        fs::read_to_string(dest.join("my note")).unwrap(),
        "a unique draft"
    );
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
    assert!(!note.exists());
    assert_eq!(fs::read_to_string(w.tree.join("file")).unwrap(), "revised");
    assert_eq!(fs::read(&index).unwrap(), staged);

    // New rules do not retroactively change the save.
    fs::write(w.tree.join(".ckptignore"), "my note\nabsent\n").unwrap();
    for (path, state) in [
        ("my note", "verified"),
        (".env", "excluded"),
        (".git/index", "excluded"),
        ("absent", "absent"),
    ] {
        let h = w.json(&["agent", "handoff", id, "--path", path], 0);
        assert_eq!(text(&h, &["file_coverage", "state"]), state);
        let shown = w
            .cmd(&["agent", "handoff", id, "--path", path])
            .output()
            .unwrap();
        let text = String::from_utf8(shown.stdout).unwrap();
        assert!(text.to_lowercase().contains(state), "{text}");
        assert!(!text.contains("a unique draft"));
    }
}

#[test]
fn handoff_recognizes_directories_and_link_ancestors_in_the_before_save() {
    let w = Job::new();
    fs::create_dir(w.tree.join("src")).unwrap();
    fs::write(w.tree.join("src/a"), "draft").unwrap();
    std::os::unix::fs::symlink("src", w.tree.join("lnk")).unwrap();
    let done = w.json(
        &[
            "agent",
            "run",
            "--register",
            "--record",
            "--",
            "rm",
            "-r",
            "src",
            "lnk",
        ],
        0,
    );
    let id = text(&done, &["session", "session_id"]);
    for (path, state) in [
        ("src", "directory"),
        ("src/a", "verified"),
        ("lnk", "link"),
        ("lnk/a", "link"),
        ("lnk/other/path", "link"),
        ("sr", "absent"),
        ("lnk-other/a", "absent"),
    ] {
        let h = w.json(&["agent", "handoff", id, "--path", path], 0);
        let file = get(&h, &["file_coverage"]);
        assert_eq!(text(file, &["state"]), state, "{path}");
        assert_eq!(text(file, &["side"]), "before");
        assert_eq!(
            file.as_object().unwrap().get("preview_argv").is_some(),
            state == "verified"
        );
        if matches!(state, "directory" | "link") {
            let out = w
                .cmd(&["agent", "handoff", id, "--path", path])
                .output()
                .unwrap();
            assert!(out.status.success());
            let output = String::from_utf8(out.stdout).unwrap();
            assert!(output.contains(state), "{output}");
            assert!(!output.contains("--into"), "{output}");
        }
    }
}

#[test]
fn reservation_and_clean_handoff_do_not_imply_a_capture() {
    let w = Job::new();
    let start = w.json(&["agent", "start", "--register", "--task", "plain"], 0);
    assert_eq!(get(&start, &["session_saves_files"]), &false.into());
    let preview = rows(&start, "capture_preview_argv")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>();
    receipt(
        &w.cmd(&preview[1..]).current_dir(&*w.base).output().unwrap(),
        0,
    );
    w.json(
        &["agent", "finish", text(&start, &["session", "session_id"])],
        0,
    );
    fs::write(w.tree.join("note"), "draft").unwrap();
    let doc = w.json(&["agent", "run", "--", "rm", "note"], 0);
    assert_eq!(text(&doc, &["cleanup_review", "state"]), "review");
    assert_eq!(text(&doc, &["action_capture"]), "unrecorded");
    assert!(get(&doc, &["recorded_action"]).is_null());
    let id = text(&doc, &["session", "session_id"]);
    let h = w.json(&["agent", "handoff", id, "--path", "note"], 0);
    assert_eq!(text(&h, &["file_coverage", "state"]), "unrecorded");
    let shown = w
        .cmd(&["agent", "handoff", id, "--path", "note"])
        .output()
        .unwrap();
    assert!(String::from_utf8(shown.stdout)
        .unwrap()
        .contains("No action recorded"));
    assert!(!w.base.join("state/ckpt/actions").exists());
    w.json(&["agent", "handoff", id, "--path", "../file"], 2);
    w.json(&["agent", "start", "--task", "bad", "--record"], 2);
    w.json(&["agent", "run", "--path", "file", "--", "true"], 2);
}

#[test]
fn failed_final_capture_keeps_before_save_and_reservation_without_changing_child_status() {
    let w = Job::new();
    let doc = w.json(
        &[
            "agent",
            "run",
            "--register",
            "--record",
            "--",
            "sh",
            "-ec",
            "rm file; echo 'new-rule' >.ckptignore",
        ],
        0,
    );
    let id = text(&doc, &["session", "session_id"]);
    assert_eq!(get(&doc, &["release_pending"]), &true.into());
    assert_eq!(text(&doc, &["action_capture"]), "pending");
    assert_eq!(int(&doc, &["actions", "before_only"]), 1);
    let h = w.json(&["agent", "handoff", id, "--path", "file"], 0);
    assert_eq!(text(&h, &["file_coverage", "state"]), "verified");
    assert_eq!(text(&h, &["action_capture"]), "pending");
    w.json(
        &[
            "action",
            "abandon",
            text(&doc, &["recorded_action"]),
            "--yes",
        ],
        0,
    );
    let end = w.json(&["agent", "finish", id], 0);
    assert_eq!(text(&end, &["action_capture"]), "before_only");
}

#[test]
fn recording_setup_refusal_or_failed_spawn_cannot_leave_an_active_job() {
    let w = Job::new();
    let target = w.target();
    fs::write(w.tree.join(".ckptignore"), b"bad\0policy").unwrap();
    let rejected = w
        .cmd(&[
            "agent",
            "run",
            "--record",
            "--target",
            s(&target),
            "--",
            "touch",
            "started",
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(!w.tree.join("started").exists());
    fs::remove_file(w.tree.join(".ckptignore")).unwrap();
    let failed = w.json(
        &[
            "agent",
            "run",
            "--record",
            "--target",
            s(&target),
            "--",
            "./does-not-exist",
        ],
        1,
    );
    assert_eq!(text(&failed, &["code"]), "agent/spawn");
    assert_eq!(
        text(
            &rows(&w.json(&["action", "history"], 0), "actions")[0],
            &["state"]
        ),
        "abandoned"
    );
    assert!(rows(&w.json(&["agent", "list"], 0), "sessions").is_empty());
    assert!(rows(&w.json(&["builds", "list"], 0), "claims").is_empty());
}

#[test]
fn bad_saved_bytes_are_unknown_even_with_a_complete_receipt() {
    let w = Job::new();
    // Force a loose object so this test can damage just this file's copy.
    let bytes = vec![b'a'; 1_100_000];
    fs::write(w.tree.join("file"), &bytes).unwrap();
    let done = w.json(
        &["agent", "run", "--register", "--record", "--", "rm", "file"],
        0,
    );
    let id = text(&done, &["session", "session_id"]);
    let history = w.json(&["action", "history"], 0);
    let hash = checkpoint_format::sha256_hex(&bytes);
    let object = Path::new(text(&history, &["store"]))
        .join("objects")
        .join(&hash[..2])
        .join(hash);
    assert!(object.is_file());
    fs::write(object, vec![b'b'; bytes.len()]).unwrap();
    let report = w.json(&["agent", "handoff", id, "--path", "file"], 3);
    assert_eq!(text(&report, &["action_capture"]), "recorded");
    assert_eq!(text(&report, &["file_coverage", "state"]), "unknown");
    assert_eq!(text(&report, &["cleanup_review", "state"]), "unknown");
    assert_eq!(get(&report, &["incomplete"]), &true.into());
    assert!(!get(&report, &["file_coverage"])
        .as_object()
        .unwrap()
        .contains_key("preview_argv"));
}

#[test]
fn signal_during_a_recorded_job_keeps_a_verified_before_save_and_claim() {
    let w = Job::new();
    let target = w.target();
    let result = w.json(
        &[
            "agent",
            "run",
            "--record",
            "--target",
            s(&target),
            "--",
            "sh",
            "-c",
            "rm file; kill -TERM $$",
        ],
        143,
    );
    assert_eq!(int(&result, &["exit_code"]), 143);
    assert_eq!(text(&result, &["action_capture"]), "pending");
    assert_eq!(text(&result, &["build_claim"]), "held");
    let id = text(&result, &["session", "session_id"]);
    let report = w.json(&["agent", "handoff", id, "--path", "file"], 0);
    assert_eq!(text(&report, &["file_coverage", "state"]), "verified");
    assert_eq!(get(&report, &["session", "state"]), &"active".into());
}

//! Linux first run in an unregistered project. Even with the opt-in set,
//! the missing helper must stop the scan before it can invoke sudo.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::{parse_json, JsonValue as Value};
use checkpoint_testdir::TestDir;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use ws_sandbox::{get, git, int, snapshot, text, BIN};

fn project() -> TestDir {
    let root = TestDir::new("ckpt-diagnostics");
    let main = root.join("main project");
    fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    fs::write(main.join("tracked"), "hello\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "base"]);
    git(&main, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    root
}

fn command(root: &Path) -> Command {
    isolated(root, BIN)
}

fn isolated(root: &Path, program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(root)
        .env("HOME", root)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("CKPT_HOLDER_SCAN", root.join("missing/ckpt-holder-scan"))
        .env_remove("CKPT_SUDO_SCAN");
    cmd
}

fn run(cmd: &mut Command, code: i32) -> String {
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{cmd:?}\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

fn empty(cmd: &mut Command, code: i32) -> Value {
    let result = parse_json(&run(cmd.arg("--json"), code)).unwrap();
    assert!(get(&result, &["actions"]).as_array().unwrap().is_empty());
    assert_eq!(get(&result, &["incomplete"]).as_bool(), Some(code == 3));
    let doc = result.as_object().unwrap();
    assert!(!doc.contains_key("pick"));
    assert!(!doc.contains_key("apply_argv"));
    assert!(!doc.contains_key("stale"));
    result
}

#[test]
fn no_linked_trees_is_complete_but_an_unavailable_project_is_incomplete() {
    let root = project();
    let before = snapshot(&root);
    let good = ["cleanup", "recommend", "main project"];
    let complete = empty(command(&root).args(good), 0);
    assert_eq!(text(&complete, &["completeness"]), "complete");
    assert_eq!(int(&complete, &["counts", "trees"]), 0);
    assert_eq!(int(&complete, &["counts", "projects"]), 1);
    assert!(get(&complete, &["blockers"]).as_array().unwrap().is_empty());
    assert!(get(&complete, &["process_visibility", "helper_available"]).is_null());
    assert!(!complete
        .as_object()
        .unwrap()
        .contains_key("next_diagnostic_argv"));
    let screen = run(command(&root).args(good), 0);
    assert!(screen.starts_with("COMPLETE"));
    assert!(screen.contains("No recommended actions."));
    assert!(!screen.contains("setup-holder-scan"));

    let missing = ["cleanup", "recommend", "main project", "lost drive"];
    let partial = empty(command(&root).args(missing), 3);
    assert_eq!(text(&partial, &["completeness"]), "incomplete");
    assert_eq!(int(&partial, &["counts", "projects"]), 2);
    assert_eq!(int(&partial, &["counts", "unavailable_projects"]), 1);
    assert_eq!(int(&partial, &["counts", "incomplete_trees"]), 0);
    let issues = get(&partial, &["project_errors"]).as_array().unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(text(&issues[0], &["project"]), "lost drive");
    let argv = get(&partial, &["next_diagnostic_argv"]).as_array().unwrap();
    let args: Vec<_> = argv.iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(
        args,
        [
            "ckpt",
            "cleanup",
            "plan",
            root.join("main project").to_str().unwrap(),
            "lost drive"
        ]
    );
    run(command(&root).args(&args[1..]), 3);
    let screen = run(command(&root).args(missing), 3);
    assert!(screen.starts_with("INCOMPLETE"));
    assert!(screen.contains("lost drive"));
    assert!(!screen.contains("setup-holder-scan"));
    assert_eq!(snapshot(&root), before);
    assert!(!root.join("state").exists());
}

// Keep the child alive until the command returns. Closing stdin on drop also
// releases it if the test process disappears.
struct PrivateProcess(Child);

impl Drop for PrivateProcess {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

fn private_process(root: &Path) -> Option<PrivateProcess> {
    let process = Command::new("python3")
        .current_dir(root)
        .args([
            "-I",
            "-c",
            concat!(
                "import ctypes, sys\n",
                "assert ctypes.CDLL(None).prctl(4,0,0,0,0) == 0\n", // PR_SET_DUMPABLE
                "print('ready', flush=True)\n",
                "sys.stdin.read(1)\n",
            ),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn();
    let mut child = match process {
        Ok(child) => PrivateProcess(child),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("SKIPPED: no python3 to create a private process");
            return None;
        }
        Err(e) => panic!("{e}"),
    };
    let mut ready = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    if fs::read_link(format!("/proc/{}/cwd", child.0.id())).is_ok() {
        eprintln!("SKIPPED: this account can inspect even non-dumpable processes");
        return None;
    }
    Some(child)
}

#[test]
fn unreadable_processes_explain_the_empty_result_and_offer_only_help() {
    let root = project();
    let Some(_process) = private_process(&root) else {
        return;
    };
    for tree in ["one", "two"] {
        git(
            &root.join("main project"),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                root.join(tree).to_str().unwrap(),
            ],
        );
    }
    let before = snapshot(&root);
    let args = ["cleanup", "recommend", "main project", "--idle", "0s"];
    for enabled in [false, true] {
        let mut cmd = command(&root);
        if enabled {
            cmd.env("CKPT_SUDO_SCAN", "1");
        }
        let doc = empty(cmd.args(args), 3);
        assert_eq!(text(&doc, &["completeness"]), "incomplete");
        assert_eq!(int(&doc, &["counts", "incomplete_trees"]), 2);
        assert_eq!(int(&doc, &["totals", "measured"]), 2);
        let status = get(&doc, &["process_visibility"]);
        assert_eq!(int(status, &["affected_trees"]), 2);
        assert!(int(status, &["max_unreadable_processes"]) >= 1);
        assert_eq!(get(status, &["sudo_scan"]), &enabled.into());
        assert_eq!(get(status, &["helper_available"]), &false.into());
        let blockers = get(&doc, &["blockers"]).as_array().unwrap();
        let blocked = |code| {
            blockers
                .iter()
                .any(|b| text(b, &["code"]) == code && int(b, &["trees"]) == 2)
        };
        assert!(blocked("stale/process-unreadable"));
        assert_eq!(blocked("stale/sudo-scan-failed"), enabled);
        let argv = get(&doc, &["next_diagnostic_argv"]).as_array().unwrap();
        let help: Vec<_> = argv.iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(help, ["ckpt", "ws", "setup-holder-scan", "--help"]);
        run(command(&root).args(&help[1..]), 0);
    }

    // Interactive review refuses redirected stdin and stdout. Use a real
    // pseudoterminal and never send a confirmation.
    let mut terminal = isolated(&root, "python3");
    terminal
        .args([
            "-I",
            "-c",
            concat!(
                "import os, pty, signal, sys\n",
                "signal.alarm(30)\n",
                "status = pty.spawn(sys.argv[1:])\n",
                "sys.exit(os.waitstatus_to_exitcode(status))\n",
            ),
            BIN,
        ])
        .args(args)
        .arg("-i");
    for screen in [run(command(&root).args(args), 3), run(&mut terminal, 3)] {
        for phrase in [
            "INCOMPLETE",
            "No recommended actions from the available evidence",
            "stale/process-unreadable (2)",
            "Unreadable processes",
            "missing or untrusted",
            "--sudo-scan disabled",
            "ckpt ws setup-holder-scan --help",
        ] {
            assert!(screen.contains(phrase), "{screen}");
        }
        assert!(!screen.contains("--yes"));
        assert!(!screen.contains("to approve"));
    }
    assert_eq!(snapshot(&root), before);
    assert!(!root.join("state").exists());
}

//! `ws_run.rs`, ported: what both systems promise.

use super::*;

#[test]
fn the_command_runs_in_the_tree_returns_its_exit_code_and_its_end_releases_the_workspace() {
    let w = world("run-basic");
    let tree = w.ws("w1");
    let at = w.base.join("pwd.txt");
    let words = agent("pwd", &at, &["exit=7"]);
    let out = w.ckpt(&run_args("w1", &[], &words));
    assert_eq!(out.code, 7, "{}{}", out.stdout, out.stderr);
    let wrote = std::fs::read_to_string(&at).unwrap();
    assert!(
        wrote.eq_ignore_ascii_case(tree.to_str().unwrap()),
        "{wrote} is not {}",
        tree.display()
    );
    assert!(out.stderr.contains("w1 released"), "{}", out.stderr);
    assert!(session_of(&w, "w1").is_none());
    assert!(released_at(&w, "w1").is_some());
    // A program of the system, found through PATH as cmd finds it.
    let out = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "exit", "5"]);
    assert_eq!(out.code, 5, "{}{}", out.stdout, out.stderr);
    assert!(session_of(&w, "w1").is_none());
}

/// The command line is made so that the C runtime's (and Rust's) reading of
/// it gives back each argument exactly; `%` and `$` mean nothing.
#[test]
fn arguments_reach_the_command_as_typed() {
    let w = world("run-args");
    let at = w.base.join("args.txt");
    let given = [
        "",
        "a b",
        "\"quoted\"",
        r"back\slash\",
        r"end\\",
        "say \"hi\\\" there",
        "tab\there",
        "$HOME %PATH% ^&|<>",
        "--json",
        "naïve café",
    ];
    let mut more = vec!["--"];
    more.extend(given);
    let words = agent("args", &at, &more);
    let out = w.ckpt(&run_args("w1", &[], &words));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let expected: Vec<String> = given.iter().map(|g| g.to_string()).collect();
    assert_eq!(
        std::fs::read_to_string(&at).unwrap(),
        format!("{:?}", expected.iter().collect::<Vec<_>>())
    );
}

/// H121 on Windows: a command that never started records nothing, and the
/// release it replaced is put back.
#[test]
fn a_command_that_never_starts_records_nothing() {
    let w = world("run-never");
    let tree = w.ws("w1");
    assert_eq!(w.ckpt(&["ws", "release", "w1"]).code, 0);
    let before = released_at(&w, "w1").expect("released");
    let unchanged = |out: &Out, code: i32| {
        assert_eq!(out.code, code, "{}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("did not start"),
            "{}{}",
            out.stdout,
            out.stderr
        );
        assert!(session_of(&w, "w1").is_none());
        assert_eq!(released_at(&w, "w1").as_deref(), Some(before.as_str()));
    };
    let out = w.ckpt(&["ws", "run", "w1", "--", "no-such-program-for-ckpt"]);
    unchanged(&out, 127);
    assert!(out.stderr.contains("command not found"), "{}", out.stderr);
    // Not a program: text named .exe.
    std::fs::write(tree.join("bad.exe"), "not a program").unwrap();
    unchanged(&w.ckpt(&["ws", "run", "w1", "--", r".\bad.exe"]), 126);
    // A script that PATHEXT names, which CreateProcess does not start.
    std::fs::write(tree.join("s.ps1"), "'ran' > ran.txt").unwrap();
    let pathext = [("PATHEXT", ".EXE;.PS1".to_string())];
    unchanged(
        &w.ckpt_env(&pathext, &["ws", "run", "w1", "--", r".\s"]),
        126,
    );
    assert!(!tree.join("ran.txt").exists());
    // A bare name is never looked for in the tree.
    std::fs::copy(std::env::current_exe().unwrap(), tree.join("planted.exe")).unwrap();
    unchanged(&w.ckpt(&["ws", "run", "w1", "--", "planted"]), 127);
}

/// D6: cmd.exe reads its arguments by rules of its own (CVE-2024-24576), so
/// a `.bat` or `.cmd` is refused, and never run, wherever it is found.
#[test]
fn batch_files_are_refused_and_never_run() {
    let w = world("run-batch");
    let tree = w.ws("w1");
    let bin = w.base.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let ran = w.base.join("ran.txt");
    let body = format!("echo ran > \"{}\"\r\n", ran.display());
    std::fs::write(bin.join("tool.cmd"), &body).unwrap();
    std::fs::write(tree.join("here.bat"), &body).unwrap();
    let path = format!("{};{}", bin.display(), std::env::var("PATH").unwrap());
    for name in ["tool", "tool.cmd", r".\here.bat", r".\here"] {
        let out = w.ckpt_env(
            &[("PATH", path.clone())],
            &["ws", "run", "w1", "--", name, "a&b"],
        );
        assert_eq!(out.code, 1, "{name}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/run-unsupported") && out.stderr.contains("cmd /c"),
            "{name}: {}",
            out.stderr
        );
        assert!(!ran.exists(), "{name} ran");
        assert!(session_of(&w, "w1").is_none());
        assert!(released_at(&w, "w1").is_none());
    }
}

#[test]
fn ws_run_needs_the_command_after_a_double_dash_and_refuses_json() {
    let w = world("run-usage");
    let tree = w.ws("w1");
    assert_eq!(w.ckpt(&["ws", "run", "w1"]).code, 2);
    assert_eq!(w.ckpt(&["ws", "run", "w1", "cmd"]).code, 2);
    let out = w.ckpt(&[
        "ws", "run", "w1", "--json", "--", "cmd", "/c", "echo", ">", "ran",
    ]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("cli/usage"), "{}", out.stdout);
    assert!(!tree.join("ran").exists());
    // After `--` it is the command's own.
    let out = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "echo", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.stdout.trim(), "--json");
}

#[test]
fn ws_run_refuses_a_tree_whose_marker_does_not_agree() {
    let w = world("run-marker");
    std::fs::remove_file(w.ws("w1").join(".checkpoint-workspace")).unwrap();
    let out = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "exit", "0"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("ws/marker-mismatch"), "{}", out.stderr);
    assert!(session_of(&w, "w1").is_none());
}

/// H120: a quarantined workspace is refused, naming `--move-back`.
#[test]
fn ws_run_refuses_a_quarantined_workspace_and_names_move_back() {
    let w = world("run-quarantined");
    edit_record(&w, "w1", |r| {
        r.set("state", JsonValue::from("quarantined"));
    });
    let out = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "exit", "0"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("ws/not-ready"), "{}", out.stderr);
    assert!(out.stderr.contains("--move-back"), "{}", out.stderr);
    assert!(session_of(&w, "w1").is_none());
}

/// H119: one session at a time, live from the moment it is recorded.
#[test]
fn one_session_at_a_time() {
    let w = world("run-one");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let words = agent("sleep", &at, &[]);
    let first = started(&w, &run_args("w1", &[], &words), 0);
    let pid = pid_at(&at);
    let unit = session_of(&w, "w1").expect("in session");
    let unit = unit.get("unit").unwrap().as_str().unwrap().to_string();
    assert!(unit.starts_with("job:"), "{unit}");
    let second = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "exit", "0"]);
    assert_eq!(second.code, 1, "{}{}", second.stdout, second.stderr);
    assert!(
        second.stderr.contains("ws/session-active"),
        "{}",
        second.stderr
    );
    let list = w.ckpt(&["ws", "list"]);
    assert!(list.stdout.contains("in session since"), "{}", list.stdout);
    std::fs::write(stop_file(&at), "").unwrap();
    let out = finished(first);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    gone(pid);
    assert!(session_of(&w, "w1").is_none());
    assert!(released_at(&w, "w1").is_some());
}

/// `--undo` while the session runs keeps the workspace after it ends; after
/// it ended, it takes back the release the end implies.
#[test]
fn undo_keeps_the_workspace_during_and_after_a_session() {
    let w = world("run-undo");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let words = agent("sleep", &at, &[]);
    let first = started(&w, &run_args("w1", &[], &words), 0);
    pid_at(&at);
    assert_eq!(w.ckpt(&["ws", "release", "w1", "--undo"]).code, 0);
    std::fs::write(stop_file(&at), "").unwrap();
    let out = finished(first);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    // Not called released (review B10).
    assert!(out.stderr.contains("it is kept"), "{}", out.stderr);
    assert!(!out.stderr.contains("w1 released"), "{}", out.stderr);
    assert!(session_of(&w, "w1").is_none());
    assert!(released_at(&w, "w1").is_none(), "kept");

    // An ended session on record (its runner gone, this boot): `--undo`
    // clears it and keeps the workspace.
    let gone_runner = format!("{}:1", finished_pid());
    edit_record(&w, "w1", |r| {
        r.set("session", session(&gone_runner, &this_boot()))
    });
    let list = w.ckpt(&["ws", "list"]);
    assert!(list.stdout.contains("ended"), "{}", list.stdout);
    assert_eq!(w.ckpt(&["ws", "release", "w1", "--undo"]).code, 0);
    assert!(session_of(&w, "w1").is_none());
    assert!(released_at(&w, "w1").is_none());

    // A plain release clears it too (re-check of 99e087ee, finding 3): the
    // record is schema 1 again, with nothing to read as an earlier boot's
    // session after a restart.
    edit_record(&w, "w1", |r| {
        r.set("session", session(&gone_runner, &this_boot()))
    });
    let said = w.ckpt(&["ws", "release", "w1", "--json"]);
    assert_eq!(said.code, 0, "{}{}", said.stdout, said.stderr);
    assert_eq!(text(&said.json(), &["session_cleared"]), "job:0123456789ab");
    assert!(session_of(&w, "w1").is_none());
    assert!(released_at(&w, "w1").is_some());
    let schema = record(&w, "w1").get("schema").and_then(JsonValue::as_int);
    assert_eq!(schema, Some(1));
}

/// Suspicion A4: `CreateProcess` takes a program path of at most 259
/// characters (ckpt is not long-path aware). One of 259 runs; one of 260 is
/// refused before anything is recorded, saying why.
#[test]
fn a_program_path_longer_than_windows_starts_is_refused_up_front() {
    let w = world("run-long-path");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let exe = std::env::current_exe().unwrap();
    let program_at = |length: usize| -> PathBuf {
        // <base>\long\<a…>\agent.exe, padded to `length` characters.
        let fixed = w.base.join("long").join("agent.exe").as_os_str().len() + 1;
        let folder = w.base.join("long").join("a".repeat(length - fixed));
        std::fs::create_dir_all(&folder).unwrap();
        let program = folder.join("agent.exe");
        assert_eq!(program.as_os_str().len(), length);
        std::fs::copy(&exe, &program).unwrap();
        program
    };
    let runs = program_at(259);
    let mut words = agent("pwd", &at, &[]);
    words[0] = runs.display().to_string();
    let out = w.ckpt(&run_args("w1", &[], &words));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let wrote = std::fs::read_to_string(&at).unwrap();
    assert!(
        wrote.eq_ignore_ascii_case(w.ws("w1").to_str().unwrap()),
        "{wrote}"
    );

    let refused = program_at(260);
    words[0] = refused.display().to_string();
    let before = record(&w, "w1");
    let out = w.ckpt(&run_args("w1", &[], &words));
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/run-unsupported") && out.stderr.contains("260 characters"),
        "{}",
        out.stderr
    );
    assert_eq!(record(&w, "w1"), before, "nothing was recorded");
    let _ = std::fs::remove_dir_all(w.base.join("long"));
}

/// The pid of a process that has exited.
pub fn finished_pid() -> u32 {
    let mut child = Command::new("cmd")
        .args(["/c", "exit", "0"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    gone(pid);
    pid
}

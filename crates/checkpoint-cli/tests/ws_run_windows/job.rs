//! The job: what the command leaves running, and the runner's end.

use super::*;

/// D2: what the command leaves running is ended when it returns, and named.
#[test]
fn what_the_command_leaves_running_is_ended_when_it_returns() {
    let w = world("run-leave");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    strays.at(&w.base, "agent.grand");
    let words = agent("leave", &at, &["exit=3"]);
    let out = w.ckpt(&run_args("w1", &[], &words));
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr
            .contains("ending 1 process(es) the command left running"),
        "{}",
        out.stderr
    );
    gone(pid_at(&w.base.join("agent.grand")));
    assert!(session_of(&w, "w1").is_none());
    assert!(released_at(&w, "w1").is_some());
}

/// D2: with `--wait` the session lasts until what was left ends.
#[test]
fn wait_keeps_the_session_until_what_was_left_ends() {
    let w = world("run-wait");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let grand = strays.at(&w.base, "agent.grand");
    let words = agent("leave", &at, &[]);
    let runner = started(&w, &run_args("w1", &["--wait"], &words), 0);
    let left = pid_at(&grand);
    // The command itself returned.
    gone(pid_at(&at));
    std::thread::sleep(Duration::from_millis(500));
    assert!(alive(left));
    assert!(session_of(&w, "w1").is_some(), "the session goes on");
    let second = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "exit", "0"]);
    assert!(
        second.stderr.contains("ws/session-active"),
        "{}",
        second.stderr
    );
    std::fs::write(stop_file(&grand), "").unwrap();
    let out = finished(runner);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("waiting for 1 process(es)"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("ending"), "{}", out.stderr);
    assert!(session_of(&w, "w1").is_none());
    assert!(released_at(&w, "w1").is_some());
}

/// The runner killed outright: the kernel ends the job with it, the command
/// and what it started, and the next look reads the session as ended.
#[test]
fn a_grandchild_dies_with_its_runner_and_the_session_then_reads_ended() {
    let w = world("run-killed");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let grand = strays.at(&w.base, "agent.grand");
    let words = agent("stay", &at, &[]);
    let mut runner = started(&w, &run_args("w1", &[], &words), 0);
    let (child, left) = (pid_at(&at), pid_at(&grand));
    runner.kill().unwrap();
    runner.wait().unwrap();
    gone(child);
    gone(left);
    // Still on record, and read as ended by anyone who looks.
    assert!(session_of(&w, "w1").is_some());
    let list = w.ckpt(&["ws", "list"]);
    assert!(list.stdout.contains("ended"), "{}", list.stdout);
    let report = w.ckpt(&["ws", "reclaim", "--stale", "--dry-run", "--json"]);
    assert!(
        !report.stdout.contains("stale/in-session") && !report.stdout.contains("session-unknown"),
        "{}",
        report.stdout
    );
    // The next run takes the workspace.
    let out = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "exit", "0"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(session_of(&w, "w1").is_none());
}

/// Review A3: the end of a run is noted in the change journal, as a release
/// is, so a stale reclaim shows the tree idle from then on without waiting
/// for a second idle period.
#[test]
fn the_end_of_a_run_is_noted_for_the_idle_proof() {
    let w = world("run-journal");
    let tree = w.ws("w1");
    let words = agent("pwd", &tree.join("written-by-the-run.txt"), &[]);
    let out = w.ckpt(&run_args("w1", &[], &words));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(tree.join("written-by-the-run.txt").exists());
    assert!(released_at(&w, "w1").is_some());
    let report = w.ckpt(&[
        "ws",
        "reclaim",
        "--stale",
        "--dry-run",
        "--released-only",
        "--idle",
        "0s",
        "--json",
    ]);
    assert!(
        !report.stdout.contains("stale/age-unproven"),
        "{}{}",
        report.stdout,
        report.stderr
    );
    let doc = report.json();
    let row = support::get(&doc, &["workspaces"])
        .as_array()
        .unwrap()
        .iter()
        .find(|r| text(r, &["workspace", "name"]) == "w1")
        .unwrap()
        .clone();
    // Quiet since the run ended (other reasons may skip it: they are not
    // what this is about).
    assert!(
        row.as_object()
            .unwrap()
            .get("quiet_since")
            .and_then(JsonValue::as_str)
            .is_some(),
        "{}",
        report.stdout
    );
}

/// No `BREAKAWAY_OK`: a member that asks to leave the job is refused.
#[test]
fn a_member_of_the_job_cannot_leave_it() {
    let w = world("run-breakaway");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    strays.at(&w.base, "agent.escaped");
    let words = agent("breakaway", &at, &[]);
    let out = w.ckpt(&run_args("w1", &[], &words));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    // ERROR_ACCESS_DENIED.
    assert_eq!(std::fs::read_to_string(&at).unwrap(), "refused 5");
}

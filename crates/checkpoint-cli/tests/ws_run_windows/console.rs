//! The console: Ctrl-C is the command's, and a closed console ends the job.
//! ckpt gets a console of its own here, so nothing reaches the test's.

use super::*;

const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
/// What a process that Ctrl-C ended exits with.
const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;

/// Ctrl-C to the console ends the command; the runner hears it too, goes on,
/// ends what the command left (one that ignores Ctrl-C), and records the end.
/// The command clears no inherited "ignore Ctrl-C" itself: the test cleared
/// it before ckpt started, so this shows ckpt passes none on (review A4).
#[test]
fn ctrl_c_ends_the_command_and_the_runner_records_the_end() {
    heed_ctrl_c();
    let w = world("run-ctrl-c");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let grand = strays.at(&w.base, "agent.grand");
    let words = agent("interrupt", &at, &[]);
    let runner = started(&w, &run_args("w1", &[], &words), CREATE_NEW_CONSOLE);
    let left = pid_at(&grand);
    let out = finished(runner);
    assert_eq!(
        out.code, STATUS_CONTROL_C_EXIT as i32,
        "{}{}",
        out.stdout, out.stderr
    );
    assert!(
        out.stderr.contains("ending 1 process(es)"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("w1 released"), "{}", out.stderr);
    gone(left);
    assert!(session_of(&w, "w1").is_none());
    assert!(released_at(&w, "w1").is_some());
}

/// `--wait`: a Ctrl-C after the command returned stops the wait; what was
/// left is ended and the end recorded (review A4).
#[test]
fn ctrl_c_during_wait_ends_what_was_left_and_records_the_end() {
    heed_ctrl_c();
    let w = world("run-wait-ctrl-c");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let grand = strays.at(&w.base, "agent.grand");
    let words = agent("nudge", &at, &[]);
    let runner = started(&w, &run_args("w1", &["--wait"], &words), CREATE_NEW_CONSOLE);
    let left = pid_at(&grand);
    gone(pid_at(&at));
    std::thread::sleep(Duration::from_millis(500));
    assert!(alive(left));
    assert!(session_of(&w, "w1").is_some(), "the session goes on");
    let mut go = grand.clone().into_os_string();
    go.push(".go");
    std::fs::write(&go, "").unwrap();
    let out = finished(runner);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    // Counted as the command returns: Windows may still list the command
    // itself, which is ending, beside the one it left (#185). What is ended,
    // below, is that one alone.
    assert!(
        ["waiting for 1 process(es)", "waiting for 2 process(es)"]
            .iter()
            .any(|line| out.stderr.contains(line)),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("ending 1 process(es)"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("w1 released"), "{}", out.stderr);
    gone(left);
    assert!(session_of(&w, "w1").is_none());
    assert!(released_at(&w, "w1").is_some());
}

/// The console closed: Windows tells each process of the console, and
/// ckpt's handler ends the job and records the end. The console is a pseudo
/// console the test holds ([`super::pty`]): closing it sends the
/// `CTRL_CLOSE_EVENT` a closed terminal window sends, with no window needed
/// (on GitHub's hosted runner, a `WM_CLOSE` posted to the console's window
/// never closed it). The command left the
/// console first, so the close reaches ckpt while the command runs; what
/// the command left has no console (review A4): only the job ends them.
#[test]
fn a_closed_console_ends_the_job_and_the_session_reads_ended() {
    let w = world("run-close");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let grand = strays.at(&w.base, "agent.grand");
    let words = agent("close", &at, &[]);
    let console = super::pty::Pty::start(&w.ckpt_command(&run_args("w1", &[], &words)));
    let left = pid_at(&grand);
    let command = pid_at(&at);
    assert!(alive(command) && alive(left));
    let closed = Instant::now();
    let (code, shown) = console.close();
    // Windows ends ckpt 5 s after the close: an exit that late says the
    // handler was still at work, an earlier one that it gave up.
    let shown = format!(
        "ckpt exited {:?} after the close; it showed {shown}",
        closed.elapsed()
    );
    assert_ne!(code, 98, "the close never reached ckpt: {shown}");
    assert_eq!(code, STATUS_CONTROL_C_EXIT, "{shown}");
    gone(left);
    gone(command);
    // Recorded by the runner as the console closed (W65).
    assert_eq!(session_of(&w, "w1"), None, "{shown}");
    assert!(released_at(&w, "w1").is_some(), "{shown}");
    let out = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "exit", "0"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

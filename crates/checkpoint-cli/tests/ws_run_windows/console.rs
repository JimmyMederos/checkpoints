//! The console: Ctrl-C is the command's, and a closed console ends the job.
//! ckpt gets a console of its own here, so nothing reaches the test's.

use super::*;

const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
/// What a process that Ctrl-C ended exits with.
const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;

/// Ctrl-C to the console ends the command; the runner hears it too, goes on,
/// ends what the command left (one that ignores Ctrl-C), and records the end.
#[test]
fn ctrl_c_ends_the_command_and_the_runner_records_the_end() {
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

/// The console's window closed: Windows ends every process of the console,
/// the runner after it ended the job and recorded the end.
#[test]
fn a_closed_console_ends_the_job_and_the_session_reads_ended() {
    let w = world("run-close");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let grand = strays.at(&w.base, "agent.grand");
    let words = agent("close", &at, &[]);
    let runner = started(&w, &run_args("w1", &[], &words), CREATE_NEW_CONSOLE);
    let left = pid_at(&grand);
    let out = finished(runner);
    let nowindow = {
        let mut name = at.as_os_str().to_owned();
        name.push(".nowindow");
        PathBuf::from(name)
    };
    assert!(!nowindow.exists(), "the console had no window to close");
    assert_ne!(out.code, 98, "the window did not close: {}", out.stderr);
    gone(left);
    gone(pid_at(&at));
    // Recorded by the runner as it closed, or read as ended now.
    if let Some(session) = session_of(&w, "w1") {
        let list = w.ckpt(&["ws", "list"]);
        assert!(
            list.stdout.contains("ended"),
            "{session:?}: {}",
            list.stdout
        );
    } else {
        assert!(released_at(&w, "w1").is_some());
    }
    let out = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "exit", "0"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

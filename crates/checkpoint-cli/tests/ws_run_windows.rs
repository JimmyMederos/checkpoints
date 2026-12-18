//! `ckpt ws run` on Windows, through the compiled binary (DESIGN §6,
//! docs/HAZARDS.md W63 to W66). The command, and all it starts, is in a job
//! object that the runner holds and is not a member of.
//!
//! - `basics`: `ws_run.rs` ported: the tree, the exit code, arguments as
//!   typed, what never starts, `.bat` and `.cmd`, the usage, one session at
//!   a time, `--undo`.
//! - `job`: what the command leaves running is ended, or waited for
//!   (`--wait`); it dies with its runner; it cannot leave the job.
//! - `console`: Ctrl-C to the console, and a console that is closed.
//! - `judged`: another boot, a workspace being created, and reclaim, recycle
//!   and restore while a run is live.
//!
//! The agent is this test binary again ([`run_child`]): it says when it is
//! ready in a file, and every process it starts ends when the test is done
//! with it ([`Strays`]), whatever happens to the test.

#![cfg(windows)]
#![allow(dead_code)]

#[path = "cli/recycle_support.rs"]
mod recycle;
#[path = "cli/recycle_os.rs"]
mod recycle_os;
#[path = "cli/ws_new_support.rs"]
mod support;

#[path = "ws_run_windows/basics.rs"]
mod basics;
#[path = "ws_run_windows/console.rs"]
mod console;
#[path = "ws_run_windows/job.rs"]
mod job;
#[path = "ws_run_windows/judged.rs"]
mod judged;

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use checkpoint_format::{JsonObject, JsonValue};
use support::{text, Out, World};

/// How long anything here is waited for before the test fails.
const LIMIT: Duration = Duration::from_secs(60);

/// The child's side: nothing in a normal run. With `do=<what>` among its
/// arguments (libtest takes them for filters that match nothing, `--exact`
/// keeps them from matching this test) it is the agent.
#[test]
fn run_child() {
    let args: Vec<String> = std::env::args().collect();
    let Some(what) = args.iter().find_map(|a| a.strip_prefix("do=")) else {
        return;
    };
    let at = args
        .iter()
        .find_map(|a| a.strip_prefix("at="))
        .map(PathBuf::from)
        .expect("at=");
    let exit: i32 = args
        .iter()
        .find_map(|a| a.strip_prefix("exit="))
        .map_or(0, |n| n.parse().unwrap());
    child::act(what, &at, &args, exit);
}

/// The arguments that make this test binary the agent `what`, which reports
/// in `at`.
pub fn agent(what: &str, at: &Path, more: &[&str]) -> Vec<String> {
    let mut words = vec![
        std::env::current_exe().unwrap().display().to_string(),
        "run_child".to_string(),
        "--exact".to_string(),
        "--nocapture".to_string(),
        "--test-threads=1".to_string(),
        format!("do={what}"),
        format!("at={}", at.display()),
    ];
    words.extend(more.iter().map(|w| w.to_string()));
    words
}

/// `ckpt ws run <ws> <flags> -- <words>`.
pub fn run_args<'a>(ws: &'a str, flags: &[&'a str], words: &'a [String]) -> Vec<&'a str> {
    let mut args = vec!["ws", "run", ws];
    args.extend_from_slice(flags);
    args.push("--");
    args.extend(words.iter().map(String::as_str));
    args
}

/// A world with one workspace `w1` made by `ws new`.
pub fn world(tag: &str) -> World {
    let w = World::new(tag);
    let out = w.ckpt(&["ws", "new", "w1", "--no-sync"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    w
}

pub fn record(w: &World, name: &str) -> JsonObject {
    w.records()
        .into_iter()
        .find(|r| text(r, &["name"]) == name)
        .unwrap_or_else(|| panic!("no record of {name}"))
        .as_object()
        .unwrap()
        .clone()
}

pub fn session_of(w: &World, name: &str) -> Option<JsonObject> {
    record(w, name)
        .get("session")
        .map(|s| s.as_object().unwrap().clone())
}

pub fn released_at(w: &World, name: &str) -> Option<String> {
    record(w, name)
        .get("released_at")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

/// Rewrite the record of `name` (a session written by hand, say).
pub fn edit_record(w: &World, name: &str, edit: impl FnOnce(&mut JsonObject)) {
    let mut object = record(w, name);
    let id = object
        .get("workspace_id")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    edit(&mut object);
    let file = w.store().join("workspaces").join(format!("{id}.json"));
    let bytes = checkpoint_format::canonical_bytes(&object.into()).unwrap();
    std::fs::write(file, bytes).unwrap();
}

/// This machine's boot, as `ws run` records it.
pub fn this_boot() -> String {
    format!(
        "{}/{}",
        checkpoint_fs::windows_machine_guid().unwrap(),
        checkpoint_fs::windows_boot_id().unwrap()
    )
}

/// This test process, as a runner: a session it is recorded for is live while
/// the test runs.
pub fn this_runner() -> String {
    let pid = std::process::id();
    match checkpoint_fs::windows_process_probe(pid) {
        checkpoint_fs::ProcessProbe::Present(Some(created)) => format!("{pid}:{created}"),
        other => panic!("{other:?}"),
    }
}

/// A session written into a record by hand.
pub fn session(runner: &str, boot: &str) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("unit", JsonValue::from("job:0123456789ab")),
        ("started_at", JsonValue::from("2026-12-01T00:00:00.000Z")),
        ("runner", JsonValue::from(runner)),
        ("boot", JsonValue::from(boot)),
        ("keep", JsonValue::Bool(false)),
    ]))
}

/// The pid an agent wrote at `at`, once it is there.
pub fn pid_at(at: &Path) -> u32 {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Ok(text) = std::fs::read_to_string(at) {
            if let Ok(pid) = text.trim().parse() {
                return pid;
            }
        }
        assert!(Instant::now() < deadline, "{} never came", at.display());
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn alive(pid: u32) -> bool {
    !matches!(
        checkpoint_fs::windows_process_probe(pid),
        checkpoint_fs::ProcessProbe::Absent
    )
}

/// Wait for process `pid` to be gone.
pub fn gone(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while alive(pid) {
        assert!(Instant::now() < deadline, "process {pid} is still there");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Wait for `child` to exit, killing it when it does not.
pub fn finished(child: Child) -> Out {
    let mut child = child;
    let deadline = Instant::now() + LIMIT;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("ckpt did not exit within {LIMIT:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().unwrap();
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Let this test process, and so what it starts, hear Ctrl-C: a session over
/// ssh starts its programs with Ctrl-C ignored, which they inherit. Cleared
/// here, before ckpt starts, so a command that ignores Ctrl-C under ckpt
/// shows that ckpt passed the flag on.
pub fn heed_ctrl_c() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: no pointers; `None, FALSE` restores the default handling of
    // Ctrl-C for this process.
    let done = unsafe { SetConsoleCtrlHandler(None, 0) };
    assert_ne!(done, 0, "{}", std::io::Error::last_os_error());
}

/// `ckpt <args>` started and left running, its output kept.
pub fn started(w: &World, args: &[&str], flags: u32) -> Child {
    w.ckpt_command(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(flags)
        .spawn()
        .unwrap()
}

/// The agents' report files: when it is dropped, every agent is told to stop
/// and whatever still runs of them is ended.
pub struct Strays(pub Vec<PathBuf>);

impl Strays {
    pub fn at(&mut self, dir: &Path, name: &str) -> PathBuf {
        let at = dir.join(name);
        self.0.push(at.clone());
        at
    }
}

impl Drop for Strays {
    fn drop(&mut self) {
        for at in &self.0 {
            let _ = std::fs::write(stop_file(at), "");
        }
        std::thread::sleep(Duration::from_millis(200));
        for at in &self.0 {
            let pid = std::fs::read_to_string(at)
                .ok()
                .and_then(|t| t.trim().parse::<u32>().ok());
            if let Some(pid) = pid.filter(|pid| alive(*pid)) {
                let _ = Command::new("taskkill")
                    .args(["/F", "/PID", &pid.to_string()])
                    .output();
            }
        }
    }
}

pub fn stop_file(at: &Path) -> PathBuf {
    let mut name = at.as_os_str().to_owned();
    name.push(".stop");
    PathBuf::from(name)
}

/// What the agents do.
mod child {
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    /// No console at all: closing one cannot end it, only its job can.
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    pub fn act(what: &str, at: &Path, args: &[String], exit: i32) {
        match what {
            // Where it runs, and the exit code it was given.
            "pwd" => {
                let here = std::env::current_dir().unwrap();
                std::fs::write(at, here.display().to_string()).unwrap();
            }
            // Its arguments after `--`, as it got them.
            "args" => {
                let after: Vec<&String> = args
                    .iter()
                    .skip_while(|a| a.as_str() != "--")
                    .skip(1)
                    .collect();
                std::fs::write(at, format!("{after:?}")).unwrap();
            }
            // Runs until told to stop (2 minutes at most).
            "sleep" => {
                if args.iter().any(|a| a == "away") {
                    std::env::set_current_dir(std::env::temp_dir()).unwrap();
                }
                sleep(at);
            }
            // Starts one that sends Ctrl-C to the console once told to
            // (`.grand.go`), ignoring it itself, and returns.
            "nudge" => {
                let grand = with(at, ".grand");
                spawn(&grand, "nudged", 0);
                super::pid_at(&grand);
                std::fs::write(at, std::process::id().to_string()).unwrap();
            }
            "nudged" => {
                std::fs::write(at, std::process::id().to_string()).unwrap();
                let go = with(at, ".go");
                let deadline = Instant::now() + Duration::from_secs(120);
                while !go.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                interrupt_console(true);
                sleep(at);
            }
            // Starts one that runs on, and returns.
            "leave" => {
                spawn(&with(at, ".grand"), "sleep", 0);
                super::pid_at(&with(at, ".grand"));
                std::fs::write(at, std::process::id().to_string()).unwrap();
            }
            // Starts one that runs on, and runs on itself.
            "stay" => {
                spawn(&with(at, ".grand"), "sleep", 0);
                super::pid_at(&with(at, ".grand"));
                sleep(at);
            }
            // Asks to leave the job.
            "breakaway" => {
                let asked = command(&with(at, ".escaped"), "sleep")
                    .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
                    .spawn();
                let said = match asked {
                    Ok(mut escaped) => {
                        let _ = escaped.kill();
                        format!("escaped {}", escaped.id())
                    }
                    Err(err) => format!("refused {}", err.raw_os_error().unwrap_or(-1)),
                };
                std::fs::write(at, said).unwrap();
            }
            // Leaves one that does not hear Ctrl-C, then sends Ctrl-C to its
            // console, which ends it.
            "interrupt" => {
                spawn(&with(at, ".grand"), "sleep", CREATE_NEW_PROCESS_GROUP);
                super::pid_at(&with(at, ".grand"));
                std::fs::write(at, std::process::id().to_string()).unwrap();
                interrupt_console(false);
                std::thread::sleep(Duration::from_secs(30));
                std::process::exit(99);
            }
            // Leaves one that has no console, then closes its console's
            // window.
            "close" => {
                spawn(&with(at, ".grand"), "sleep", DETACHED_PROCESS);
                super::pid_at(&with(at, ".grand"));
                std::fs::write(at, std::process::id().to_string()).unwrap();
                if !close_console() {
                    std::fs::write(with(at, ".nowindow"), "").unwrap();
                    std::process::exit(97);
                }
                std::thread::sleep(Duration::from_secs(30));
                std::process::exit(98);
            }
            other => panic!("no agent does {other}"),
        }
        std::process::exit(exit);
    }

    fn with(at: &Path, suffix: &str) -> std::path::PathBuf {
        let mut name = at.as_os_str().to_owned();
        name.push(suffix);
        name.into()
    }

    fn command(at: &Path, what: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["run_child", "--exact", "--nocapture", "--test-threads=1"])
            .arg(format!("do={what}"))
            .arg(format!("at={}", at.display()))
            // Its own output: an inherited pipe would hold the test's read open.
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    // Left running on purpose: the job, or the test's `Strays`, ends it.
    #[allow(clippy::zombie_processes)]
    fn spawn(at: &Path, what: &str, flags: u32) {
        command(at, what).creation_flags(flags).spawn().unwrap();
    }

    fn sleep(at: &Path) {
        std::fs::write(at, std::process::id().to_string()).unwrap();
        let stop = super::stop_file(at);
        let deadline = Instant::now() + Duration::from_secs(120);
        while !stop.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Ctrl-C to every process of this console, this one included, which
    /// hears it as an agent in a terminal does (the test cleared the
    /// inherited "ignore" before it started ckpt: [`super::heed_ctrl_c`]),
    /// unless told to `ignore` it.
    fn interrupt_console(ignore: bool) {
        use windows_sys::Win32::System::Console::{
            GenerateConsoleCtrlEvent, SetConsoleCtrlHandler, CTRL_C_EVENT,
        };
        // SAFETY: no pointers; `None, TRUE` makes this process ignore
        // Ctrl-C, and group 0 is every process of this console.
        let sent = unsafe {
            if ignore {
                SetConsoleCtrlHandler(None, 1);
            }
            GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0)
        };
        assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
    }

    /// Close this console's window, and leave the console: the command
    /// still runs when ckpt hears of the close, so it is ckpt's handler, not
    /// the command's end, that ends the job and records the end. (Windows
    /// tells a console's processes one at a time; were the command told
    /// first, its end would wake ckpt before the close reached it.)
    fn close_console() -> bool {
        use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleWindow};
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        // SAFETY: no pointers; the window, when there is one, is this
        // console's, and WM_CLOSE takes no parameters.
        unsafe {
            let window = GetConsoleWindow();
            let posted = !window.is_null() && PostMessageW(window, WM_CLOSE, 0, 0) != 0;
            FreeConsole();
            posted
        }
    }
}

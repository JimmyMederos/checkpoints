//! `ws run` sessions: a workspace's processes kept together by the
//! operating system, so the operating system, not the agent, says when the
//! workspace stops being used (docs/HAZARDS.md, "Agent sessions").
//!
//! Linux: a systemd user scope. Read-only here: [`scope_state`] asks the
//! user's systemd about a scope and reads its `cgroup.procs` (readable by the
//! user even for processes that forbid inspection). Starting a scope is the
//! CLI's (`systemd-run`).
//!
//! Windows: a job object that the `ckpt ws run` process (the runner) holds
//! and is not a member of, which kills what is left in it when the runner
//! ends (`checkpoint_fs::windows_job`). The session is live exactly while the
//! runner is: [`judge_job_session`].

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use checkpoint_format::CheckpointError;
use checkpoint_store::{random_bytes_from, GetrandomSource};

use crate::registry::Session;

/// What systemd says about a session's scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeState {
    /// The scope exists and is not finished: in session. `processes` is
    /// how many its `cgroup.procs` lists (0 while systemd is still
    /// collecting it: still in session, H117); `None` when only the runner
    /// was asked about (Linux before its scope exists, and Windows, whose
    /// job only the runner can count).
    Running { processes: Option<u64> },
    /// systemd has no such unit, or it is inactive with no process left.
    Ended,
    /// systemd could not be asked, or answered something not understood.
    CannotTell(String),
}

/// How a running session is described: `N process(es) in UNIT`, or
/// `running in UNIT` when the count is not known.
pub fn processes_in(processes: Option<u64>, unit: &str) -> String {
    match processes {
        Some(n) => format!("{n} process(es) in {unit}"),
        None => format!("running in {unit}"),
    }
}

/// `<pid>:<start time>` of process `pid` (`/proc/<pid>/stat` field 22,
/// clock ticks since boot): a pid that was reused has another start time.
/// `None` when it cannot be read.
pub fn process_identity(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the command, which is in parentheses and may hold spaces.
    let rest = &stat[stat.rfind(')')? + 1..];
    let start = rest.split_whitespace().nth(19)?;
    Some(format!("{pid}:{start}"))
}

/// This process's identity, for [`Session::runner`]: on Windows its pid and
/// creation time (FILETIME ticks).
pub fn own_identity() -> Option<String> {
    #[cfg(windows)]
    {
        let pid = std::process::id();
        match checkpoint_fs::windows_process_probe(pid) {
            checkpoint_fs::ProcessProbe::Present(Some(created)) => Some(format!("{pid}:{created}")),
            _ => None,
        }
    }
    #[cfg(not(windows))]
    process_identity(std::process::id())
}

/// The boot this process runs in, for [`Session::boot`]: Windows only,
/// `<machine guid>/<boot id>`. `None` elsewhere, or when it cannot be read.
pub fn own_boot() -> Option<String> {
    #[cfg(windows)]
    {
        let guid = checkpoint_fs::windows_machine_guid()?;
        let boot = checkpoint_fs::windows_boot_id()?;
        Some(format!("{guid}/{boot}"))
    }
    #[cfg(not(windows))]
    None
}

/// Is the `ckpt ws run` process named by `runner` still alive?
#[cfg(not(windows))]
fn runner_alive(runner: &str) -> bool {
    runner
        .split_once(':')
        .and_then(|(pid, _)| pid.parse::<u32>().ok())
        .and_then(process_identity)
        .is_some_and(|now| now == runner)
}

/// This system, when `ws run` sessions cannot be judged on it: a record from
/// Linux or Windows may still name a session, and nothing here can tell its
/// state.
pub const NO_SESSIONS_ON: Option<&str> = if cfg!(any(target_os = "linux", windows)) {
    None
} else if cfg!(target_os = "macos") {
    Some("macOS")
} else {
    Some("this system")
};

/// The session's state. Linux: in session while the `ckpt ws run` that
/// started it lives (from before its scope exists until its command
/// returns), and after that while its scope holds a process. Windows: in
/// session while its runner lives ([`judge_job_session`]).
pub fn session_state(session: &Session) -> ScopeState {
    if let Some(os) = NO_SESSIONS_ON {
        return ScopeState::CannotTell(format!("{os} cannot establish whether a session ended"));
    }
    #[cfg(windows)]
    {
        windows_job_state(session).into_state()
    }
    #[cfg(not(windows))]
    {
        // A session that Windows recorded has no scope to ask about.
        if session.boot.is_some() || !session.unit.ends_with(".scope") {
            return ScopeState::CannotTell(format!(
                "{} was recorded by `ckpt ws run` on Windows; Linux cannot tell whether it ended",
                session.unit
            ));
        }
        if session.runner.as_deref().is_some_and(runner_alive) {
            return ScopeState::Running { processes: None };
        }
        scope_state(&session.unit)
    }
}

/// Did Windows start again since the session began on this machine, so that
/// only that keeps its end from being known (a person may say it ended:
/// `ws release`)? Always `false` elsewhere.
pub fn restarted_since(session: &Session) -> bool {
    #[cfg(windows)]
    {
        windows_job_state(session) == JobVerdict::Restarted
    }
    #[cfg(not(windows))]
    {
        let _ = session;
        false
    }
}

/// What `ws release` clears of `session` along with the release, in the
/// same update:
/// - a session shown to have ended, with or without `--undo` (under
///   `--undo` its implied release is taken back, PR #37 review, finding 2;
///   either way a Windows record goes back to schema 1, and nothing is left
///   to read as an earlier boot's after a restart);
/// - under a plain release only, a Windows session of an earlier boot of
///   this machine, on the person's word (a copy of the machine sharing the
///   store could still run it).
///
/// `--undo` never clears a session whose end is not known (an earlier
/// boot's, or one that cannot be told). Returns the unit to clear, and
/// whether the session is of an earlier boot.
pub fn release_clears(session: &Session, undo: bool) -> (Option<&str>, bool) {
    let earlier_boot = restarted_since(session);
    let clear = if earlier_boot {
        !undo
    } else {
        session_state(session) == ScopeState::Ended
    };
    (clear.then_some(session.unit.as_str()), earlier_boot)
}

#[cfg(windows)]
fn windows_job_state(session: &Session) -> JobVerdict {
    use checkpoint_fs::ProcessProbe;
    let now = own_boot();
    judge_job_session(
        session,
        now.as_deref(),
        |pid| match checkpoint_fs::windows_process_probe(pid) {
            ProcessProbe::Absent => RunnerProbe::Absent,
            ProcessProbe::Present(created) => RunnerProbe::Present(created),
            ProcessProbe::Unknown => RunnerProbe::Unknown,
        },
    )
}

/// What a look at a process id answered (Windows' `ProcessProbe`, here so
/// that the rule below is tested on every system).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerProbe {
    /// No such process.
    Absent,
    /// A live process, with its creation time when it could be read.
    Present(Option<String>),
    /// It could not be asked.
    Unknown,
}

/// The Windows answer about a session ([`judge_job_session`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobVerdict {
    Running,
    Ended,
    /// Windows started again on this machine since the session began. Every
    /// process of that boot is gone here, but a copy of this machine (the same
    /// installation id) that shares the store could still run it, so it is
    /// not read as ended; a person may say so.
    Restarted,
    CannotTell(String),
}

impl JobVerdict {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn into_state(self) -> ScopeState {
        match self {
            JobVerdict::Running => ScopeState::Running { processes: None },
            JobVerdict::Ended => ScopeState::Ended,
            JobVerdict::Restarted => ScopeState::CannotTell(
                "it was recorded by `ckpt ws run` in an earlier boot of this machine; a copy of \
                 this machine that shares the store could still run it. If nothing of it runs \
                 any more, `ckpt ws release` clears it on your say-so"
                    .to_string(),
            ),
            JobVerdict::CannotTell(why) => ScopeState::CannotTell(why),
        }
    }
}

/// The Windows rule (DESIGN §6, with the boot correction of §13). The job
/// that holds the session's processes is killed by the kernel when its one
/// handle closes, and only the runner holds it; so the session is live
/// exactly while the runner is.
///
/// - Not recorded by a Windows `ws run` (no boot), a runner that is not
///   `<pid>:<creation time>`, a boot that is not `<guid>/<boot id>`, this
///   boot that cannot be read, or another installation's machine id: cannot
///   tell. A pid means nothing there.
/// - The runner (same pid, same creation time) alive: running.
/// - The pid gone, or held by a process created at another time: in the
///   same boot, ended; in another boot of this machine,
///   [`JobVerdict::Restarted`], never ended.
/// - A pid that cannot be asked about, or whose creation time cannot be
///   read: cannot tell, in any boot.
///
/// `now_boot` is this boot (`<guid>/<boot id>`); `probe` asks about a pid.
pub fn judge_job_session(
    session: &Session,
    now_boot: Option<&str>,
    probe: impl FnOnce(u32) -> RunnerProbe,
) -> JobVerdict {
    let Some(recorded) = session.boot.as_deref() else {
        return JobVerdict::CannotTell(format!(
            "{} was not recorded by `ckpt ws run` on Windows",
            session.unit
        ));
    };
    let runner = session.runner.as_deref().and_then(|runner| {
        let (pid, created) = runner.split_once(':')?;
        Some((pid.parse::<u32>().ok()?, creation_time(created)?))
    });
    let Some((pid, created)) = runner else {
        return JobVerdict::CannotTell(format!(
            "the process that started {} is not recorded in a form Windows can ask about",
            session.unit
        ));
    };
    let Some((then_machine, then_boot)) = parse_boot(recorded) else {
        return JobVerdict::CannotTell(format!("the session's boot is not understood: {recorded}"));
    };
    let Some((now_machine, now_boot)) = now_boot.and_then(parse_boot) else {
        return JobVerdict::CannotTell(
            "this machine's installation id or boot cannot be read".to_string(),
        );
    };
    if !then_machine.eq_ignore_ascii_case(now_machine) {
        return JobVerdict::CannotTell(format!(
            "it was recorded on another Windows installation ({then_machine})"
        ));
    }
    let gone = match probe(pid) {
        RunnerProbe::Present(Some(now)) => match creation_time(&now) {
            Some(now) if now == created => return JobVerdict::Running,
            Some(_) => true,
            None => false,
        },
        RunnerProbe::Absent => true,
        RunnerProbe::Present(None) | RunnerProbe::Unknown => false,
    };
    match (gone, then_boot == now_boot) {
        (true, true) => JobVerdict::Ended,
        (true, false) => JobVerdict::Restarted,
        (false, _) => JobVerdict::CannotTell(format!(
            "process {pid} runs or cannot be asked about, and whether it is the one that \
             started the session cannot be read"
        )),
    }
}

/// A process creation time as recorded (FILETIME ticks): a positive number.
fn creation_time(text: &str) -> Option<u64> {
    text.parse::<u64>().ok().filter(|&ticks| ticks > 0)
}

/// `<machine guid>/<boot id>`: a guid with no `/` and a positive boot id.
fn parse_boot(text: &str) -> Option<(&str, i64)> {
    let (machine, boot) = text.split_once('/')?;
    let boot = boot.parse::<i64>().ok().filter(|&boot| boot > 0)?;
    (!machine.is_empty()).then_some((machine, boot))
}

/// A fresh name for a session of `workspace_id`: the random part keeps a
/// name from ever being reused for a later session (H117). Linux: the
/// scope's; Windows: `job:<random>`.
pub fn new_unit(workspace_id: &str) -> Result<String, CheckpointError> {
    let bytes = random_bytes_from(&GetrandomSource, 6)?;
    let random: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(if cfg!(windows) {
        format!("job:{random}")
    } else {
        format!("ckpt-ws-{workspace_id}-{random}.scope")
    })
}

/// Is a user systemd reachable (what `ws run` needs)? `Err` says why not.
pub fn user_systemd() -> Result<(), String> {
    let out = systemctl(&["--user", "show", "--property=Version", "--value"])?;
    if out.status.success() && !out.stdout.trim_ascii().is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the user's systemd did not answer ({})",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The `systemd-run` arguments that make it pass the command's arguments
/// on as given. systemd 254 and later expand `$NAME`, `${NAME}` and `$$` in
/// a scope's command line, and gained `--expand-environment=` in the same
/// release to turn that off; an older one expands nothing and has no such
/// option. So the option is passed exactly when `systemd-run --help` lists
/// it. `Err` when systemd-run could not be asked: then whether it expands
/// cannot be told.
pub fn systemd_run_verbatim_args() -> Result<Vec<&'static str>, String> {
    let mut command = Command::new("systemd-run");
    command
        .arg("--help")
        .env("SYSTEMD_PAGER", "cat")
        .stdin(Stdio::null());
    let out = crate::git::output_within(&mut command, crate::git::subprocess_timeout_secs())
        .map_err(|err| err.reason("systemd-run"))?;
    if !out.status.success() {
        return Err(format!(
            "systemd-run --help failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(
        if String::from_utf8_lossy(&out.stdout).contains("--expand-environment") {
            vec!["--expand-environment=no"]
        } else {
            Vec::new()
        },
    )
}

/// The scope's state once its command has exited. An active scope with no
/// process left is one systemd is still collecting (H117). Give systemd a
/// moment to finish, so a session that ended is recorded as ended rather than
/// left for a later stale reclaim. A scope that still holds processes is
/// never waited on.
pub fn settled_scope_state(unit: &str) -> ScopeState {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match scope_state(unit) {
            ScopeState::Running { processes: Some(0) } if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            state => return state,
        }
    }
}

/// Ask systemd about `unit`. Only "not found" and "inactive or failed with
/// no process left" read as [`ScopeState::Ended`]; any error, any unknown
/// state, and an active scope (empty or not) are not. A systemctl that does
/// not answer in time is stopped, and that is cannot-tell too.
pub fn scope_state(unit: &str) -> ScopeState {
    ask_again_while_gone(SCOPE_ASKS, |gone| ask_scope(unit, gone))
}

/// How many times systemd is asked about a scope whose control group was
/// gone by the time it was read.
const SCOPE_ASKS: u32 = 3;

/// Ask again while the control group systemd named was gone when its
/// `cgroup.procs` came to be read. Only systemd removes a scope's group, so
/// the scope changed between the answer and the read (its last process left
/// and systemd collected it); that answer is stale and systemd's next one
/// counts. Gone alone never reads as ended: a group missing at every ask
/// (the cgroup tree mounted elsewhere) stays cannot-tell (H117).
fn ask_again_while_gone(asks: u32, mut ask: impl FnMut(&mut bool) -> ScopeState) -> ScopeState {
    let mut asked = 0;
    loop {
        let mut gone = false;
        let state = ask(&mut gone);
        asked += 1;
        if !gone || asked >= asks {
            return state;
        }
    }
}

/// One ask of [`scope_state`]; `gone` is set when the control group systemd
/// named did not exist when it was read.
fn ask_scope(unit: &str, gone: &mut bool) -> ScopeState {
    let out = match systemctl(&[
        "--user",
        "show",
        "--property=LoadState",
        "--property=ActiveState",
        "--property=ControlGroup",
        unit,
    ]) {
        Ok(out) => out,
        Err(why) => return ScopeState::CannotTell(why),
    };
    if !out.status.success() {
        return ScopeState::CannotTell(format!(
            "systemctl show {unit} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    judge(&String::from_utf8_lossy(&out.stdout), |group| {
        // waits: no, not Windows: there is no systemd to have answered.
        std::fs::read_to_string(format!("/sys/fs/cgroup{group}/cgroup.procs"))
            .map(|text| text.lines().filter(|l| !l.trim().is_empty()).count() as u64)
            .map_err(|err| {
                *gone = err.kind() == std::io::ErrorKind::NotFound;
                err.to_string()
            })
    })
}

/// Run `systemctl <args>` with the subprocess deadline
/// ([`crate::git::SUBPROCESS_TIMEOUT_ENV`]). `Err` says why there is no
/// answer. The times that it says are in UTC.
pub fn systemctl(args: &[&str]) -> Result<std::process::Output, String> {
    let mut command = Command::new("systemctl");
    command.args(args).env("TZ", "UTC").stdin(Stdio::null());
    crate::git::output_within(&mut command, crate::git::subprocess_timeout_secs())
        .map_err(|err| err.reason("systemctl"))
}

/// The decision, apart from where its inputs come from (`show` output and a
/// way to count a control group's processes).
fn judge(show: &str, count: impl FnOnce(&str) -> Result<u64, String>) -> ScopeState {
    let field = |key: &str| {
        show.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .map(str::trim)
    };
    let (Some(load), Some(active)) = (field("LoadState"), field("ActiveState")) else {
        return ScopeState::CannotTell(format!("systemd's answer was not understood: {show:?}"));
    };
    if load == "not-found" {
        return ScopeState::Ended;
    }
    if load != "loaded" {
        return ScopeState::CannotTell(format!("the scope's load state is {load}"));
    }
    let group = field("ControlGroup").unwrap_or("");
    let processes = if group.is_empty() {
        Ok(0)
    } else {
        count(group)
    };
    match (active, processes) {
        ("active" | "activating" | "deactivating" | "reloading" | "refreshing", Ok(n)) => {
            ScopeState::Running { processes: Some(n) }
        }
        ("inactive" | "failed", Ok(0)) => ScopeState::Ended,
        ("inactive" | "failed", Ok(n)) => ScopeState::Running { processes: Some(n) },
        (_, Err(why)) => {
            ScopeState::CannotTell(format!("the scope's processes could not be read: {why}"))
        }
        (other, _) => ScopeState::CannotTell(format!("the scope is {other}")),
    }
}

#[cfg(test)]
#[path = "session/job_tests.rs"]
mod job_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn show(load: &str, active: &str, group: &str) -> String {
        format!("LoadState={load}\nActiveState={active}\nControlGroup={group}\n")
    }

    #[test]
    fn only_not_found_or_inactive_and_empty_reads_as_ended() {
        let none = |_: &str| Ok(0);
        let two = |_: &str| Ok(2);
        assert_eq!(
            judge(&show("not-found", "inactive", ""), none),
            ScopeState::Ended
        );
        assert_eq!(
            judge(&show("loaded", "inactive", ""), none),
            ScopeState::Ended
        );
        assert_eq!(
            judge(&show("loaded", "failed", "/a.scope"), none),
            ScopeState::Ended
        );
        assert_eq!(
            judge(&show("loaded", "active", "/a.scope"), two),
            ScopeState::Running { processes: Some(2) }
        );
        assert_eq!(
            judge(&show("loaded", "active", "/a.scope"), none),
            ScopeState::Running { processes: Some(0) },
            "active but empty: systemd is still collecting it, still in session"
        );
        assert_eq!(
            judge(&show("loaded", "inactive", "/a.scope"), two),
            ScopeState::Running { processes: Some(2) }
        );
    }

    #[test]
    fn anything_not_understood_is_cannot_tell_never_ended() {
        let none = |_: &str| Ok(0);
        let unreadable = |_: &str| Err("permission denied".to_string());
        for answer in [
            String::new(),
            "garbage".to_string(),
            show("masked", "inactive", ""),
            show("loaded", "maintenance", "/a.scope"),
        ] {
            assert!(
                matches!(judge(&answer, none), ScopeState::CannotTell(_)),
                "{answer:?}"
            );
        }
        assert!(matches!(
            judge(&show("loaded", "active", "/a.scope"), unreadable),
            ScopeState::CannotTell(_)
        ));
    }

    #[test]
    fn a_group_gone_when_read_is_asked_again_and_never_ended_alone() {
        let gone = || ScopeState::CannotTell("the scope's processes could not be read".into());
        // Gone once (the scope was collected after systemd answered), then
        // systemd says it ended: ended.
        let mut asked = 0;
        let state = ask_again_while_gone(3, |g| {
            asked += 1;
            *g = asked == 1;
            if asked == 1 {
                gone()
            } else {
                ScopeState::Ended
            }
        });
        assert_eq!((state, asked), (ScopeState::Ended, 2));
        // Gone at every ask: cannot tell, after a bounded number of asks.
        let mut asked = 0;
        let state = ask_again_while_gone(3, |g| {
            asked += 1;
            *g = true;
            gone()
        });
        assert!(matches!(state, ScopeState::CannotTell(_)), "{state:?}");
        assert_eq!(asked, 3);
        // Any other answer is taken as it is, first time.
        let mut asked = 0;
        let state = ask_again_while_gone(3, |_| {
            asked += 1;
            ScopeState::Running { processes: Some(2) }
        });
        assert_eq!(
            (state, asked),
            (ScopeState::Running { processes: Some(2) }, 1)
        );
    }

    #[test]
    fn unit_names_are_fresh_each_time() {
        let a = new_unit("ws-0011").unwrap();
        let b = new_unit("ws-0011").unwrap();
        if cfg!(windows) {
            assert!(a.starts_with("job:") && a.len() == 16, "{a}");
        } else {
            assert!(
                a.starts_with("ckpt-ws-ws-0011-") && a.ends_with(".scope"),
                "{a}"
            );
        }
        assert_ne!(a, b);
    }

    // Process identities come from /proc.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_live_runner_keeps_a_session_whose_scope_does_not_exist_yet() {
        let mine = own_identity().expect("own identity");
        let starting = Session {
            unit: "ckpt-ws-test-never-created.scope".into(),
            started_at: "now".into(),
            runner: Some(mine.clone()),
            boot: None,
            keep: false,
        };
        assert!(matches!(
            session_state(&starting),
            ScopeState::Running { .. }
        ));
        // A pid with another start time is not the runner.
        let (pid, _) = mine.split_once(':').unwrap();
        let reused = Session {
            runner: Some(format!("{pid}:1")),
            ..starting
        };
        assert!(!matches!(
            session_state(&reused),
            ScopeState::Running { .. }
        ));
    }
}

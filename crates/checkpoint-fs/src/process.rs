//! Ending this process, and what the OS says about this host and other
//! processes (Unix).

#[cfg(target_os = "linux")]
mod supervise;
#[cfg(target_os = "linux")]
pub use supervise::{run_supervised, SuperviseError};

/// End this process at once, the way a power cut or `kill -9` would: no
/// unwinding, no destructors, no buffered output flushed, and no core dump,
/// so no crash reporter is started. Unix sends SIGKILL to the process;
/// elsewhere it is `abort()`. Tests' crash points use it, through
/// `checkpoint_format::seam::set_crash_death`.
pub fn die_without_core() -> ! {
    #[cfg(unix)]
    {
        use rustix::process::{getpid, kill_process, Signal};
        if kill_process(getpid(), Signal::KILL).is_ok() {
            // Linux handles the signal before kill(2) returns, macOS may do so
            // a little later: `abort()` must not get there first. The wait
            // ends because the first process of a PID namespace ignores it.
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
    }
    std::process::abort()
}

/// This host's node name as the kernel reports it (`uname(2)`), or `None`
/// when it is empty or not UTF-8. The store's lock owner identity uses it on
/// Unix systems other than Linux: no environment variable, no child process.
#[cfg(unix)]
pub fn host_node_name() -> Option<String> {
    let name = rustix::system::uname();
    let text = name.nodename().to_str().ok()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// What `kill(pid, 0)` says about a pid on this host.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidProbe {
    /// `ESRCH`: no process has this pid.
    Absent,
    /// The pid exists: the call succeeded, or `EPERM` (it belongs to another
    /// user).
    Present,
    /// Anything else, including a pid that is not a positive `pid_t`.
    Unknown,
}

/// `kill(pid, 0)` without sending a signal. Only `ESRCH` proves absence;
/// callers deciding whether a lock owner is dead treat [`PidProbe::Unknown`]
/// as alive.
#[cfg(unix)]
pub fn pid_probe(pid: i64) -> PidProbe {
    // Only a positive pid names one process: kill(2) reads 0 as this
    // process group and a negative value as a group or every process.
    let Some(pid) = i32::try_from(pid)
        .ok()
        .filter(|raw| *raw > 0)
        .and_then(rustix::process::Pid::from_raw)
    else {
        return PidProbe::Unknown;
    };
    match rustix::process::test_kill_process(pid) {
        Ok(()) => PidProbe::Present,
        Err(rustix::io::Errno::PERM) => PidProbe::Present,
        Err(rustix::io::Errno::SRCH) => PidProbe::Absent,
        Err(_) => PidProbe::Unknown,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn this_host_has_a_node_name() {
        let name = host_node_name().expect("uname reports a node name");
        assert!(!name.is_empty());
        assert_eq!(name, name.trim());
    }

    #[test]
    fn this_process_is_present() {
        assert_eq!(pid_probe(i64::from(std::process::id())), PidProbe::Present);
    }

    #[test]
    fn a_reaped_child_is_absent() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = i64::from(child.id());
        child.wait().unwrap();
        // Linux and macOS hand out pids in sequence, so a reaped child's pid
        // is not reused this soon.
        assert_eq!(pid_probe(pid), PidProbe::Absent);
    }

    #[test]
    fn pids_that_are_not_positive_pid_t_values_are_unknown() {
        for pid in [0, -1, i64::from(i32::MAX) + 1, i64::MIN] {
            assert_eq!(pid_probe(pid), PidProbe::Unknown, "{pid}");
        }
    }
}

//! Linux child ownership for a dedicated command runner.
use rustix::io::Errno;
use rustix::process::{child_subreaper, set_child_subreaper, wait, Pid, WaitOptions};
use std::io;
use std::process::{Command, ExitStatus};

/// Distinguish a failed launch from a child whose outcome is unknown.
#[derive(Debug)]
pub enum SuperviseError {
    BeforeSpawn(io::Error),
    Wait(io::Error),
}

/// Run one foreground command and report whether all its descendants exited.
///
/// The caller must own the entire process and have no other child jobs.
/// Linux reparents orphaned descendants here before the direct child's exit
/// is observable, even across process groups and double forks. The second
/// return value is false if any might still be alive. Leave them running
/// and retain ownership for the operator to reconcile in that case.
pub fn run_supervised(command: &mut Command) -> Result<(ExitStatus, bool), SuperviseError> {
    // PR_SET_CHILD_SUBREAPER takes a boolean. Rustix represents 1 as Pid::INIT.
    let enable = child_subreaper()
        .map_err(|e| SuperviseError::BeforeSpawn(e.into()))?
        .is_none();
    if enable {
        set_child_subreaper(Some(Pid::INIT)).map_err(|e| SuperviseError::BeforeSpawn(e.into()))?;
    }
    let result = command
        .spawn()
        .map_err(SuperviseError::BeforeSpawn)
        .and_then(|mut child| child.wait().map_err(SuperviseError::Wait))
        .map(|status| (status, drained()));
    if enable && set_child_subreaper(None).is_err() {
        return result.map(|(status, _)| (status, false));
    }
    result
}

fn drained() -> bool {
    // Linux __WALL (linux/wait.h) includes children with non-SIGCHLD
    // exit signals. Bound the work even if a live child keeps forking.
    let all = WaitOptions::from_bits_retain(0x4000_0000);
    for _ in 0..1024 {
        match wait(WaitOptions::NOHANG | all) {
            Ok(Some(_)) => continue,
            Err(Errno::CHILD) => return true,
            Ok(None) | Err(_) => return false,
        }
    }
    false
}

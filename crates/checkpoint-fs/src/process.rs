//! Ending this process.

/// End this process at once, the way a power cut or `kill -9` would: no
/// unwinding, no destructors, no buffered output flushed, and no core dump,
/// so no crash reporter is started. Unix sends SIGKILL to the process;
/// elsewhere it is `abort()`. Tests' crash points use it, through
/// `checkpoint_format::seam::set_crash_death`.
pub fn die_without_core() -> ! {
    #[cfg(unix)]
    {
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    }
    // A SIGKILL sent to this process is handled before kill(2) returns to it,
    // so this is reached only where there is no SIGKILL or the call failed.
    std::process::abort()
}

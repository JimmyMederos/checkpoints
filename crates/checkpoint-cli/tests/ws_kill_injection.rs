//! Syscall-boundary crash recovery, without product crash/pause seams.
//!
//! Linux prerequisites: strace with signal injection, Python 3 with pidfds.
//! Missing tracing support prints `SKIPPED (`; the Linux CI rejects that marker.
//! Each call is allowed to complete, then its calling process is stopped before
//! further user-space instructions. Caller mode kills that process (a Git child
//! can fail while ckpt handles its error); tree mode kills all traced processes.
//! This is process-crash testing, not a power-loss/cache-persistence simulation.
//!
//! The default is a deterministic stride through each counted process, including
//! its first and last mutation. `CKPT_KILL_FULL=1` schedules every counted position
//! in all four worlds, both modes and all four owner actions. Full mode rejects
//! selection overrides. Every selected position must actually be killed exactly
//! once per mode/action; divergence and missing positions fail, never skip.
//!
//! Reproduction controls (explicitly partial coverage): `CKPT_KILL_WORLD`
//! (NewFast, NewSlow, RestorePlain, RestoreLinked), `CKPT_KILL_MODE` (Caller,Tree),
//! `CKPT_KILL_ACTION` (Nothing,StageEdit,Commit,DeleteTree), `CKPT_KILL_STRIDE`,
//! and `CKPT_KILL_MATCH` (substring of syscall/path or position key).
//! `CKPT_KILL_ARTIFACTS` selects the parent of a new owned artifact directory;
//! failed runs retain their trace/output, successful replay artifacts are removed.
//! Each run prints its exact scope, cardinalities, timing and artifact directory.
#![cfg(target_os = "linux")]

#[path = "kill_injection/campaign.rs"]
mod campaign;
#[path = "kill_injection/oracle.rs"]
mod oracle;
#[path = "kill_injection/trace.rs"]
mod trace;
#[path = "kill_injection/worlds.rs"]
mod worlds;

#[test]
fn non_crashed_worlds_satisfy_the_recovery_oracle() {
    campaign::controls();
}

#[test]
fn every_scheduled_syscall_boundary_is_killed_and_checked() {
    campaign::run();
}

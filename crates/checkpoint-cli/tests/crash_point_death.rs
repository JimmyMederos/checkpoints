//! An armed crash point kills `ckpt` with SIGKILL, not abort().
//!
//! abort() dumps core, and where core dumps are piped to a crash reporter
//! (apport, systemd-coredump) each crash point would start a helper running
//! as root. The holder scan cannot inspect it, so the crash suites' recovery
//! steps answered "cannot tell" on such machines. `ckpt` installs
//! `checkpoint_fs::process::die_without_core` as the crash points' death.
#![cfg(unix)]

use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ckpt(home: &PathBuf, proj: &PathBuf, args: &[&str], crash_at: Option<&str>) -> Output {
    let mut command = Command::new(BIN);
    command
        .current_dir(proj)
        .args(args)
        .env("HOME", home)
        .env("PWD", proj)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
        .env_remove("CHECKPOINT_CRASH_AT");
    if let Some(seam) = crash_at {
        command
            .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", seam);
    }
    command.output().expect("spawn ckpt")
}

#[test]
fn an_armed_crash_point_kills_ckpt_with_sigkill() {
    let base = std::env::temp_dir().join(format!("ckpt-crash-death-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let scratch = Scratch(base);
    let home = scratch.0.join("home");
    let proj = home.join("proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("README.md"), "the project\n").unwrap();

    let out = ckpt(&home, &proj, &["init", "--project", "demo"], None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let seam = "save:record-written-head-unmoved";
    let out = ckpt(&home, &proj, &["save"], Some(seam));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("CRASH-POINT {seam}")),
        "the crash point was not reached: {stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.signal(),
        Some(9),
        "ckpt must die by SIGKILL at {seam}, got {}",
        out.status
    );
    assert!(!out.status.core_dumped(), "no core may be dumped");
}

//! The helper as `ckpt` runs it: through `sudo -n`. These need passwordless
//! sudo and print SKIPPED without it, like the other privileged tests.

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_ckpt-holder-scan");

fn sudo_available() -> bool {
    Command::new("sudo")
        .args(["-n", "true"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ckpt-holder-scan-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn records(stdout: &[u8]) -> Vec<(String, String, String)> {
    let mut fields = stdout.split(|b| *b == 0);
    let mut out = Vec::new();
    while let (Some(pid), Some(kind), Some(text)) = (fields.next(), fields.next(), fields.next()) {
        out.push((
            String::from_utf8_lossy(pid).into_owned(),
            String::from_utf8_lossy(kind).into_owned(),
            String::from_utf8_lossy(text).into_owned(),
        ));
    }
    out
}

#[test]
fn without_sudo_it_refuses() {
    let out = Command::new(BIN)
        .arg("1")
        .env_remove("SUDO_UID")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
}

#[test]
fn a_non_pid_argument_refuses_the_whole_run() {
    if !sudo_available() {
        eprintln!("SKIPPED: a_non_pid_argument_refuses_the_whole_run needs passwordless sudo");
        return;
    }
    let out = Command::new("sudo")
        .args(["-n", BIN, "1", "$(id)"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
}

#[test]
fn it_reports_the_callers_process_and_nothing_of_roots() {
    if !sudo_available() {
        eprintln!(
            "SKIPPED: it_reports_the_callers_process_and_nothing_of_roots needs passwordless sudo"
        );
        return;
    }
    let dir = scratch("holder");
    let held = dir.join("held.bin");
    std::fs::write(&held, b"x").unwrap();
    // A process of ours working in the tree with a file open.
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("exec 3<held.bin; exec sleep 30")
        .current_dir(&dir)
        .spawn()
        .unwrap();
    // Let the shell open the file and exec sleep.
    let fd_ready = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::read_dir(format!("/proc/{}/fd", child.id()))
            .map(|d| {
                d.flatten().any(|e| {
                    std::fs::read_link(e.path())
                        .map(|t| t == held)
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });
    assert!(fd_ready, "child never opened the file");

    let pid = child.id().to_string();
    let out = Command::new("sudo")
        .args(["-n", BIN, &pid, "1"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recs = records(&out.stdout);
    let dir_text = dir.to_string_lossy().into_owned();
    let held_text = held.to_string_lossy().into_owned();
    assert!(
        recs.iter()
            .any(|(p, k, t)| p == &pid && k == "cwd" && t == &dir_text),
        "{recs:?}"
    );
    assert!(
        recs.iter()
            .any(|(p, k, t)| p == &pid && k == "fd" && t == &held_text),
        "{recs:?}"
    );
    assert!(
        recs.iter().any(|(p, k, _)| p == &pid && k == "maps"),
        "{recs:?}"
    );
    // pid 1 belongs to root: it is never reported to a non-root caller.
    assert!(recs.iter().all(|(p, _, _)| p != "1"), "{recs:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

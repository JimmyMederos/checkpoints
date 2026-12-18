//! Who is a lock's holder, exactly? A pid is not an identity: pids are reused,
//! and a pid from another PID namespace (containers sharing a store over a
//! bind mount share a hostname and not a pid space) cannot be looked up at
//! all. A lock may be taken over only from a holder that is PROVABLY dead.
#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Command;

use checkpoint_store::StoreLock;

fn temp_root(tag: &str) -> checkpoint_testdir::TestDir {
    let dir = std::env::temp_dir().join(format!("ckpt-lock-identity-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    checkpoint_testdir::TestDir::adopt(dir)
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap()
        .trim()
        .to_string()
}

fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// Field 22 of /proc/<pid>/stat, counted from the last ')'.
fn start_time(pid: u32) -> String {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    text.rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .to_string()
}

fn pid_ns() -> String {
    std::fs::read_link("/proc/self/ns/pid")
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn plant(root: &Path, pid: u32, extra: &str) {
    std::fs::write(
        root.join("lock.json"),
        format!(
            "{{\"command\":\"them\",\"host\":\"{}\",\"pid\":{pid}{extra},\
             \"started_at\":\"2026-10-21T00:00:00.000Z\"}}",
            hostname()
        ),
    )
    .unwrap();
}

#[test]
fn a_live_pid_with_a_different_start_time_is_a_dead_holder() {
    let root = temp_root("reused");
    // This process has the same pid as the former holder but a different start time.
    plant(
        &root,
        std::process::id(),
        &format!(
            ",\"pid_start\":\"1\",\"pid_ns\":\"{}\",\"boot_id\":\"{}\"",
            pid_ns(),
            boot_id()
        ),
    );
    let mut lock = StoreLock::new(&root).unwrap();
    lock.acquire("me").expect("a reused pid is a dead holder");
    assert!(lock
        .notices()
        .iter()
        .any(|n| n.kind == "stale-lock-reclaimed"));
    lock.release().unwrap();
}

#[test]
fn a_live_pid_with_the_recorded_start_time_is_the_holder() {
    let root = temp_root("same-start");
    plant(
        &root,
        std::process::id(),
        &format!(
            ",\"pid_start\":\"{}\",\"pid_ns\":\"{}\",\"boot_id\":\"{}\"",
            start_time(std::process::id()),
            pid_ns(),
            boot_id()
        ),
    );
    let mut lock = StoreLock::new(&root).unwrap();
    let error = lock.acquire("me").expect_err("the holder is alive");
    assert_eq!(error.code, "lock/held");
}

#[test]
fn a_pid_from_another_pid_namespace_is_never_judged_dead() {
    let root = temp_root("other-ns");
    // No such pid HERE, but the stamp comes from a pid space we cannot see:
    // "no such process" says nothing about it.
    plant(
        &root,
        dead_pid(),
        &format!(
            ",\"pid_ns\":\"pid:[4026539999]\",\"boot_id\":\"{}\"",
            boot_id()
        ),
    );
    let mut lock = StoreLock::new(&root).unwrap();
    let error = lock.acquire("me").expect_err("not provably dead");
    assert_eq!(error.code, "lock/held");
    assert!(root.join("lock.json").exists(), "left untouched");
}

#[test]
fn a_dead_pid_in_our_own_namespace_is_reclaimed() {
    let root = temp_root("same-ns");
    plant(
        &root,
        dead_pid(),
        &format!(",\"pid_ns\":\"{}\",\"boot_id\":\"{}\"", pid_ns(), boot_id()),
    );
    let mut lock = StoreLock::new(&root).unwrap();
    lock.acquire("me").expect("provably dead");
    lock.release().unwrap();
}

#[test]
fn an_older_stamp_without_boot_identity_is_never_reclaimed() {
    let root = temp_root("older");
    plant(&root, std::process::id(), "");
    let mut lock = StoreLock::new(&root).unwrap();
    assert_eq!(lock.acquire("me").unwrap_err().code, "lock/held");
    plant(&root, dead_pid(), "");
    assert_eq!(lock.acquire("me").unwrap_err().code, "lock/held");
}

#[test]
fn the_stamp_records_the_start_time_and_the_namespace() {
    let root = temp_root("records");
    let mut lock = StoreLock::new(&root).unwrap();
    lock.acquire("me").unwrap();
    let text = std::fs::read_to_string(root.join("lock.json")).unwrap();
    assert!(
        text.contains(&format!(
            "\"pid_start\":\"{}\"",
            start_time(std::process::id())
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!("\"pid_ns\":\"{}\"", pid_ns())),
        "{text}"
    );
    lock.release().unwrap();
    assert!(!root.join("lock.json").exists());
    assert!(
        root.join("lock.guard").exists(),
        "the guard file is long-lived and never removed"
    );
}

fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn a_different_boot_with_the_same_hostname_is_never_reclaimed() {
    let root = temp_root("other-boot");
    // The other machine may be live even when its PID is absent here.
    plant(
        &root,
        dead_pid(),
        &format!(
            ",\"pid_ns\":\"{}\",\"boot_id\":\"00000000-dead-beef-0000-000000000000\"",
            pid_ns()
        ),
    );
    let stamp = std::fs::read(root.join("lock.json")).unwrap();
    let mut lock = StoreLock::new(&root).unwrap();
    assert_eq!(lock.acquire("me").unwrap_err().code, "lock/held");
    assert_eq!(std::fs::read(root.join("lock.json")).unwrap(), stamp);
}

#[test]
fn the_same_boot_with_a_live_pid_and_start_time_is_the_holder() {
    let root = temp_root("same-boot");
    plant(
        &root,
        std::process::id(),
        &format!(
            ",\"pid_start\":\"{}\",\"pid_ns\":\"{}\",\"boot_id\":\"{}\"",
            start_time(std::process::id()),
            pid_ns(),
            boot_id()
        ),
    );
    let mut lock = StoreLock::new(&root).unwrap();
    assert_eq!(lock.acquire("me").unwrap_err().code, "lock/held");
}

#[test]
fn the_stamp_records_the_boot() {
    let root = temp_root("records-boot");
    let mut lock = StoreLock::new(&root).unwrap();
    lock.acquire("me").unwrap();
    let text = std::fs::read_to_string(root.join("lock.json")).unwrap();
    assert!(
        text.contains(&format!("\"boot_id\":\"{}\"", boot_id())),
        "{text}"
    );
    lock.release().unwrap();
}

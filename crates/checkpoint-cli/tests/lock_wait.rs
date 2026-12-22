//! A verb that finds the store lock held WAITS for it (bounded), and when the
//! wait runs out it says so with its own exit code.
//!
//! Many agents save into one store at once; the lock is held for only as long
//! as it takes to publish a record, so a short wait always wins. Exit code 4
//! means "the store is busy, run it again": distinct from 1 (refused) and 3
//! (cannot tell).
#![cfg(unix)]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ws_sandbox::{write, Out, Sandbox, BIN};

/// Far enough below the 30 s a verb waits when nothing says otherwise to show
/// that a shorter wait was used; the rest is room for a loaded machine.
const NOT_THE_DEFAULT_WAIT: Duration = Duration::from_secs(25);

fn host() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap()
        .trim()
        .to_string()
}

fn spawn(sb: &Sandbox, args: &[&str], envs: &[(&str, &str)]) -> Child {
    Command::new(BIN)
        .current_dir(sb.project())
        .args(args)
        .env_remove("CKPT_LOCK_TIMEOUT")
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ckpt")
}

fn finish(child: Child) -> Out {
    let output = child.wait_with_output().expect("wait for ckpt");
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn run(sb: &Sandbox, args: &[&str], envs: &[(&str, &str)]) -> Out {
    finish(spawn(sb, args, envs))
}

fn assert_verify_intact(sb: &Sandbox, records: usize) {
    let out = sb.ckpt(&["verify"]);
    assert!(
        out.code == 0 && out.stdout.contains("INTACT"),
        "verify: exit {}:\n{}{}",
        out.code,
        out.stdout,
        out.stderr
    );
    assert!(
        out.stdout.contains(&format!("checked {records} record(s)")),
        "expected {records} records:\n{}",
        out.stdout
    );
}

// ---------------------------------------------------------------------------
// many writers, one store
// ---------------------------------------------------------------------------

const WRITERS: usize = 16;

#[test]
fn sixteen_parallel_saves_on_one_store_all_succeed() {
    let sb = Sandbox::bare("lock-wait-save");
    let store = sb.store();
    let trees: Vec<PathBuf> = (0..WRITERS)
        .map(|i| {
            let dir = sb.0.join(format!("tree-{i}"));
            write(&dir, "shared.txt", "the same in every tree\n");
            write(&dir, "own.txt", &format!("tree number {i}\n"));
            dir
        })
        .collect();
    let children: Vec<Child> = trees
        .iter()
        .map(|dir| {
            spawn(
                &sb,
                &[
                    "save",
                    "--store",
                    store.to_str().unwrap(),
                    "--files",
                    "--root",
                    dir.to_str().unwrap(),
                ],
                &[],
            )
        })
        .collect();
    for (i, child) in children.into_iter().enumerate() {
        let out = finish(child);
        assert_eq!(out.code, 0, "save {i}: {}{}", out.stdout, out.stderr);
    }
    assert_verify_intact(&sb, WRITERS);
}

#[test]
fn sixteen_parallel_ws_saves_of_different_trees_all_succeed() {
    let sb = Sandbox::new("lock-wait-ws");
    let names: Vec<String> = (0..WRITERS).map(|i| format!("ws{i}")).collect();
    for (i, name) in names.iter().enumerate() {
        let tree = sb.tree(name);
        write(&tree, "own.txt", &format!("workspace {i}\n"));
        sb.adopt(&tree);
    }
    let children: Vec<Child> = names
        .iter()
        .map(|name| spawn(&sb, &["ws", "save", name], &[]))
        .collect();
    for (name, child) in names.iter().zip(children) {
        let out = finish(child);
        assert_eq!(out.code, 0, "ws save {name}: {}{}", out.stdout, out.stderr);
    }
    // The project's own save plus one per workspace.
    assert_verify_intact(&sb, 1 + WRITERS);
}

// ---------------------------------------------------------------------------
// a holder that outlasts the wait
// ---------------------------------------------------------------------------

/// Plant a lock stamp as a live holder on this host would: our own pid is
/// alive for as long as the test runs.
fn plant_lock(sb: &Sandbox, pid: u32, host: &str) -> PathBuf {
    let path = sb.store().join("lock.json");
    fs::write(
        &path,
        format!(
            "{{\"command\":\"checkpoint\",\"host\":\"{host}\",\"pid\":{pid},\
             \"started_at\":\"2026-10-21T00:00:00.000Z\"}}"
        ),
    )
    .unwrap();
    path
}

fn save_args<'a>(root: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["save", "--files", "--root", root];
    args.extend_from_slice(extra);
    args
}

fn busy_sandbox(tag: &str) -> (Sandbox, PathBuf) {
    let sb = Sandbox::bare(tag);
    write(&sb.project(), "a.txt", "a\n");
    let lock = plant_lock(&sb, std::process::id(), &host());
    (sb, lock)
}

#[test]
fn a_holder_that_outlasts_the_timeout_gives_exit_4() {
    let (sb, lock) = busy_sandbox("lock-wait-timeout");
    let started = Instant::now();
    let out = run(&sb, &save_args(".", &["--lock-timeout", "1"]), &[]);
    let took = started.elapsed();
    assert_eq!(out.code, 4, "{}{}", out.stdout, out.stderr);
    assert!(
        took >= Duration::from_millis(900),
        "gave up early: {took:?}"
    );
    assert!(took < NOT_THE_DEFAULT_WAIT, "waited too long: {took:?}");
    // One plain sentence, naming the holder; the JSON detail stays out of it.
    // (Plus the one `hint:` line every refusal with detail carries.)
    let lines: Vec<&str> = out.stderr.trim().lines().collect();
    assert!(lines.len() <= 2, "{lines:?}");
    let line = lines[0];
    assert!(line.starts_with("REFUSED [lock/timeout] "), "{line}");
    assert!(
        line.contains(&format!("pid {} on {}", std::process::id(), host())),
        "{line}"
    );
    assert!(!line.contains('{'), "no JSON in the human line: {line}");
    assert!(lock.exists(), "the foreign lock must be left alone");
    assert!(sb.head("main").is_none(), "nothing was saved");
}

#[test]
fn json_mode_carries_the_detail() {
    let (sb, _lock) = busy_sandbox("lock-wait-json");
    let out = run(&sb, &save_args(".", &["--lock-timeout=0", "--json"]), &[]);
    assert_eq!(out.code, 4, "{}{}", out.stdout, out.stderr);
    // The envelope on stdout carries the detail; stderr stays the sentence.
    assert!(
        out.stdout.contains("\"code\": \"lock/timeout\""),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("\"exit\": 4"), "{}", out.stdout);
    assert!(out.stdout.contains("\"retryable\": true"), "{}", out.stdout);
    assert!(out.stdout.contains("\"pid\""), "{}", out.stdout);
    assert!(!out.stderr.contains('{'), "{}", out.stderr);
}

#[test]
fn zero_means_do_not_wait() {
    let (sb, _lock) = busy_sandbox("lock-wait-zero");
    let started = Instant::now();
    let out = run(&sb, &save_args(".", &["--lock-timeout", "0"]), &[]);
    assert_eq!(out.code, 4, "{}{}", out.stdout, out.stderr);
    assert!(started.elapsed() < NOT_THE_DEFAULT_WAIT);
}

#[test]
fn the_environment_sets_the_timeout_and_the_flag_wins() {
    let (sb, _lock) = busy_sandbox("lock-wait-env");
    let started = Instant::now();
    let out = run(&sb, &save_args(".", &[]), &[("CKPT_LOCK_TIMEOUT", "0")]);
    assert_eq!(out.code, 4, "{}{}", out.stdout, out.stderr);
    assert!(started.elapsed() < NOT_THE_DEFAULT_WAIT);
    // The flag overrides the environment.
    let started = Instant::now();
    let out = run(
        &sb,
        &save_args(".", &["--lock-timeout", "1"]),
        &[("CKPT_LOCK_TIMEOUT", "600")],
    );
    assert_eq!(out.code, 4, "{}{}", out.stdout, out.stderr);
    assert!(started.elapsed() < NOT_THE_DEFAULT_WAIT);
}

#[test]
fn a_malformed_timeout_is_a_usage_refusal() {
    let (sb, _lock) = busy_sandbox("lock-wait-bad");
    for bad in ["soon", "-3", "1e9999"] {
        let out = run(&sb, &save_args(".", &["--lock-timeout", bad]), &[]);
        // A usage error: exit 2 (the same table as every other bad flag value).
        assert_eq!(out.code, 2, "{bad}: {}{}", out.stdout, out.stderr);
        assert!(out.stderr.contains("cli/usage"), "{bad}: {}", out.stderr);
    }
}

#[test]
fn a_holder_that_lets_go_in_time_is_waited_for() {
    let (sb, lock) = busy_sandbox("lock-wait-release");
    let child = spawn(&sb, &save_args(".", &["--lock-timeout", "30"]), &[]);
    std::thread::sleep(Duration::from_millis(700));
    fs::remove_file(&lock).unwrap();
    let out = finish(child);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(sb.head("main").is_some());
}

// ---------------------------------------------------------------------------
// stale locks
// ---------------------------------------------------------------------------

/// A pid that belonged to a process which has exited.
fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

#[test]
fn a_dead_local_holder_is_reclaimed_without_waiting() {
    let sb = Sandbox::bare("lock-wait-stale");
    write(&sb.project(), "a.txt", "a\n");
    let mut lock = checkpoint_store::StoreLock::new(&sb.store()).unwrap();
    lock.acquire("checkpoint").unwrap();
    let path = lock.file().to_path_buf();
    let mut stamp = checkpoint_format::parse_json(&fs::read_to_string(&path).unwrap()).unwrap();
    let checkpoint_format::JsonValue::Object(fields) = &mut stamp else {
        panic!("lock stamp must be an object");
    };
    fields.set(
        "pid",
        checkpoint_format::JsonValue::from(i64::from(dead_pid())),
    );
    lock.release().unwrap();
    fs::write(path, checkpoint_format::canonicalize(&stamp).unwrap()).unwrap();
    let started = Instant::now();
    let out = run(&sb, &save_args(".", &["--lock-timeout", "30"]), &[]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(started.elapsed() < NOT_THE_DEFAULT_WAIT);
    assert!(!sb.store().join("lock.json").exists());
}

#[test]
fn a_holder_on_another_host_is_never_judged_stale() {
    let sb = Sandbox::bare("lock-wait-foreign");
    write(&sb.project(), "a.txt", "a\n");
    let lock = plant_lock(&sb, dead_pid(), "some-other-machine");
    let out = run(&sb, &save_args(".", &["--lock-timeout", "1"]), &[]);
    assert_eq!(out.code, 4, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("on some-other-machine"),
        "{}",
        out.stderr
    );
    assert!(lock.exists());
}

#[test]
fn other_refusals_keep_exit_1_and_the_timeout_is_documented() {
    let sb = Sandbox::bare("lock-wait-exit");
    let out = sb.ckpt(&["load", "nope", "--yes"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let help = sb.ckpt(&["help", "options"]);
    let text = format!("{}{}", help.stdout, help.stderr);
    assert!(text.contains("--lock-timeout"), "{text}");
    assert!(text.contains("CKPT_LOCK_TIMEOUT"), "{text}");
    assert!(text.contains("4 store busy"), "{text}");
}

fn _unused(_: &Path) {}

#[test]
fn the_timeout_message_prints_the_value_it_was_given() {
    let (sb, _lock) = busy_sandbox("lock-wait-fraction");
    let out = run(&sb, &save_args(".", &["--lock-timeout", "1.5"]), &[]);
    assert_eq!(out.code, 4, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("after 1.5 s"), "{}", out.stderr);
}

//! The helper as `ckpt` runs it: through `sudo -n`. These need passwordless
//! sudo and print SKIPPED without it, like the other privileged tests.

#![cfg(target_os = "linux")]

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

fn scratch(tag: &str) -> checkpoint_testdir::TestDir {
    let dir = std::env::temp_dir().join(format!(
        "ckpt-holder-scan-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    checkpoint_testdir::TestDir::adopt(dir)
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
        .args(["--tree", "/tmp", "1"])
        .env_remove("SUDO_UID")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
}

#[test]
fn a_bad_argument_refuses_the_whole_run() {
    if !sudo_available() {
        eprintln!("SKIPPED: a_bad_argument_refuses_the_whole_run needs passwordless sudo");
        return;
    }
    for args in [
        &["--tree", "/tmp", "1", "$(id)"][..],
        &["1", "2"],
        &["--tree", "/", "1"],
        &["--tree", "/tmp", "1"],
        &["--tree", "/tmp", "1", "1"],
    ] {
        let out = Command::new("sudo")
            .arg("-n")
            .arg(BIN)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn a_non_utf8_argument_does_not_panic() {
    use std::os::unix::ffi::OsStrExt;
    let out = Command::new(BIN)
        .args([
            "--tree".as_ref(),
            std::ffi::OsStr::from_bytes(b"/tmp/\xff"),
            "1".as_ref(),
        ])
        .env_remove("SUDO_UID")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
}

/// A child that is killed and reaped when it drops, also when an assertion
/// fails, so it is gone before the scratch directory (made earlier, so
/// dropped later) is removed.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl std::ops::Deref for Reaped {
    type Target = std::process::Child;
    fn deref(&self) -> &std::process::Child {
        &self.0
    }
}

impl std::ops::DerefMut for Reaped {
    fn deref_mut(&mut self) -> &mut std::process::Child {
        &mut self.0
    }
}

/// Start `sh -c script` in `cwd` and wait until it holds `file` open (or,
/// with no file, until it has exec'd sleep).
fn start(script: &str, cwd: &std::path::Path, file: Option<&std::path::Path>) -> Reaped {
    let child = Reaped(
        Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg("sh")
            .args(file)
            .current_dir(cwd)
            .spawn()
            .unwrap(),
    );
    let ready = (0..200).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        let comm =
            std::fs::read_to_string(format!("/proc/{}/comm", child.id())).unwrap_or_default();
        comm.trim() == "sleep"
    });
    assert!(ready, "child never reached sleep");
    child
}

#[test]
fn it_answers_for_the_callers_processes_and_nothing_of_roots() {
    if !sudo_available() {
        eprintln!(
            "SKIPPED: it_answers_for_the_callers_processes_and_nothing_of_roots needs passwordless sudo"
        );
        return;
    }
    use std::os::unix::ffi::OsStrExt;
    let base = scratch("holder");
    let dir = base.join(std::ffi::OsStr::from_bytes(b"tree-\xff"));
    std::fs::create_dir(&dir).unwrap();
    let held = dir.join("held.bin");
    std::fs::write(&held, b"x").unwrap();
    let root = std::path::Path::new("/");
    // Working in the tree; holding a file in it from elsewhere; neither.
    let mut in_tree = start("exec sleep 30", &dir, None);
    let mut holds_file = start("exec 3<\"$1\"; exec sleep 30", root, Some(&held));
    let mut elsewhere = start("exec sleep 30", root, None);
    let pids: Vec<String> = [&in_tree, &holds_file, &elsewhere]
        .iter()
        .map(|c| c.id().to_string())
        .collect();

    let out = Command::new("sudo")
        .arg("-n")
        .arg(BIN)
        .arg("--tree")
        .arg(&dir)
        .args(&pids)
        .arg("1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    for child in [&mut in_tree, &mut holds_file, &mut elsewhere] {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recs = records(&out.stdout);
    let expect = [
        (pids[0].clone(), "hold-cwd".to_string(), String::new()),
        (pids[1].clone(), "hold-fd".to_string(), String::new()),
        (pids[2].clone(), "clear".to_string(), String::new()),
    ];
    for want in &expect {
        assert!(recs.contains(want), "missing {want:?} in {recs:?}");
    }
    // pid 1 belongs to root: never answered for a non-root caller.
    assert!(recs.iter().all(|(p, _, _)| p != "1"), "{recs:?}");
    assert_eq!(recs.len(), 3, "{recs:?}");
    let _ = std::fs::remove_dir_all(&base);
}

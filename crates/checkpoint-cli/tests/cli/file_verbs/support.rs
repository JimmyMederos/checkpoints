use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonValue;

pub(super) const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ckpt-cli-file-{tag}-{}-{}-{}",
            std::process::id(),
            {
                // The clock alone is not unique (a coarse Windows timer gives two
                // parallel tests the same reading); this counter is.
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

pub(super) struct Outcome {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

fn command(program: &Path, cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES")
        .output()
        .unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn run(cwd: &Path, args: &[&str]) -> Outcome {
    command(Path::new(BIN), cwd, args)
}

pub(super) fn run_with_env(cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Outcome {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES");
    for (key, value) in env {
        cmd.env(key, value);
    }
    let output = cmd.output().unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn assert_short_restore_advice(text: &str) -> Vec<&str> {
    let mut commands = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let command = trimmed.trim_start_matches('`');
        let fence = &trimmed[..trimmed.len() - command.len()];
        if !fence.is_empty() && command.starts_with("ckpt ") {
            let command = command.strip_suffix(fence).expect("standalone command");
            assert!(
                !command.contains(fence),
                "more than one command on a line: {line}"
            );
            commands.push(command);
        } else {
            assert!(
                !line.contains("`ckpt "),
                "a command shares a prose line: {line}"
            );
            assert!(
                line.chars().count() <= 400,
                "a prose line of {} characters: {line}",
                line.chars().count()
            );
        }
    }
    commands
}

/// [`run`] that gives up after `seconds` (the process is killed and the code
/// is -9): for a command that, if a guard under test were missing, would wait
/// forever on a lock held by a process this test has paused.
#[cfg(not(target_os = "macos"))]
pub(super) fn run_bounded(cwd: &Path, args: &[&str], seconds: u64) -> Outcome {
    let mut child = Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-9),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn run_crash(cwd: &Path, seam: &str, args: &[&str]) -> Outcome {
    let output = Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", seam)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn run_paused(
    cwd: &Path,
    seam: &str,
    args: &[&str],
    while_paused: impl FnOnce(),
) -> Outcome {
    let signal = cwd.join(format!("pause-signal-{}", std::process::id()));
    let release = cwd.join(format!("pause-release-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", seam)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .env_remove("CHECKPOINT_ENV_KEY")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Bounds a hang only: a loaded Windows runner took over 10 s to get here.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !signal.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "pause seam did not engage"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    while_paused();
    std::fs::write(&release, b"release\n").unwrap();
    let output = child.wait_with_output().unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn json(outcome: &Outcome) -> JsonValue {
    checkpoint_format::parse_json(outcome.stdout.trim()).unwrap()
}

pub(super) fn tree_bytes(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn visit(base: &Path, at: &Path, rows: &mut Vec<(PathBuf, Vec<u8>)>) {
        let mut entries: Vec<_> = std::fs::read_dir(at)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            // The restore guard is a lock, not state: it is empty and exists
            // once any restore has reached the point of taking it.
            if path.file_name().is_some_and(|name| name == "restore.guard") {
                continue;
            }
            if path.is_dir() {
                visit(base, &path, rows);
            } else {
                rows.push((
                    path.strip_prefix(base).unwrap().to_path_buf(),
                    std::fs::read(&path).unwrap(),
                ));
            }
        }
    }
    let mut rows = Vec::new();
    visit(root, root, &mut rows);
    rows
}

pub(super) fn initialize(cwd: &Path) {
    let invoke = run;
    std::fs::create_dir_all(cwd.join("work")).unwrap();
    std::fs::write(cwd.join("work/one.txt"), b"saved\n").unwrap();
    let init = invoke(cwd, &["init", "--project", "wave3"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    let save = invoke(
        cwd,
        &[
            "save",
            "--files",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
        ],
    );
    assert_eq!(save.code, 0, "{}", save.stderr);
}

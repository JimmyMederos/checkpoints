//! Helpers shared by the Windows test files: a scratch directory that
//! unlinks the junctions it made before it removes the tree, the `ckpt`
//! runner, and `project_with`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// A scratch directory. Dropping it removes the junctions it knows about
/// (with `remove_dir`, which removes a junction and never what it points at)
/// and only then the tree, so cleanup cannot recurse into a junction target.
pub struct Scratch {
    pub dir: PathBuf,
    junctions: std::cell::RefCell<Vec<PathBuf>>,
}

impl Scratch {
    pub fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "checkpoint-cli-windows-destructive-{}-{tag}",
            std::process::id()
        ));
        if dir.exists() {
            panic!("scratch directory {dir:?} already exists");
        }
        std::fs::create_dir_all(&dir).unwrap();
        Scratch {
            dir,
            junctions: Default::default(),
        }
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    /// `mklink /J link target`: a real junction (no privilege needed).
    pub fn junction(&self, link: &Path, target: &Path) {
        // Backslashes only: `cmd` reads the `/b` of `a/b` as a switch.
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link.components().collect::<PathBuf>())
            .arg(target.components().collect::<PathBuf>())
            .output()
            .expect("run mklink");
        assert!(
            status.status.success(),
            "mklink /J failed ({}):\nstdout: {}\nstderr: {}",
            status.status,
            String::from_utf8_lossy(&status.stdout),
            String::from_utf8_lossy(&status.stderr),
        );
        self.junctions.borrow_mut().push(link.to_path_buf());
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for junction in self.junctions.borrow().iter() {
            let _ = std::fs::remove_dir(junction);
        }
        let _ = checkpoint_testdir::remove_tree(&self.dir);
    }
}

pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Outcome {
    pub fn text(&self) -> String {
        format!("exit {}\n{}{}", self.code, self.stdout, self.stderr)
    }
}

pub fn ckpt(cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("spawn ckpt");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub fn must_succeed(outcome: Outcome) -> Outcome {
    assert_eq!(outcome.code, 0, "{}", outcome.text());
    outcome
}

/// `init` + `save` a project that already holds `files`.
pub fn project_with(scratch: &Scratch, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let project = scratch.path(name);
    std::fs::create_dir_all(&project).unwrap();
    for (rel, text) in files {
        let path = project.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    must_succeed(ckpt(&project, &["init"]));
    must_succeed(ckpt(&project, &["save", "-m", "first"]));
    project
}

pub fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Names under `dir`, sorted, as the directory spells them.
pub fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

/// Run `ckpt` armed to PAUSE at the named seam, and call `while_paused` once
/// it has engaged: the deterministic way to play a second program that acts
/// between two steps of one restore. The pause points need
/// `CHECKPOINT_ALLOW_PAUSE_POINTS=1`, which only this harness sets.
pub fn ckpt_paused(cwd: &Path, seam: &str, args: &[&str], while_paused: impl FnOnce()) -> Outcome {
    let tag = format!("{}-{}", std::process::id(), seam.replace(':', "_"));
    let signal = cwd.join(format!("pause-signal-{tag}"));
    let release = cwd.join(format!("pause-release-{tag}"));
    let child = Command::new(env!("CARGO_BIN_EXE_ckpt"))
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
        .expect("spawn ckpt");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !signal.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "pause seam {seam} did not engage"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    while_paused();
    std::fs::write(&release, b"release\n").unwrap();
    let output = child.wait_with_output().expect("wait for ckpt");
    let _ = std::fs::remove_file(&signal);
    let _ = std::fs::remove_file(&release);
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

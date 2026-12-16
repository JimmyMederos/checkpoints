//! `ckpt ws new --continue`, `--abandon` and `--sync` on Windows, through the
//! compiled binary (docs/HAZARDS.md W54 to W57). What both systems share runs
//! from `ws_new_crash.rs`, `ws_new_impl_review.rs` and `ws_new_matrix.rs`; every
//! state of the private folder from `ws_new_states.rs`.
//!
//! - `work`: what somebody put or changed in the private folders.
//! - `project`: a project that was moved or copied, or has another repository.
//! - `place`: what happens to the target and the folder above it.
//! - `sync`: what `--sync` promises, and where it refuses to.
//! - `letting_go`: `--abandon` that is killed, or meets a program in its way.
#![cfg(windows)]
#![allow(dead_code)]

#[path = "windows_common/finish.rs"]
mod finish;
#[path = "windows_common/shell.rs"]
mod shell;
#[path = "cli/ws_new_support.rs"]
mod support;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "ws_new_windows/letting_go.rs"]
mod letting_go;
#[path = "ws_new_windows/place.rs"]
mod place;
#[path = "ws_new_windows/project.rs"]
mod project;
#[path = "ws_new_windows/sync.rs"]
mod sync;
#[path = "ws_new_windows/work.rs"]
mod work;

use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use checkpoint_format::JsonValue;
use support::{get, names, snapshot, text, write, Out, World};

const MARKER: &str = ".checkpoint-workspace";

fn said(out: &Out) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

/// A `ws new agent` that was killed, and where its parts are.
struct Stopped {
    w: World,
    commit: String,
    target: PathBuf,
    container: PathBuf,
    private: PathBuf,
}

impl Stopped {
    fn at(tag: &str, seam: &str, flags: &[&str]) -> Stopped {
        Stopped::in_world(World::new(tag), seam, flags)
    }

    fn in_world(w: World, seam: &str, flags: &[&str]) -> Stopped {
        let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
        let out = w.ckpt_crash(
            &format!("ws-new:{seam}"),
            &[&["ws", "new", "agent"], flags].concat(),
        );
        assert!(out.stdout.contains("CRASH-POINT"), "{seam}: {}", said(&out));
        let record = w.records().pop().expect("a record");
        Stopped {
            commit,
            target: PathBuf::from(text(&record, &["path"])),
            container: PathBuf::from(text(&record, &["create", "staging"])),
            private: PathBuf::from(text(&record, &["create", "register", "private"])),
            w,
        }
    }

    fn tree(&self) -> PathBuf {
        self.container.join("tree")
    }

    fn run(&self, flag: &str) -> Out {
        self.w.ckpt(&["ws", "new", "agent", flag])
    }

    fn goes_on(&self) -> String {
        let out = self.run("--continue");
        assert_eq!(out.code, 0, "{}", said(&out));
        assert_eq!(self.state().as_deref(), Some("ready"), "{}", said(&out));
        self.nothing_left();
        out.stdout
    }

    fn refuses(&self, code: &str) -> String {
        let record = self.w.records();
        let out = self.run("--continue");
        let all = said(&out);
        // What cannot be told has an exit code of its own.
        let exit = if code == "ws/cannot-tell" { 3 } else { 1 };
        assert_eq!(out.code, exit, "{all}");
        assert_eq!(out.code_word(), code, "{all}");
        assert_eq!(self.w.records(), record, "the record is as it was: {all}");
        // What it says goes on from here, in the words of a command.
        let next = shell::advised(&all, "--abandon");
        assert_eq!(next.len(), 1, "{all}");
        assert!(!all.contains("Remove-Item"), "{all}");
        all
    }

    /// `--abandon`, as the refusals print it.
    fn lets_go(&self) -> String {
        let out = self.run("--abandon");
        let all = said(&out);
        assert_eq!(out.code, 0, "{all}");
        assert_eq!(self.state(), None, "{all}");
        self.no_lock(&all);
        all
    }

    fn state(&self) -> Option<String> {
        let records = self.w.records();
        records
            .first()
            .map(|record| text(record, &["state"]).to_string())
    }

    fn no_lock(&self, all: &str) {
        let list = self
            .w
            .git(&self.w.proj(), &["worktree", "list", "--porcelain"]);
        assert!(!list.contains("locked"), "{list}: {all}");
    }

    /// The private folders are gone, and so is the lock.
    fn nothing_left(&self) {
        assert!(!self.container.exists());
        assert!(!self.private.exists());
        self.no_lock("");
    }

    /// The target holds git's own checkout, clean, on the branch.
    fn is_exact(&self) {
        assert_eq!(
            snapshot(&self.target),
            self.w.git_checkout_snapshot(&self.commit)
        );
        let git = |args: &[&str]| self.w.git(&self.target, args);
        assert_eq!(git(&["status", "--porcelain"]), "");
        assert_eq!(git(&["symbolic-ref", "HEAD"]).trim(), "refs/heads/agent");
        assert_eq!(git(&["rev-parse", "HEAD"]).trim(), self.commit);
    }

    fn has_branch(&self) -> bool {
        !self
            .w
            .git(&self.w.proj(), &["branch", "--list", "agent"])
            .is_empty()
    }
}

/// `ckpt` with `args` waits at `seam` while `during` runs.
fn paused(w: &World, seam: &str, args: &[&str], during: impl FnOnce()) -> Out {
    let (signal, release) = (w.base.join("pause.signal"), w.base.join("pause.release"));
    let _ = std::fs::remove_file(&signal);
    let _ = std::fs::remove_file(&release);
    let mut child = w
        .ckpt_command(args)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", seam)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        let ended = child.try_wait().unwrap().is_some();
        if (ended && !signal.exists()) || Instant::now() >= deadline {
            let _ = child.kill();
            panic!("{seam} never engaged: {:?}", child.wait_with_output());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    during();
    std::fs::write(&release, b"go\n").unwrap();
    let output = finish::finish(child, Duration::from_secs(120), seam);
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn icacls(path: &Path, args: &[&str]) {
    let out = Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// The file at `path`, open with no right for others to delete or move it.
fn held_open(path: &Path) -> std::fs::File {
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .unwrap()
}

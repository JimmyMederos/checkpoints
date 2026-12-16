//! `ckpt ws new --continue`, `--abandon` and `--sync` on Windows, through the
//! compiled binary (docs/HAZARDS.md W54 to W57). What both systems share runs
//! from `ws_new_crash.rs`, `ws_new_impl_review.rs` and `ws_new_matrix.rs`; every
//! state of the private folder from `ws_new_states.rs`.
//!
//! - `work`: what somebody put or changed in the private folders.
//! - `project`: a project that was moved or copied, or has another repository.
//! - `place`: what happens to the target and the folder above it.
//! - `sync`: what `--sync` promises, and where it refuses to.
//! - `unread`: what cannot be looked at, or has something else in its place.
//! - `killed`: `--abandon` that is killed.
//! - `letting_go`: what it leaves, and a program in its way.
#![cfg(windows)]
#![allow(dead_code)]

#[path = "windows_common/finish.rs"]
mod finish;
#[path = "windows_common/shell.rs"]
mod shell;
#[path = "cli/ws_new_stopped.rs"]
mod stopped;
#[path = "cli/ws_new_support.rs"]
mod support;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "ws_new_windows/killed.rs"]
mod killed;
#[path = "ws_new_windows/letting_go.rs"]
mod letting_go;
#[path = "ws_new_windows/place.rs"]
mod place;
#[path = "ws_new_windows/project.rs"]
mod project;
#[path = "ws_new_windows/sync.rs"]
mod sync;
#[path = "ws_new_windows/unread.rs"]
mod unread;
#[path = "ws_new_windows/work.rs"]
mod work;

use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use checkpoint_format::JsonValue;
use shell as advised;
use stopped::{said, Stopped, MARKER};
use support::{get, names, snapshot, text, write, Out, World};

/// `ckpt` with `args` waits at `seam` while `during` runs.
fn paused(w: &World, seam: &str, args: &[&str], during: impl FnOnce()) -> Out {
    let (signal, release) = (w.base.join("pause.signal"), w.base.join("pause.release"));
    let _ = std::fs::remove_file(&signal);
    let _ = std::fs::remove_file(&release);
    let child = w
        .ckpt_command(args)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", seam)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Ended when this test fails before it is released.
    let mut child = finish::Running::new(child);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        let ended = child.child().try_wait().unwrap().is_some();
        if (ended && !signal.exists()) || Instant::now() >= deadline {
            let output = child.finish(Duration::ZERO, seam);
            panic!("{seam} never engaged: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    during();
    std::fs::write(&release, b"go\n").unwrap();
    let output = child.finish(Duration::from_secs(120), seam);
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

/// The account of this process, as `icacls` takes it: by its id, because a name
/// can be another account's too, or be spelled in another code page.
fn me() -> &'static str {
    static ME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ME.get_or_init(|| {
        let out = Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let id = said.trim().trim_matches('"').rsplit('"').next().unwrap();
        assert!(id.starts_with("S-1-"), "{said}");
        format!("*{id}")
    })
}

/// The file at `path`, open with no right for others to delete or move it.
fn held_open(path: &Path) -> std::fs::File {
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .unwrap()
}

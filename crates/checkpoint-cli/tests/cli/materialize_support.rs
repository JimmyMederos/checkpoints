//! A project with a store, and helpers to run `ckpt materialize` against it
//! and read trees back (shared by `materialize.rs` and
//! `materialize_crash.rs`).
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn all(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

pub struct World {
    pub base: PathBuf,
}

/// Size of the one file that is stored loose (packs take objects under 1 MiB).
pub const BIG: usize = 1536 * 1024;

impl World {
    pub fn new(tag: &str) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-mat-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home/proj")).unwrap();
        fs::create_dir_all(base.join("out")).unwrap();
        let world = World {
            base: fs::canonicalize(&base).unwrap(),
        };
        let p = world.proj();
        let file = |rel: &str, body: &[u8], mode: u32| {
            let path = p.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        };
        file("README.md", b"the project\n", 0o644);
        file("src/lib.rs", b"pub fn a() {}\n", 0o644);
        file("bin/tool", b"#!/bin/sh\necho tool\n", 0o755);
        file("shared/group-writable.txt", b"g\n", 0o664);
        file("secret/owner-only", b"s\n", 0o600);
        file("odd/sp ace & ünïcödé.txt", b"odd\n", 0o644);
        file("empty-file", b"", 0o644);
        for i in 0..60 {
            file(
                &format!("many/d{}/f{i}.txt", i % 6),
                format!("file {i}\n").repeat(i + 1).as_bytes(),
                0o644,
            );
        }
        let big: Vec<u8> = (0..BIG).map(|i| (i % 253) as u8).collect();
        file("assets/big.bin", &big, 0o644);
        std::os::unix::fs::symlink("../README.md", p.join("src/readme-link")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/target", p.join("dangling")).unwrap();
        fs::create_dir_all(p.join("empty-dir")).unwrap();
        let out = world.run(&["init", "--project", "demo"]);
        assert_eq!(out.code, 0, "{}", out.all());
        let out = world.run(&["save"]);
        assert_eq!(out.code, 0, "{}", out.all());
        world
    }

    pub fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    pub fn out(&self) -> PathBuf {
        self.base.join("out")
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .current_dir(self.proj())
            .args(args)
            .env("HOME", self.base.join("home"))
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
            .env_remove("CHECKPOINT_CRASH_AT")
            .env_remove("CHECKPOINT_ALLOW_PAUSE_POINTS")
            .env_remove("CHECKPOINT_PAUSE_AT");
        command
    }

    pub fn run(&self, args: &[&str]) -> Out {
        let output = self.command(args).output().expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// What the checkpoint holds, as a tree (the project without its store
    /// and without the empty directory, which no manifest records).
    pub fn expected(&self) -> BTreeMap<String, Seen> {
        let mut tree = snapshot(&self.proj());
        tree.retain(|path, _| path != ".checkpoints" && !path.starts_with(".checkpoints/"));
        tree.remove("empty-dir");
        tree
    }

    /// Names in `dir`, sorted.
    pub fn names(&self, dir: &Path) -> Vec<String> {
        names(dir)
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.base)
            .status();
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

pub fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    File { bytes: Vec<u8>, mode: u32 },
    Link(String),
    Dir,
}

/// Everything under `root`, by relative path, links not followed.
pub fn snapshot(root: &Path) -> BTreeMap<String, Seen> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Seen>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(rel, Seen::Link(target.to_string_lossy().into_owned()));
            } else if meta.is_dir() {
                out.insert(rel, Seen::Dir);
                walk(root, &path, out);
            } else {
                out.insert(
                    rel,
                    Seen::File {
                        bytes: fs::read(&path).unwrap(),
                        mode: meta.permissions().mode() & 0o7777,
                    },
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// A `ckpt` process held at pause seam `point` until [`Paused::release`].
pub struct Paused {
    child: Option<Child>,
    release: PathBuf,
}

impl Paused {
    pub fn start(world: &World, point: &str, args: &[&str]) -> Paused {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let signal = world.base.join(format!("pause-{n}.signal"));
        let release = world.base.join(format!("pause-{n}.release"));
        let child = world
            .command(args)
            .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
            .env("CHECKPOINT_PAUSE_AT", point)
            .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
            .env("CHECKPOINT_PAUSE_RELEASE", &release)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ckpt");
        let mut paused = Paused {
            child: Some(child),
            release,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while !signal.exists() {
            if let Some(status) = paused.child.as_mut().unwrap().try_wait().unwrap() {
                let out = paused.child.take().unwrap().wait_with_output().unwrap();
                panic!(
                    "ckpt exited ({status}) before the pause seam {point} engaged:\n{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            assert!(Instant::now() < deadline, "the pause seam never engaged");
            std::thread::sleep(Duration::from_millis(5));
        }
        paused
    }

    pub fn release(mut self) -> Out {
        fs::write(&self.release, b"go\n").unwrap();
        let output = self.child.take().unwrap().wait_with_output().unwrap();
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = fs::write(&self.release, b"go\n");
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The refusal code of a `--json` run (the error envelope on stdout or
/// stderr).
pub fn code_of(out: &Out) -> String {
    for text in [&out.stdout, &out.stderr] {
        if let Ok(value) = checkpoint_format::parse_json(text.trim()) {
            if let Some(code) = value
                .as_object()
                .and_then(|o| o.get("error"))
                .and_then(|e| e.as_object())
                .and_then(|e| e.get("code"))
                .and_then(|c| c.as_str())
            {
                return code.to_string();
            }
            if let Some(code) = value
                .as_object()
                .and_then(|o| o.get("code"))
                .and_then(|c| c.as_str())
            {
                return code.to_string();
            }
        }
    }
    String::new()
}

/// `command`, run by `sh` under a soft limit of `n` open files (`ulimit -n`),
/// with the same working directory and environment.
pub fn with_fd_limit(command: &Command, n: u32) -> Command {
    let mut limited = Command::new("/bin/sh");
    limited
        .arg("-c")
        .arg(format!("ulimit -n {n} && exec \"$0\" \"$@\""))
        .arg(command.get_program())
        .args(command.get_args());
    if let Some(dir) = command.get_current_dir() {
        limited.current_dir(dir);
    }
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => limited.env(key, value),
            None => limited.env_remove(key),
        };
    }
    limited
}

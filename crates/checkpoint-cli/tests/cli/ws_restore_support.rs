//! Shared helpers for the `ws restore` suites: an exact snapshot of a tree
//! (paths, kinds, file modes, bytes, link targets), a restore held at a pause
//! seam, and a few looks at the registry and the heads.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use checkpoint_format::JsonValue;

use super::ws_sandbox::{self, Out, Sandbox, BIN};

/// One entry of a tree as a restore must bring it back.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Entry {
    File { mode: u32, bytes: Vec<u8> },
    Link { target: PathBuf },
}

/// `path` below `root`, with `/` between its names on every system.
fn rel_to(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap().to_string_lossy();
    if cfg!(windows) {
        rel.replace('\\', "/")
    } else {
        rel.into_owned()
    }
}

/// The permission bits. Windows has none.
pub fn mode_of(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    return std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o7777;
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

/// What a printed command starts with that removes a folder with all it holds.
pub const REMOVES_A_FOLDER: &str = if cfg!(windows) {
    "Remove-Item -Recurse"
} else {
    "rm -rf"
};

/// Every file and link under `dir` (directories are implied by their
/// contents), skipping the names in `skip` at any depth and the top-level
/// paths in `skip_top`.
pub fn snapshot_skipping(dir: &Path, skip: &[&str], skip_top: &[&str]) -> Vec<(String, Entry)> {
    fn walk(
        root: &Path,
        here: &Path,
        skip: &[&str],
        skip_top: &[&str],
        out: &mut Vec<(String, Entry)>,
    ) {
        let mut entries: Vec<_> = fs::read_dir(here).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = rel_to(root, &entry.path());
            if skip.contains(&name.as_str()) || skip_top.contains(&rel.as_str()) {
                continue;
            }
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            if meta.file_type().is_symlink() {
                out.push((
                    rel,
                    Entry::Link {
                        target: fs::read_link(entry.path()).unwrap(),
                    },
                ));
            } else if meta.is_dir() {
                walk(root, &entry.path(), skip, skip_top, out);
            } else {
                out.push((
                    rel,
                    Entry::File {
                        mode: mode_of(&meta),
                        bytes: fs::read(entry.path()).unwrap(),
                    },
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, skip, skip_top, &mut out);
    out
}

/// What a restore of `tree` must reproduce: everything but the marker,
/// `.git` and the top-level paths `ignored` (what `.ckptignore` names).
pub fn project_snapshot(tree: &Path, ignored: &[&str]) -> Vec<(String, Entry)> {
    snapshot_skipping(tree, &[".checkpoint-workspace", ".git"], ignored)
}

/// On Windows only whether the file may be written.
pub fn chmod(path: &Path, mode: u32) {
    #[cfg(unix)]
    ws_sandbox::set_mode(path, mode);
    #[cfg(not(unix))]
    {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(mode & 0o200 == 0);
        fs::set_permissions(path, permissions).unwrap();
    }
}

pub fn record_state(sb: &Sandbox, id: &str) -> String {
    ws_sandbox::text(&sb.record(id), &["state"]).to_string()
}

/// Rewrite the registry record of `id` with `edit` applied (a test playing
/// a state the CLI reaches only through a long or privileged path).
pub fn edit_record(sb: &Sandbox, id: &str, edit: impl FnOnce(&mut checkpoint_format::JsonObject)) {
    let path = sb.store().join("workspaces").join(format!("{id}.json"));
    let mut record = sb.record(id).into_object().unwrap();
    edit(&mut record);
    let bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(record)).unwrap();
    fs::write(path, bytes).unwrap();
}

/// Every file under the store, with its bytes: what `--dry-run` must leave
/// exactly as it was. The empty lock file a `--yes` run takes
/// (`workspaces/.restore-<id>.lock`) is left out: it holds nothing.
pub fn store_bytes(sb: &Sandbox) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, here: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut entries: Vec<_> = fs::read_dir(here).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let rel = rel_to(root, &entry.path());
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(root, &entry.path(), out);
            } else if !(rel.starts_with("workspaces/.restore-") && rel.ends_with(".lock")) {
                out.push((rel, fs::read(entry.path()).unwrap_or_default()));
            }
        }
    }
    let mut out = Vec::new();
    walk(&sb.store(), &sb.store(), &mut out);
    out
}

/// The names in `dir`, sorted.
pub fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Rename `from` to `to`. On Windows a scanner can have something below `from`
/// open for a moment, which refuses it: asked again, for a while.
pub fn rename_soon(from: &Path, to: &Path) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while let Err(err) = fs::rename(from, to) {
        let held = cfg!(windows) && err.kind() == std::io::ErrorKind::PermissionDenied;
        assert!(held, "{}: {err}", from.display());
        assert!(
            std::time::Instant::now() < until,
            "something keeps {} open",
            from.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// `path` with the mode `mode` until this is dropped, also by a test that
/// fails: the sandbox could not be removed otherwise. Then it is `back`, if it
/// is still there.
#[cfg(unix)]
pub struct Mode(std::path::PathBuf, u32);

#[cfg(unix)]
impl Mode {
    pub fn set(path: &Path, mode: u32, back: u32) -> Mode {
        super::ws_sandbox::set_mode(path, mode);
        Mode(path.to_path_buf(), back)
    }
}

#[cfg(unix)]
impl Drop for Mode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
    }
}

/// Staging containers a restore left in `dir`.
pub fn staging_in(dir: &Path) -> Vec<String> {
    names(dir)
        .into_iter()
        .filter(|n| n.starts_with(".ckpt-restore-"))
        .collect()
}

/// A `ckpt` command from the project directory with no seam armed.
pub fn ckpt_command(sb: &Sandbox, args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command
        .current_dir(sb.project())
        .args(args)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
        .env_remove("CHECKPOINT_CRASH_AT")
        .env_remove("CHECKPOINT_ALLOW_PAUSE_POINTS")
        .env_remove("CHECKPOINT_PAUSE_AT");
    command
}

/// A `ckpt` process held at pause seam `point` until [`Paused::release`].
pub struct Paused {
    child: Option<Child>,
    release: PathBuf,
}

impl Paused {
    pub fn start(sb: &Sandbox, point: &str, args: &[&str]) -> Paused {
        Paused::with_env(sb, point, args, &[])
    }

    /// [`Paused::start`] of a run that, let go of, is killed at `seam`.
    pub fn start_and_crash(sb: &Sandbox, point: &str, seam: &str, args: &[&str]) -> Paused {
        let crash = [
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ];
        Paused::with_env(sb, point, args, &crash)
    }

    fn with_env(sb: &Sandbox, point: &str, args: &[&str], env: &[(&str, &str)]) -> Paused {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let signal = sb.0.join(format!("pause-{n}.signal"));
        let release = sb.0.join(format!("pause-{n}.release"));
        let child = ckpt_command(sb, args)
            .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
            .env("CHECKPOINT_PAUSE_AT", point)
            .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
            .env("CHECKPOINT_PAUSE_RELEASE", &release)
            .envs(env.iter().copied())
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

    /// End it where it waits, as a crash there would.
    pub fn kill(mut self) {
        let mut child = self.child.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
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

/// The error envelope's code from a refused run's stderr (`--json`), or
/// the bracketed code of the text form.
pub fn refused_code(out: &Out) -> String {
    let all = format!("{}\n{}", out.stdout, out.stderr);
    if let Some(start) = all.find("[ws/") {
        let rest = &all[start + 1..];
        if let Some(end) = rest.find(']') {
            return rest[..end].to_string();
        }
    }
    if let Some(start) = all.find("\"code\": \"") {
        let rest = &all[start + 9..];
        if let Some(end) = rest.find('"') {
            return rest[..end].to_string();
        }
    }
    String::new()
}

/// Whether the rescue head of `id` carries the GC retention stamp.
pub fn stamped(sb: &Sandbox, id: &str) -> bool {
    sb.head(id)
        .and_then(|h| h.as_object().and_then(|o| o.get("rescue").cloned()))
        == Some(JsonValue::Bool(true))
}

/// `command`, run by `sh` under a soft limit of `n` open files (`ulimit -n`),
/// with the same working directory and environment.
#[cfg(unix)]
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

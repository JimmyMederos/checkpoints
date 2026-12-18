//! Frozen, small worlds: historical binaries use exactly the same oracle.

use checkpoint_format::JsonValue;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    NewFast,
    NewSlow,
    RestorePlain,
    RestoreLinked,
}

impl Kind {
    pub const ALL: [Self; 4] = [
        Self::NewFast,
        Self::NewSlow,
        Self::RestorePlain,
        Self::RestoreLinked,
    ];

    pub fn is_new(self) -> bool {
        matches!(self, Self::NewFast | Self::NewSlow)
    }

    pub fn has_git(self) -> bool {
        self != Self::RestorePlain
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Directory(u32),
    File(u32, Vec<u8>),
    Symlink(PathBuf),
    Other(u32),
}

pub type Snapshot = BTreeMap<PathBuf, Entry>;

/// Root `.git` and ckpt's marker are metadata, compared separately by R2/R7.
pub fn snapshot(root: &Path) -> Result<Snapshot, String> {
    fn walk(root: &Path, here: &Path, out: &mut Snapshot) -> std::io::Result<()> {
        for entry in fs::read_dir(here)? {
            let path = entry?.path();
            let rel = path.strip_prefix(root).unwrap();
            if rel == Path::new(".git") || rel == Path::new(".checkpoint-workspace") {
                continue;
            }
            let meta = fs::symlink_metadata(&path)?;
            let mode = meta.mode() & 0o7777;
            let value = if meta.file_type().is_symlink() {
                Entry::Symlink(fs::read_link(&path)?)
            } else if meta.is_dir() {
                Entry::Directory(mode)
            } else if meta.is_file() {
                Entry::File(mode, fs::read(&path)?)
            } else {
                Entry::Other(mode)
            };
            out.insert(rel.to_path_buf(), value);
            if meta.is_dir() {
                walk(root, &path, out)?;
            }
        }
        Ok(())
    }
    let mut out = Snapshot::new();
    walk(root, root, &mut out).map_err(|e| format!("{}: {e}", root.display()))?;
    Ok(out)
}

pub struct Run {
    pub code: i32,
    pub text: String,
}

/// Each helper owns a fresh process group. Files (rather than pipes) prevent
/// an orphan retaining stdout from blocking output collection after exit.
pub fn run(mut command: Command) -> Run {
    static NEXT_OUTPUT: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(std::env::temp_dir()).unwrap();
    let stem = std::env::temp_dir().join(format!(
        "ckpt-kill-output-{}-{}",
        std::process::id(),
        NEXT_OUTPUT.fetch_add(1, Ordering::Relaxed)
    ));
    let stdout = stem.with_extension("out");
    let stderr = stem.with_extension("err");
    // Removed below; these also cover a panic on the way.
    let _stdout_guard = checkpoint_testdir::TestDir::adopt(&stdout);
    let _stderr_guard = checkpoint_testdir::TestDir::adopt(&stderr);
    let out_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stdout)
        .unwrap();
    let err_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stderr)
        .unwrap();
    let mut child = command
        .process_group(0)
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .spawn()
        .expect("spawn bounded command");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll bounded command") {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(3));
    };
    // On timeout the leader has not been reaped, so its group identifier
    // cannot have been reused. Never signal a group after try_wait reaped it.
    if status.is_none() {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.wait();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&fs::read(&stdout).unwrap_or_default()),
        String::from_utf8_lossy(&fs::read(&stderr).unwrap_or_default())
    );
    let _ = fs::remove_file(stdout);
    let _ = fs::remove_file(stderr);
    Run {
        code: status.map_or(-9, |s| s.code().unwrap_or(-1)),
        text,
    }
}

pub fn string<'a>(json: &'a JsonValue, path: &[&str]) -> Option<&'a str> {
    let mut value = json;
    for key in path {
        value = value.as_object()?.get(key)?;
    }
    value.as_str()
}

pub fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

pub struct World {
    pub kind: Kind,
    pub base: PathBuf,
    pub project: PathBuf,
    pub target: PathBuf,
    pub common: PathBuf,
    pub expected: Snapshot,
    pub planned_head: String,
    pub planned_ref: String,
    pub refs_before: BTreeMap<String, String>,
    pub status_paths: Vec<String>,
}

impl World {
    pub fn new(kind: Kind, tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let tag: String = tag
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(32)
            .collect();
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let base = std::env::temp_dir().join(format!(
            "ckpt-kill-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // create_dir refuses collisions instead of deleting an existing path.
        fs::create_dir(&base).unwrap();
        let project = base.join("project");
        fs::create_dir(&project).unwrap();
        fs::create_dir(base.join("home")).unwrap();
        let mut w = Self {
            kind,
            common: project.join(".git"),
            project,
            target: base.join("tree"),
            base,
            expected: Snapshot::new(),
            planned_head: String::new(),
            planned_ref: if kind.is_new() {
                "refs/heads/agent"
            } else {
                "refs/heads/feature"
            }
            .to_string(),
            refs_before: BTreeMap::new(),
            status_paths: Vec::new(),
        };
        w.git_ok(&w.project, &["init", "-q", "-b", "main"]);
        Self::files(&w.project, kind == Kind::NewSlow);
        w.git_ok(&w.project, &["add", "-A"]);
        w.git_ok(&w.project, &["commit", "-q", "-m", "fixture"]);
        w.planned_head = w
            .git_ok(&w.project, &["rev-parse", "HEAD"])
            .trim()
            .to_owned();
        w.ckpt_ok(&[
            "init",
            "--project",
            "demo",
            "--root",
            w.project.to_str().unwrap(),
        ]);
        write(&w.common, "info/exclude", b"/.checkpoints/\n/.ckptignore\n");
        if kind == Kind::NewFast {
            // This fixture covers a warm import. Cold import publication is
            // deliberately outside the counted command: seed it untraced,
            // using the same production command environment without seams.
            let seed = w.base.join("warm-import");
            w.ckpt_ok(&[
                "ws",
                "new",
                "fixture-seed",
                "--path",
                seed.to_str().unwrap(),
            ]);
            w.ckpt_ok(&["ws", "release", "fixture-seed"]);
            w.git_ok(
                &w.project,
                &["worktree", "remove", "--force", seed.to_str().unwrap()],
            );
            w.git_ok(&w.project, &["branch", "-D", "fixture-seed"]);
        }
        if kind.is_new() {
            let reference = w.base.join("reference");
            w.git_ok(
                &w.project,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    reference.to_str().unwrap(),
                    &w.planned_head,
                ],
            );
            w.expected = snapshot(&reference).unwrap();
            w.git_ok(
                &w.project,
                &["worktree", "remove", "--force", reference.to_str().unwrap()],
            );
        } else {
            w.ckpt_ok(&["save", "--files", "--root", w.project.to_str().unwrap()]);
            if kind == Kind::RestoreLinked {
                let origin = w.base.join("origin.git");
                fs::create_dir(&origin).unwrap();
                w.git_ok(&origin, &["init", "-q", "--bare", "-b", "main"]);
                w.git_ok(
                    &w.project,
                    &["remote", "add", "origin", origin.to_str().unwrap()],
                );
                w.git_ok(&w.project, &["push", "-q", "origin", "main"]);
                w.git_ok(
                    &w.project,
                    &[
                        "worktree",
                        "add",
                        "-q",
                        "-b",
                        "feature",
                        w.target.to_str().unwrap(),
                    ],
                );
                w.git_ok(&w.target, &["push", "-q", "origin", "feature"]);
                // A restore must preserve rescue bytes, not silently replace
                // them with an otherwise plausible HEAD checkout.
                write(
                    &w.target,
                    "src/lib.rs",
                    b"pub fn answer() -> u8 { 43 } // unsaved owner edit\n",
                );
                write(
                    &w.target,
                    "notes/unsaved.md",
                    b"owner note absent from HEAD\n",
                );
                w.status_paths = vec!["src/lib.rs".into(), "notes/unsaved.md".into()];
            } else {
                Self::files(&w.target, false);
            }
            w.ckpt_ok(&["ws", "adopt", w.target.to_str().unwrap()]);
            // Frozen BEFORE reclaim: never learn the expected tree from a restore.
            w.expected = snapshot(&w.target).unwrap();
            w.ckpt_ok(&["ws", "reclaim", "tree", "--yes"]);
            assert!(!w.target.exists(), "reclaim did not remove the target");
        }
        w.refs_before = w.refs();
        w
    }

    fn files(root: &Path, crlf: bool) {
        write(root, "README.md", b"small crash world\n");
        write(root, "src/lib.rs", b"pub fn answer() -> u8 { 42 }\n");
        write(root, "src/deep/data.txt", b"alpha\nbeta\n");
        write(root, "empty.txt", b"");
        write(root, "unicode/naive-cafe.txt", b"utf8: \xc3\xa9\n");
        write(root, "data/blob.bin", b"\0\x01\xffsmall binary\n");
        write(root, "bin/run.sh", b"#!/bin/sh\nprintf 'hello\\n'\n");
        fs::set_permissions(root.join("bin/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("src/lib.rs", root.join("source-link")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("dangling-link")).unwrap();
        write(
            root,
            ".gitattributes",
            if crlf {
                b"*.txt eol=crlf\n"
            } else {
                b"*.bin binary\n"
            },
        );
    }

    pub fn name(&self) -> &str {
        if self.kind.is_new() {
            "agent"
        } else {
            "tree"
        }
    }

    pub fn sanitize(&self, command: &mut Command) {
        // Inherited git knobs can redirect writes outside this owned world.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_")
                || key.to_string_lossy().starts_with("CHECKPOINT_")
            {
                command.env_remove(key);
            }
        }
        command
            .env("HOME", self.base.join("home"))
            .env("XDG_CONFIG_HOME", self.base.join("home/.config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_0", "/dev/null")
            .env("GIT_CONFIG_KEY_1", "core.fsmonitor")
            .env("GIT_CONFIG_VALUE_1", "false")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .env("LC_ALL", "C")
            .env("TZ", "UTC");
    }

    pub fn ckpt_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ckpt"));
        command.current_dir(&self.project).args(args);
        self.sanitize(&mut command);
        command
    }

    pub fn command(&self) -> Command {
        if self.kind.is_new() {
            self.ckpt_command(&[
                "ws",
                "new",
                "agent",
                "--path",
                self.target.to_str().unwrap(),
            ])
        } else {
            self.ckpt_command(&["ws", "restore", "tree", "--yes"])
        }
    }

    pub fn git(&self, dir: &Path, args: &[&str]) -> Run {
        let mut command = Command::new("git");
        command.arg("-C").arg(dir).args(args);
        self.sanitize(&mut command);
        run(command)
    }

    pub fn git_ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.git(dir, args);
        assert_eq!(out.code, 0, "git {args:?}: {}", out.text);
        out.text
    }

    fn ckpt_ok(&self, args: &[&str]) {
        let out = run(self.ckpt_command(args));
        assert_eq!(out.code, 0, "ckpt {args:?}: {}", out.text);
    }

    pub fn registry(&self) -> PathBuf {
        self.project.join(".checkpoints/workspaces")
    }

    pub fn records(&self) -> Result<Vec<JsonValue>, String> {
        let mut records = Vec::new();
        let entries = match fs::read_dir(self.registry()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(records),
            Err(e) => return Err(e.to_string()),
        };
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            let name = path.file_name().unwrap().to_string_lossy();
            if name.starts_with("ws-") && name.ends_with(".json") {
                let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
                records.push(
                    checkpoint_format::parse_json(&text)
                        .map_err(|e| format!("{}: {e:?}", path.display()))?,
                );
            }
        }
        Ok(records)
    }

    pub fn refs(&self) -> BTreeMap<String, String> {
        self.git_ok(
            &self.project,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, oid)| (name.to_owned(), oid.to_owned()))
        .collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

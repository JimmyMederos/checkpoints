//! Shared scaffolding for the `ws save` / `ws reclaim` tests: a scratch
//! directory holding a project (with an initialised store and one project
//! save, so the store has a current head) and workspaces beside it, plus the
//! small JSON helpers both suites use.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::JsonValue;

pub const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn json(out: &Out) -> JsonValue {
    checkpoint_format::parse_json(&out.stdout)
        .unwrap_or_else(|err| panic!("not json ({err:?}): {}\n{}", out.stdout, out.stderr))
}

pub fn get<'a>(value: &'a JsonValue, path: &[&str]) -> &'a JsonValue {
    let mut here = value;
    for key in path {
        here = here
            .as_object()
            .and_then(|object| object.get(key))
            .unwrap_or_else(|| panic!("missing {key} in {path:?}"));
    }
    here
}

pub fn text<'a>(value: &'a JsonValue, path: &[&str]) -> &'a str {
    get(value, path)
        .as_str()
        .unwrap_or_else(|| panic!("{path:?} is not a string"))
}

pub fn int(value: &JsonValue, path: &[&str]) -> i64 {
    get(value, path)
        .as_int()
        .unwrap_or_else(|| panic!("{path:?} is not an integer"))
}

/// A scratch directory: `<base>/project` (store inside it) and `<base>/ws`
/// for the workspaces.
pub struct Sandbox(pub PathBuf);

impl Sandbox {
    /// A project with an initialised store and one project save.
    pub fn new(tag: &str) -> Sandbox {
        Sandbox::build(tag, true)
    }

    /// A store that has been initialised but never saved to: no current head.
    pub fn bare(tag: &str) -> Sandbox {
        Sandbox::build(tag, false)
    }

    fn build(tag: &str, project_save: bool) -> Sandbox {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-ws-reclaim-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("project")).unwrap();
        fs::create_dir_all(dir.join("ws")).unwrap();
        let sb = Sandbox(long_path(&dir));
        let root = sb.project();
        let out = sb.ckpt(&[
            "init",
            "--project",
            "demo",
            "--root",
            root.to_str().unwrap(),
        ]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        if project_save {
            fs::write(sb.project().join("README.md"), "the project\n").unwrap();
            let out = sb.ckpt(&["save", "--files", "--root", root.to_str().unwrap()]);
            assert_eq!(out.code, 0, "{}", out.stderr);
        }
        sb
    }

    pub fn project(&self) -> PathBuf {
        self.0.join("project")
    }

    pub fn store(&self) -> PathBuf {
        self.project().join(".checkpoints")
    }

    pub fn ws_dir(&self) -> PathBuf {
        self.0.join("ws")
    }

    /// A plain (non-git) workspace tree with project data, an untracked
    /// note and ignored build output.
    pub fn tree(&self, name: &str) -> PathBuf {
        let dir = self.ws_dir().join(name);
        write(&dir, ".ckptignore", "target/\n");
        write(&dir, "src/lib.rs", "pub fn a() {}\n");
        write(&dir, "docs/notes.md", "uncommitted thoughts\n");
        write(&dir, "target/debug/big.bin", &"x".repeat(200_000));
        write(&dir, "target/deep/er/y.o", &"y".repeat(50_000));
        dir
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .current_dir(self.project())
            .args(args)
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
            .env_remove("CHECKPOINT_CRASH_AT")
            .env_remove("CKPT_SUDO_SCAN");
        command
    }

    pub fn ckpt(&self, args: &[&str]) -> Out {
        let output = self.command(args).output().expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// [`Self::ckpt`] with extra environment.
    pub fn ckpt_env(&self, env: &[(&str, &str)], args: &[&str]) -> Out {
        let mut command = self.command(args);
        command.envs(env.iter().copied());
        let output = command.output().expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// Run with a crash seam armed; the process is killed at the seam.
    pub fn ckpt_crash(&self, seam: &str, args: &[&str]) -> Out {
        let output = self
            .command(args)
            .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", seam)
            .output()
            .expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// Adopt `tree` and return its workspace id.
    pub fn adopt(&self, tree: &Path) -> String {
        let out = self.ckpt(&["ws", "adopt", tree.to_str().unwrap(), "--json"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        text(&json(&out), &["workspace", "workspace_id"]).to_string()
    }

    /// The registry record for `id`, as stored.
    pub fn record(&self, id: &str) -> JsonValue {
        let path = self.store().join("workspaces").join(format!("{id}.json"));
        checkpoint_format::parse_json(&fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|err| panic!("{}: {err:?}", path.display()))
    }

    /// A head file as stored, `None` when absent.
    pub fn head(&self, name: &str) -> Option<JsonValue> {
        let file = checkpoint_format::heads::head_filename(name).unwrap();
        let path = self.store().join("heads").join(file);
        fs::read_to_string(path)
            .ok()
            .map(|t| checkpoint_format::parse_json(&t).unwrap())
    }

    /// The head of a workspace has the stamp of a rescue, or a part of it:
    /// `gc` closes it when it is old enough.
    pub fn stamped(&self, id: &str) -> bool {
        let head = self.head(id).unwrap();
        let head = head.as_object().unwrap();
        head.get("rescue").is_some() || head.get("reclaimed_at").is_some()
    }

    /// Whether a `gc` that many days from now closes the head `id` as a rescue. The
    /// preview says the same as what is done.
    pub fn gc_closes(&self, id: &str, days: u64) -> bool {
        let day = std::time::Duration::from_secs(86_400);
        let now = std::time::SystemTime::now() + day * days as u32;
        let now = now.duration_since(std::time::UNIX_EPOCH).unwrap();
        let now = now.as_millis().to_string();
        let names_it = |args: &[&str], list: &str| {
            let out = self.ckpt_env(&[("CHECKPOINT_RS_NOW_MS", now.as_str())], args);
            assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
            let doc = json(&out);
            let rows = get(&doc, &["rescue_heads", list]).as_array().unwrap();
            rows.iter().any(|row| text(row, &["name"]) == id)
        };
        let named = names_it(&["gc", "--json"], "will_close");
        assert!(self.head(id).is_some());
        assert_eq!(names_it(&["gc", "--yes", "--json"], "closed"), named);
        assert_eq!(self.head(id).is_none(), named);
        named
    }

    /// Put the stamp on, as ckpt 0.1.1 did before its last look at the tree.
    pub fn stamp_as_0_1_1(&self, id: &str) {
        let file = checkpoint_format::heads::head_filename(id).unwrap();
        let path = self.store().join("heads").join(file);
        let head = fs::read_to_string(&path).unwrap();
        let stamp = r#"{"rescue":true,"reclaimed_at":"2026-01-01T00:00:00.000Z","#;
        fs::write(&path, head.replacen('{', stamp, 1)).unwrap();
        assert!(self.stamped(id));
    }

    /// Restore `head` into `dir` (created) with the different-root consent
    /// and return every regular file there as `(relative path, content)`.
    pub fn restored(&self, head: &str, dir: &Path) -> Vec<(String, String)> {
        fs::create_dir_all(dir).unwrap();
        let out = self.ckpt(&[
            "restore-files",
            head,
            "--root",
            dir.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
        ]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        files_under(dir)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // Read-only directories left by a failing test must not leak.
        #[cfg(unix)]
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.0)
            .output();
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// `dir` as ckpt reports it. Windows may hand out TEMP in its 8.3 spelling,
/// and these suites compare paths; the suites that keep TEMP as it is run on
/// that spelling in CI.
fn long_path(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        let full = fs::canonicalize(dir).unwrap();
        let full = full.to_str().unwrap();
        PathBuf::from(full.strip_prefix(r"\\?\").unwrap_or(full))
    } else {
        dir.to_path_buf()
    }
}

/// `bin` ahead of everything else on PATH.
pub fn path_with(bin: &Path) -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&path)))
        .unwrap()
}

/// `path` as `cmd` takes it: it reads the `/b` of `a/b` as a switch, unless
/// the argument is quoted, which Rust does only when a space asks for it.
#[cfg(windows)]
fn for_cmd(path: &Path) -> PathBuf {
    path.components().collect()
}

/// Make `path` a directory link to `target`: a symlink, or on Windows a
/// junction, which needs no privilege.
pub fn link_dir(target: &Path, path: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, path).unwrap();
    #[cfg(windows)]
    {
        let out = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(for_cmd(path))
            .arg(for_cmd(target))
            .output()
            .expect("run mklink");
        assert!(out.status.success(), "mklink /J: {out:?}");
    }
}

/// Remove a link [`link_dir`] made, and never what it leads to.
pub fn unlink_dir(path: &Path) {
    #[cfg(unix)]
    fs::remove_file(path).unwrap();
    #[cfg(windows)]
    fs::remove_dir(path).unwrap();
}

/// Nobody may read `path` until the guard is dropped. `None` when that does
/// not bind this user (root).
pub fn unreadable(path: &Path) -> Option<Unreadable> {
    let guard = Unreadable(path.to_path_buf());
    #[cfg(unix)]
    set_mode(path, 0o000);
    #[cfg(windows)]
    icacls(path, &["/deny", "*S-1-1-0:(RD)"]);
    // Windows denies ckpt, whoever runs it: ckpt asks for no backup right. The
    // look below would not show that, because the standard library's does.
    let readable = !cfg!(windows)
        && if path.is_dir() {
            fs::read_dir(path).is_ok()
        } else {
            fs::read(path).is_ok()
        };
    (!readable).then_some(guard)
}

pub struct Unreadable(PathBuf);

impl Drop for Unreadable {
    fn drop(&mut self) {
        #[cfg(unix)]
        set_mode(&self.0, 0o755);
        #[cfg(windows)]
        icacls(&self.0, &["/remove:d", "*S-1-1-0"]);
    }
}

#[cfg(windows)]
fn icacls(path: &Path, args: &[&str]) {
    let out = Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .expect("run icacls");
    assert!(out.status.success(), "icacls {args:?}: {out:?}");
}

/// Where the one tree under `parent`'s trash area stands.
pub fn trash_of(parent: &Path) -> PathBuf {
    only_entry(&parent.join(".ckpt-trash"))
}

/// What the folder `dir` holds, which is one entry.
pub fn only_entry(dir: &Path) -> PathBuf {
    let entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
    assert_eq!(entries.len(), 1, "in {}: {entries:?}", dir.display());
    entries[0].path()
}

/// A writer that acts at an exact point instead of sleeping and hoping:
/// `script` runs in `sh` when [`Writer::go`] is called.
///
/// On Unix it holds the tree as its working directory from the start, so it
/// goes on writing in the same directory after the tree is renamed into the
/// trash. Windows refuses that rename while a program sits in the tree
/// (`ws_reclaim_windows.rs`), so there the program starts at `go`, in the
/// trash.
#[cfg(unix)]
pub struct Writer {
    child: std::process::Child,
    lines: std::io::BufReader<std::process::ChildStdout>,
}

#[cfg(unix)]
impl Writer {
    pub fn start(tree: &Path, script: &str) -> Writer {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(format!("read go; {script}; echo done"))
            .current_dir(tree)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the writer");
        let lines = std::io::BufReader::new(child.stdout.take().unwrap());
        Writer { child, lines }
    }

    /// Release the writer and wait until it has finished writing.
    pub fn go(&mut self) {
        use std::io::{BufRead, Write};
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "go").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "done", "the writer did not finish");
    }
}

#[cfg(unix)]
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(windows)]
pub struct Writer {
    parent: PathBuf,
    script: String,
}

#[cfg(windows)]
impl Writer {
    pub fn start(tree: &Path, script: &str) -> Writer {
        Writer {
            parent: tree.parent().unwrap().to_path_buf(),
            script: script.to_string(),
        }
    }

    pub fn go(&mut self) {
        // The `sh` of Git for Windows, which is not on PATH itself.
        let exec = Command::new("git").arg("--exec-path").output().unwrap();
        let exec = PathBuf::from(String::from_utf8(exec.stdout).unwrap().trim());
        let sh = exec.ancestors().nth(3).unwrap().join("bin/sh.exe");
        let out = Command::new(&sh)
            .args(["-c", &self.script])
            .current_dir(trash_of(&self.parent))
            .output()
            .unwrap_or_else(|err| panic!("{}: {err}", sh.display()));
        assert!(out.status.success(), "{:?}: {out:?}", self.script);
    }
}

/// What a stand-in `git` does.
#[derive(Clone, Copy)]
pub enum FakeGit<'a> {
    /// Never answers.
    Hangs,
    /// Exits 128 with this on stderr.
    Fails(&'a str),
}

/// A directory holding a `git` that does `what`, to put ahead on PATH.
#[cfg(unix)]
pub fn fake_git(sb: &Sandbox, what: FakeGit) -> PathBuf {
    let bin = sb.0.join("fakegit");
    let body = match what {
        FakeGit::Hangs => "exec sleep 300".to_string(),
        FakeGit::Fails(message) => format!("echo '{message}' >&2; exit 128"),
    };
    write(&bin, "git", &format!("#!/bin/sh\n{body}\n"));
    set_mode(&bin.join("git"), 0o755);
    bin
}

/// The same. Windows starts only a real program under the name `git`, so a
/// tiny one is compiled, with the compiler that built this test.
#[cfg(windows)]
pub fn fake_git(sb: &Sandbox, what: FakeGit) -> PathBuf {
    let body = match what {
        FakeGit::Hangs => "std::thread::sleep(std::time::Duration::from_secs(300))".to_string(),
        FakeGit::Fails(message) => format!("eprintln!({message:?}); std::process::exit(128)"),
    };
    fake_program(sb, "git", &body)
}

/// A directory holding a program `name` whose `main` is `body`.
#[cfg(windows)]
pub fn fake_program(sb: &Sandbox, name: &str, body: &str) -> PathBuf {
    let bin = sb.0.join(format!("fake{name}"));
    let source = format!("{name}.rs");
    write(&bin, &source, &format!("fn main() {{ {body} }}\n"));
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out = Command::new(rustc)
        .args([source.as_str(), "-o", &format!("{name}.exe")])
        .current_dir(&bin)
        .output()
        .expect("run rustc");
    assert!(out.status.success(), "{out:?}");
    bin
}

#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

pub fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

pub fn files_under(dir: &Path) -> Vec<(String, String)> {
    fn walk(root: &Path, here: &Path, out: &mut Vec<(String, String)>) {
        let mut entries: Vec<_> = fs::read_dir(here).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(root, &entry.path(), out);
            } else if kind.is_file() {
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let rel = if cfg!(windows) {
                    rel.replace('\\', "/")
                } else {
                    rel
                };
                out.push((rel, fs::read_to_string(entry.path()).unwrap_or_default()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

pub fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Run git in `dir` with a fixed identity, panicking on failure.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        // A fixture commit can leave detached maintenance removing
        // .git/objects/maintenance.lock between two full-tree snapshots.
        .args(["-c", "maintenance.auto=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A repository `<ws>/<name>-repo` with one commit holding `.ckptignore`
/// and `.gitignore` (both ignoring `target/`: build output git would list
/// as untracked is refused under an ignored path, H123) and `src/main.rs`,
/// on branch `main`.
pub fn repo(sb: &Sandbox, name: &str) -> PathBuf {
    let dir = sb.0.join("repos").join(name);
    fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]);
    write(&dir, ".ckptignore", "target/\n");
    write(&dir, ".gitignore", "target/\n");
    write(&dir, "src/main.rs", "fn main() {}\n");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "one"]);
    dir
}

/// Give `repo` a bare `origin` holding everything pushed so far.
pub fn with_origin(sb: &Sandbox, repo: &Path, name: &str) -> PathBuf {
    let bare = sb.0.join("remotes").join(format!("{name}.git"));
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    git(repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(repo, &["push", "-q", "origin", "main"]);
    bare
}

/// Add the usual scratch content to a git tree: an uncommitted edit, an
/// untracked note and ignored build output.
pub fn dirty(tree: &Path) {
    write(tree, "src/main.rs", "fn main() { println!(\"edited\"); }\n");
    write(tree, "notes/todo.md", "remember the milk\n");
    write(tree, "target/debug/big.bin", &"z".repeat(300_000));
}

/// A directory under the sandbox holding one executable `name` that never
/// answers, to put ahead on PATH. Unix only: it is a shell script.
#[cfg(unix)]
pub fn hanging(sb: &Sandbox, name: &str) -> PathBuf {
    let bin = sb.0.join("hangbin");
    write(&bin, name, "#!/bin/sh\nexec sleep 300\n");
    set_mode(&bin.join(name), 0o755);
    bin
}

/// Run ckpt with `bin` ahead on PATH and `env` set, and fail the test if it
/// has not finished within `limit` (it is killed first): a hang is a
/// failure, not a test that never ends.
pub fn ckpt_bounded(
    sb: &Sandbox,
    bin: &Path,
    env: &[(&str, &str)],
    args: &[&str],
    limit: std::time::Duration,
) -> Out {
    let mut child = sb
        .command(args)
        .envs(env.iter().copied())
        .env("PATH", path_with(bin))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + limit;
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ckpt {args:?} did not finish within {limit:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let output = child.wait_with_output().unwrap();
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

// ---------------------------------------------------------------------
// Real mounts
// ---------------------------------------------------------------------
//
// A mount point inside a workspace is the one hazard an injected verdict
// cannot stand in for: the first mount tests faked the device comparison and
// so never saw a same-device bind mount, which has the SAME `st_dev` as the
// tree around it. These helpers make real mounts, always inside a private
// mount namespace (`unshare -m`), so every mount dies with the namespace and
// nothing is ever left on the host. They need passwordless sudo (GitHub
// Actions runners have it); without it a test says so loudly and passes.

/// Quote `text` for `/bin/sh`.
pub fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\''"))
}

/// Whether this box can make real mounts (`sudo -n true` works). When it
/// cannot, the loud `SKIPPED` line is printed and the caller returns.
pub fn mounts_available(test: &str) -> bool {
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .output()
        .is_ok_and(|out| out.status.success());
    if !ok {
        println!("SKIPPED (needs passwordless sudo): {test}");
        eprintln!("SKIPPED (needs passwordless sudo): {test}");
    }
    ok
}

/// The invoking user's name (the unprivileged user `ckpt` runs as inside the
/// namespace, so a failure is never masked by root's permissions).
pub fn user_name() -> String {
    let out = Command::new("id").arg("-un").output().expect("id -un");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Run `script` under `/bin/sh` as root inside a PRIVATE mount namespace.
/// The script's combined output is `stdout`; its exit status is `code`.
pub fn in_private_mounts(script: &str) -> Out {
    let output = Command::new("sudo")
        .args([
            "-n",
            "unshare",
            "--mount",
            "--propagation",
            "private",
            "/bin/sh",
            "-c",
            script,
        ])
        .output()
        .expect("spawn sudo unshare");
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

impl Sandbox {
    /// Shell text that runs `ckpt <args>` as the invoking user from the
    /// project directory, with `env` set, merging stderr into stdout and
    /// ending with a `RC=<exit code>` line.
    pub fn ckpt_as_user_sh(&self, env: &[(&str, &str)], args: &[&str]) -> String {
        let env: String = env
            .iter()
            .map(|(k, v)| format!("{k}={} ", sh_quote(v)))
            .collect();
        let args: String = args.iter().map(|a| format!(" {}", sh_quote(a))).collect();
        format!(
            "cd {project} && {{ sudo -n -u {user} env {env}{bin}{args} 2>&1; echo \"RC=$?\"; }}",
            project = sh_quote(self.project().to_str().unwrap()),
            user = sh_quote(&user_name()),
            bin = sh_quote(BIN),
        )
    }
}

/// The `RC=<n>` the script printed last, and everything before it.
pub fn script_result(out: &Out) -> (i32, String) {
    let all = format!("{}{}", out.stdout, out.stderr);
    let line = all
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("RC="))
        .unwrap_or_else(|| panic!("the script printed no RC= line:\n{all}"));
    (line.trim().parse().unwrap(), all)
}

/// Every regular file under `dir` as `(relative path, content)`, or an empty
/// list when `dir` is gone.
pub fn snapshot(dir: &Path) -> Vec<(String, String)> {
    if dir.is_dir() {
        files_under(dir)
    } else {
        Vec::new()
    }
}

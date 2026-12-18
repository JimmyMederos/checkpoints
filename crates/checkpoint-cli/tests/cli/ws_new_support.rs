//! Scaffolding for the `ws new` suites: a scratch directory holding a git
//! project with a store, the commands run with a private HOME (so the
//! machine's global git configuration cannot change what a checkout writes),
//! and an exact snapshot of a tree to compare with what `git worktree add`
//! writes for the same commit.

#![allow(dead_code)]

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

pub const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn json(&self) -> checkpoint_format::JsonValue {
        checkpoint_format::parse_json(&self.stdout)
            .unwrap_or_else(|err| panic!("not json ({err:?}): {}\n{}", self.stdout, self.stderr))
    }

    /// The refusal code of a failed run (`[code]` in text, `"code"` in
    /// JSON).
    pub fn code_word(&self) -> String {
        let all = format!("{}\n{}", self.stdout, self.stderr);
        for open in ["[ws/", "[cli/", "[materialize/", "[cas/", "[fs/"] {
            if let Some(start) = all.find(open) {
                let rest = &all[start + 1..];
                if let Some(end) = rest.find(']') {
                    return rest[..end].to_string();
                }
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
}

pub fn get<'a>(
    value: &'a checkpoint_format::JsonValue,
    path: &[&str],
) -> &'a checkpoint_format::JsonValue {
    let mut here = value;
    for key in path {
        here = here
            .as_object()
            .and_then(|object| object.get(key))
            .unwrap_or_else(|| panic!("missing {key} in {path:?}"));
    }
    here
}

pub fn text<'a>(value: &'a checkpoint_format::JsonValue, path: &[&str]) -> &'a str {
    get(value, path)
        .as_str()
        .unwrap_or_else(|| panic!("{path:?} is not a string"))
}

/// `<base>/proj` (a git repository on `main`, the store inside it) and
/// `<base>/home` (HOME for every command).
pub struct World {
    pub base: PathBuf,
}

impl World {
    pub fn new(tag: &str) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-ws-new-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("proj")).unwrap();
        fs::create_dir_all(base.join("home")).unwrap();
        let world = World {
            base: long_path(&base),
        };
        let proj = world.proj();
        world.git(&proj, &["init", "-q", "-b", "main"]);
        // Git for Windows sets these for the machine, each as its installer was
        // answered. The repository says them, because ckpt takes no setting from
        // the environment: both see the same.
        #[cfg(windows)]
        for key in ["core.autocrlf", "core.symlinks"] {
            world.git(&proj, &["config", key, "false"]);
        }
        write(&proj, "README.md", "the project\n");
        write(&proj, "src/main.rs", "fn main() {}\n");
        write(&proj, "src/deep/a/b/c.txt", "deep\n");
        write(&proj, "bin/run.sh", "#!/bin/sh\necho run\n");
        #[cfg(unix)]
        fs::set_permissions(proj.join("bin/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        write(&proj, "empty.txt", "");
        write(&proj, "unicode/naïve café.txt", "accents\n");
        write(&proj, "data/blob.bin", &"\u{1}\u{2}binary\n".repeat(1000));
        // Git writes a link of the repository as a file that says where it
        // leads, unless `core.symlinks` is on, which Windows leaves off.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("src/main.rs", proj.join("main-link")).unwrap();
            std::os::unix::fs::symlink("../nowhere", proj.join("data/dangling")).unwrap();
        }
        #[cfg(windows)]
        world.commit_links(&proj);
        write(
            &proj,
            ".gitattributes",
            "* text=auto\n*.md text eol=lf\n*.bin binary\n",
        );
        world.git(&proj, &["add", "-A"]);
        world.git(&proj, &["commit", "-q", "-m", "one"]);
        write(&proj, "src/main.rs", "fn main() { println!(\"two\"); }\n");
        write(&proj, "two.txt", "second commit\n");
        world.git(&proj, &["add", "-A"]);
        world.git(&proj, &["commit", "-q", "-m", "two"]);
        world.git(&proj, &["tag", "-a", "-m", "v1", "v1", "HEAD~1"]);
        // Both links are in the commit as links, whatever Git was told.
        let tree = world.git(&proj, &["ls-tree", "-r", "HEAD"]);
        let links = tree.lines().filter(|line| line.starts_with("120000 "));
        assert_eq!(links.count(), 2, "{tree}");
        let out = world.ckpt(&[
            "init",
            "--project",
            "demo",
            "--root",
            proj.to_str().unwrap(),
        ]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        // The store and the starter ignore file are not the project's.
        let exclude = proj.join(".git/info/exclude");
        let mut text = fs::read_to_string(&exclude).unwrap_or_default();
        text.push_str("/.checkpoints/\n/.ckptignore\n");
        fs::write(exclude, text).unwrap();
        world
    }

    /// The links of the project, in the index alone.
    #[cfg(windows)]
    fn commit_links(&self, proj: &Path) {
        for (path, leads_to) in [
            ("main-link", "src/main.rs"),
            ("data/dangling", "../nowhere"),
        ] {
            let holds = proj.join(".git/link");
            fs::write(&holds, leads_to).unwrap();
            let blob = self.git(
                proj,
                &["hash-object", "-w", "--no-filters", holds.to_str().unwrap()],
            );
            let entry = format!("120000,{},{path}", blob.trim());
            self.git(proj, &["update-index", "--add", "--cacheinfo", &entry]);
            fs::remove_file(holds).unwrap();
            fs::write(proj.join(path), leads_to).unwrap();
        }
    }

    pub fn proj(&self) -> PathBuf {
        self.base.join("proj")
    }

    /// Where the workspace `name` lives: its record's path (new workspaces
    /// go into neutral `slot-NN` folders, the name lives in the registry),
    /// else `<base>/proj.ws/<name>` (which nothing makes).
    pub fn ws(&self, name: &str) -> PathBuf {
        self.records()
            .iter()
            .filter(|r| text(r, &["name"]) == name)
            .filter(|r| !matches!(text(r, &["state"]), "reclaimed" | "recycled"))
            .map(|r| PathBuf::from(text(r, &["path"])))
            .next()
            .unwrap_or_else(|| self.base.join("proj.ws").join(name))
    }

    /// `<base>/proj.ws/<slot>`.
    pub fn slot(&self, slot: &str) -> PathBuf {
        self.base.join("proj.ws").join(slot)
    }

    pub fn store(&self) -> PathBuf {
        self.proj().join(".checkpoints")
    }

    pub fn env(&self, command: &mut Command) {
        command
            .env("HOME", self.base.join("home"))
            .env("XDG_CONFIG_HOME", self.base.join("home/.config"))
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            // Nothing of the machine's own configuration.
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
            .env_remove("CHECKPOINT_CRASH_AT")
            .env_remove("CKPT_SUDO_SCAN");
    }

    pub fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.git_out(dir, args);
        assert_eq!(out.code, 0, "git {args:?}: {}{}", out.stdout, out.stderr);
        out.stdout
    }

    pub fn git_out(&self, dir: &Path, args: &[&str]) -> Out {
        let mut command = Command::new("git");
        command.arg("-C").arg(dir).args(args);
        self.env(&mut command);
        let output = command.output().expect("spawn git");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    pub fn ckpt_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command.current_dir(self.proj()).args(args);
        self.env(&mut command);
        command
    }

    /// [`Self::ckpt`] with extra environment (`PATH` with a wrapper git, say).
    pub fn ckpt_env(&self, env: &[(&str, String)], args: &[&str]) -> Out {
        let mut command = self.ckpt_command(args);
        for (k, v) in env {
            command.env(k, v);
        }
        let output = command.output().expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// [`Self::ckpt`] run in `dir` instead of the project.
    pub fn ckpt_in(&self, dir: &Path, args: &[&str]) -> Out {
        let mut command = self.ckpt_command(args);
        command.current_dir(dir);
        let output = command.output().expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    pub fn ckpt(&self, args: &[&str]) -> Out {
        let output = self.ckpt_command(args).output().expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    pub fn ckpt_crash(&self, seam: &str, args: &[&str]) -> Out {
        let output = self
            .ckpt_command(args)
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

    /// `ckpt <args>` with extra environment, killed and failed when it has
    /// not exited within `limit`: a hang fails the test instead of
    /// blocking it.
    pub fn ckpt_within(
        &self,
        env: &[(&str, String)],
        args: &[&str],
        limit: std::time::Duration,
    ) -> Out {
        use std::io::Read;
        let mut command = self.ckpt_command(args);
        for (k, v) in env {
            command.env(k, v);
        }
        let mut child = command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn ckpt");
        // Drain both pipes while waiting, so a chatty child cannot block.
        let mut out_pipe = child.stdout.take().expect("piped");
        let mut err_pipe = child.stderr.take().expect("piped");
        let out_reader = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = out_pipe.read_to_end(&mut text);
            text
        });
        let err_reader = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = err_pipe.read_to_end(&mut text);
            text
        });
        let deadline = std::time::Instant::now() + limit;
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait ckpt") {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("ckpt {args:?} did not exit within {limit:?}: killed");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        Out {
            code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out_reader.join().unwrap_or_default()).into_owned(),
            stderr: String::from_utf8_lossy(&err_reader.join().unwrap_or_default()).into_owned(),
        }
    }

    /// `ckpt ws new <args> --json`, which must succeed.
    pub fn new_ws(&self, args: &[&str]) -> checkpoint_format::JsonValue {
        let mut all = vec!["ws", "new"];
        all.extend_from_slice(args);
        all.push("--json");
        let out = self.ckpt(&all);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        out.json()
    }

    /// What `git worktree add --detach` writes for `commit`, as a snapshot
    /// (the reference worktree is removed again).
    pub fn git_checkout_snapshot(&self, commit: &str) -> Vec<(String, Entry)> {
        let dir = self.base.join("reference");
        let _ = fs::remove_dir_all(&dir);
        self.git(
            &self.proj(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                dir.to_str().unwrap(),
                commit,
            ],
        );
        let snap = snapshot(&dir);
        self.git(
            &self.proj(),
            &["worktree", "remove", "--force", dir.to_str().unwrap()],
        );
        snap
    }

    /// `git ls-files -s` of a work tree: mode, blob id, stage and path.
    pub fn staged(&self, dir: &Path) -> String {
        self.git(dir, &["ls-files", "-s"])
    }

    /// The registry records, by state.
    pub fn records(&self) -> Vec<checkpoint_format::JsonValue> {
        let dir = self.store().join("workspaces");
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("ws-") && name.ends_with(".json") {
                    let text = fs::read_to_string(entry.path()).unwrap();
                    out.push(checkpoint_format::parse_json(&text).unwrap());
                }
            }
        }
        out
    }

    /// Entries of the default workspaces directory.
    pub fn ws_root_names(&self) -> Vec<String> {
        names(&self.base.join("proj.ws"))
    }
}

impl Drop for World {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.base)
            .output();
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

/// `dir` as ckpt reports it: Windows may hand out TEMP in its 8.3 spelling.
fn long_path(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        let full = fs::canonicalize(dir).unwrap();
        let full = full.to_str().unwrap();
        PathBuf::from(full.strip_prefix(r"\\?\").unwrap_or(full))
    } else {
        dir.to_path_buf()
    }
}

/// The permission bits; Windows has only the read-only attribute.
pub fn mode_of(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    return meta.mode() & 0o7777;
    #[cfg(not(unix))]
    u32::from(meta.permissions().readonly())
}

pub fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// The file at a path, which no other program can read until this is dropped.
pub struct Unreadable {
    #[cfg(unix)]
    path: PathBuf,
    /// Open, and shared with nobody.
    #[cfg(windows)]
    _held: fs::File,
}

impl Unreadable {
    pub fn new(path: &Path) -> Unreadable {
        #[cfg(unix)]
        {
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
            Unreadable {
                path: path.to_path_buf(),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let held = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(path)
                .unwrap();
            Unreadable { _held: held }
        }
    }
}

#[cfg(unix)]
impl Drop for Unreadable {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o444));
    }
}

/// Copy a folder as it is: `cp -a`.
pub fn copy_all(from: &Path, to: &Path) {
    if cfg!(unix) {
        let out = Command::new("cp").arg("-a").args([from, to]).output();
        let out = out.unwrap();
        assert!(out.status.success(), "{out:?}");
        return;
    }
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_all(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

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

/// One entry of a tree: what it is, its permission bits, its bytes (a
/// file) or target (a link).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Dir(u32),
    File(u32, Vec<u8>),
    Link(String),
}

/// Every entry under `dir` but `.git` and the workspace marker at its root.
pub fn snapshot(dir: &Path) -> Vec<(String, Entry)> {
    fn walk(root: &Path, here: &Path, out: &mut Vec<(String, Entry)>) {
        let mut entries: Vec<_> = fs::read_dir(here).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            if rel == ".git" || rel == ".checkpoint-workspace" {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            let mode = mode_of(&meta);
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.push((rel, Entry::Link(target.to_string_lossy().into_owned())));
            } else if meta.is_dir() {
                out.push((rel, Entry::Dir(mode)));
                walk(root, &path, out);
            } else {
                out.push((rel, Entry::File(mode, fs::read(&path).unwrap())));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

/// Warm-cache tests can damage a loose object without changing its length.
pub fn commit_large_blob(w: &World) -> String {
    let bytes = vec![b'x'; 2 * 1024 * 1024];
    fs::write(w.proj().join("large.bin"), &bytes).unwrap();
    w.git(&w.proj(), &["add", "large.bin"]);
    w.git(&w.proj(), &["commit", "-m", "large blob"]);
    checkpoint_format::sha256_hex(&bytes)
}

pub fn damage_loose_blob(w: &World, address: &str) {
    let object = w.store().join("objects").join(&address[..2]).join(address);
    let mut bytes = fs::read(&object).unwrap();
    bytes[0] ^= 1;
    fs::write(object, bytes).unwrap();
}

/// Damage only the first pack's payload, leaving framing and index intact.
pub fn plant_damaged_pack(w: &World, address: &str, later_pack: bool) -> Vec<u8> {
    use checkpoint_cas::pack::{encode_pack, ENTRY_HEADER_LEN, HEADER_LEN, PACK_DIR};

    let loose = w.store().join("objects").join(&address[..2]).join(address);
    let expected = fs::read(&loose).unwrap();
    let (mut first, mut first_name) = encode_pack(&[(&expected, 1)]);
    let pack_dir = w.store().join(PACK_DIR);
    fs::create_dir_all(&pack_dir).unwrap();
    if later_pack {
        let (mut later, mut later_name) = encode_pack(&[(&expected, 2)]);
        // The reader visits packs in filename order.
        if later_name < first_name {
            std::mem::swap(&mut first, &mut later);
            std::mem::swap(&mut first_name, &mut later_name);
        }
        assert!(first_name < later_name);
        fs::write(pack_dir.join(format!("{later_name}.pack")), later).unwrap();
        fs::remove_file(loose).unwrap();
    }
    first[(HEADER_LEN + ENTRY_HEADER_LEN) as usize] ^= 1;
    fs::write(pack_dir.join(format!("{first_name}.pack")), first).unwrap();
    expected
}

pub fn swap_cached_git_blobs(w: &World) {
    edit_git_cache(w, |doc| {
        // `<mode> <type> <oid>\t<path>`, unquoted with -z.
        let ls = w.git_out(&w.proj(), &["ls-tree", "-r", "-z", "HEAD"]);
        let rows: Vec<(String, String, String)> = ls
            .stdout
            .split('\0')
            .filter(|l| !l.is_empty())
            .map(|l| {
                let (meta, path) = l.split_once('\t').unwrap();
                let parts: Vec<&str> = meta.split(' ').collect();
                (parts[0].to_string(), parts[2].to_string(), path.to_string())
            })
            .collect();
        let contents = doc.get("contents").unwrap().as_str().unwrap().to_string();
        let mut lines: Vec<String> = contents.lines().map(str::to_string).collect();
        let bind = |lines: &[String]| -> String {
            let mut binding = String::new();
            for (row, line) in rows.iter().zip(lines) {
                let (address, size) = match line.split_once(' ') {
                    Some((a, s)) => (a.to_string(), s.to_string()),
                    None => (
                        "link".to_string(),
                        fs::read_link(w.proj().join(&row.2))
                            .unwrap()
                            .to_string_lossy()
                            .len()
                            .to_string(),
                    ),
                };
                let mode = row.0.trim_start_matches('0');
                binding.push_str(&format!("{mode} {} {address} {size} {}\n", row.1, row.2));
            }
            checkpoint_format::sha256_hex(binding.as_bytes())
        };
        assert_eq!(
            bind(&lines),
            doc.get("binding").unwrap().as_str().unwrap(),
            "the test computes the binding as ws new does"
        );
        let readme = rows.iter().position(|r| r.2 == "README.md").unwrap();
        let other = rows.iter().position(|r| r.2 == "src/main.rs").unwrap();
        // Swap addresses so each still belongs to only one Git ID. This gets
        // past the manifest checks and exercises verification of the read bytes.
        lines.swap(readme, other);
        doc.set(
            "contents",
            checkpoint_format::JsonValue::from(lines.join("\n") + "\n"),
        );
        doc.set("binding", checkpoint_format::JsonValue::from(bind(&lines)));
    });
}

pub fn edit_git_cache(w: &World, edit: impl FnOnce(&mut checkpoint_format::JsonObject)) {
    let tree = w.git(&w.proj(), &["rev-parse", "HEAD^{tree}"]);
    let cache = w
        .store()
        .join("cache")
        .join(format!("git-tree-{}.json", tree.trim()));
    let doc = checkpoint_format::parse_json(&fs::read_to_string(&cache).unwrap()).unwrap();
    let mut doc = doc.as_object().unwrap().clone();
    edit(&mut doc);
    let mut bytes =
        checkpoint_format::canonical_bytes(&checkpoint_format::JsonValue::Object(doc)).unwrap();
    bytes.push(b'\n');
    fs::write(&cache, bytes).unwrap();
}

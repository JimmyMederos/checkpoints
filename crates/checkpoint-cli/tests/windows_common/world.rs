//! A project with a workspace for the Windows reclaim suites
//! (`ws_reclaim_windows.rs`, `ws_stale_windows.rs`), and the comparisons that
//! show what a run left untouched.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::finish;
use super::ws_sandbox::{get, git, json, text, trash_of, with_origin, write, Out, Sandbox};
use checkpoint_format::JsonValue;

/// No run here takes near as long; one that does hangs.
pub const ENDS: Duration = Duration::from_secs(120);
pub const READ_WRITE_SHARE: u32 = 3;
pub const SHARE_ALL: u32 = 7;

/// A git project with everything pushed, and a workspace `alpha` that
/// `ckpt ws new` made, with work in it that is in no commit and build output
/// that is in no checkpoint.
pub struct World {
    pub sb: Sandbox,
    pub tree: PathBuf,
    pub id: String,
}

/// A run that waits at its seam. It is ended when the test fails meanwhile: it
/// would wait on, with the folder open and the store locked.
struct Paused(Option<Child>);

impl Drop for Paused {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// An entry as it stands: what it is, its attributes, when it was written, and
/// its bytes (a link's target).
pub type Entry = (&'static str, u32, u64, Vec<u8>);

impl World {
    pub fn new(tag: &str) -> World {
        World::configured(tag, &[])
    }

    /// [`World::new`] with `config` set in the project's repository before
    /// anything is committed or checked out: `ckpt ws new` checks the tree
    /// out under it.
    pub fn configured(tag: &str, config: &[(&str, &str)]) -> World {
        let sb = Sandbox::new(tag);
        let project = sb.project();
        write(
            &project,
            ".gitignore",
            "build/\n.checkpoints/\n.ckptignore\n",
        );
        write(&project, ".ckptignore", "build/\n");
        write(&project, "src/main.rs", "fn main() {}\n");
        git(&project, &["init", "-q", "-b", "main"]);
        for (key, value) in config {
            git(&project, &["config", key, value]);
        }
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-q", "-m", "one"]);
        with_origin(&sb, &project, "project");
        let out = sb.ckpt(&["ws", "new", "alpha", "--json"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let made = json(&out);
        let tree = PathBuf::from(text(&made, &["workspace", "path"]));
        let id = text(&made, &["workspace", "workspace_id"]).to_string();
        write(&tree, "src/main.rs", "fn main() { /* edited */ }\n");
        write(&tree, "notes/todo.md", "remember the milk\n");
        write(&tree, "notes/deep/er/more.md", "and the bread\n");
        write(&tree, "build/out.bin", &"z".repeat(40_000));
        write(&tree, "build/sub/lib.o", "object\n");
        World { sb, tree, id }
    }

    pub fn at(&self, rel: &str) -> PathBuf {
        self.tree.join(rel)
    }

    pub fn reclaim(&self, more: &[&str]) -> Out {
        self.sb.ckpt(&[&["ws", "reclaim", "alpha"], more].concat())
    }

    pub fn state(&self) -> String {
        text(&self.sb.record(&self.id), &["state"]).to_string()
    }

    pub fn trash(&self) -> PathBuf {
        self.tree.parent().unwrap().join(".ckpt-trash")
    }

    /// Where the tree of a stopped reclaim stands.
    pub fn trashed(&self) -> PathBuf {
        trash_of(self.tree.parent().unwrap())
    }

    /// Both the dry run and `--yes` refuse `code` in the plan, so nothing was
    /// saved, moved or changed. Returns the dry run's document.
    pub fn refused_by_plan(&self, code: &str, exit: i32) -> JsonValue {
        let before = everything(&self.tree);
        let dry = self.reclaim(&["--dry-run", "--json"]);
        assert_eq!(dry.code, exit, "{code}: {}{}", dry.stdout, dry.stderr);
        let plan = json(&dry);
        let blocker = blocker(&plan, code);
        assert!(!text(blocker, &["message"]).is_empty());
        let out = self.reclaim(&["--yes", "--json"]);
        assert_eq!(out.code, exit, "{code}: {}{}", out.stdout, out.stderr);
        assert_eq!(text(&json(&out), &["code"]), code, "{}", out.stdout);
        assert!(self.sb.head(&self.id).is_none(), "{code}: it was saved");
        self.untouched(&before);
        plan
    }

    /// The tree is as `before`, in its place, its record `ready`, and no tree
    /// is in the trash.
    pub fn untouched(&self, before: &BTreeMap<String, Entry>) {
        same(&everything(&self.tree), before);
        assert_eq!(self.state(), "ready");
        if let Ok(mut entries) = std::fs::read_dir(self.trash()) {
            assert!(entries.next().is_none(), "something is in the trash");
        }
    }

    /// The reclaim ends well and the rescue holds `work`, as files by path.
    pub fn finishes(&self, work: &BTreeMap<String, Entry>) {
        let out = self.reclaim(&["--yes", "--json"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(self.state(), "reclaimed");
        assert!(!self.tree.exists() && !self.trash().exists());
        self.rescue_holds(work);
    }

    /// The files of `work` that a checkpoint is for come back with their bytes.
    pub fn rescue_holds(&self, work: &BTreeMap<String, Entry>) {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = self.sb.0.join(format!("back-{next}"));
        self.sb.restored(&self.id, &dir);
        let files = |tree: &BTreeMap<String, Entry>| -> BTreeMap<String, Vec<u8>> {
            tree.iter()
                .filter(|(path, entry)| {
                    entry.0 == "file"
                        && !path.starts_with("build/")
                        && ![".git", ".checkpoint-workspace"].contains(&path.as_str())
                })
                .map(|(path, entry)| (path.clone(), entry.3.clone()))
                .collect()
        };
        assert_eq!(files(&everything(&dir)), files(work));
    }

    /// `ws reclaim alpha --yes --json` paused at `seam`; `during` runs while
    /// it waits there.
    pub fn paused(&self, seam: &str, env: &[(&str, &str)], during: impl FnOnce()) -> Out {
        self.paused_with(&["--yes", "--json"], seam, env, during)
    }

    /// [`World::paused`] with these flags.
    pub fn paused_with(
        &self,
        flags: &[&str],
        seam: &str,
        env: &[(&str, &str)],
        during: impl FnOnce(),
    ) -> Out {
        let args = [&["ws", "reclaim", "alpha"], flags].concat();
        self.paused_command(&args, seam, env, during)
    }

    /// `ckpt` with `args`, paused at `seam`; `during` runs while it waits there.
    pub fn paused_command(
        &self,
        args: &[&str],
        seam: &str,
        env: &[(&str, &str)],
        during: impl FnOnce(),
    ) -> Out {
        let signal = self.sb.0.join("pause.signal");
        let release = self.sb.0.join("pause.release");
        let _ = std::fs::remove_file(&signal);
        let _ = std::fs::remove_file(&release);
        let child = Command::new(super::ws_sandbox::BIN)
            .current_dir(self.sb.project())
            .args(args)
            .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
            .env("CHECKPOINT_PAUSE_AT", seam)
            .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
            .env("CHECKPOINT_PAUSE_RELEASE", &release)
            .envs(env.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = Paused(Some(child));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !signal.exists() {
            let ended = child.0.as_mut().unwrap().try_wait().unwrap().is_some();
            if (ended && !signal.exists()) || Instant::now() >= deadline {
                let mut child = child.0.take().unwrap();
                let _ = child.kill();
                panic!("{seam} never engaged: {:?}", child.wait_with_output());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        during();
        std::fs::write(&release, b"go\n").unwrap();
        let output = finish::finish(child.0.take().unwrap(), ENDS, seam);
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// Kill a reclaim at `seam`.
    pub fn killed(&self, seam: &str) {
        let args = ["ws", "reclaim", "alpha", "--yes", "--json"];
        let out = self.sb.ckpt_crash(seam, &args);
        assert!(
            out.stdout.contains(&format!("CRASH-POINT {seam}")),
            "{seam}: {}{}",
            out.stdout,
            out.stderr
        );
    }
}

/// The blocker `code` of a plan.
pub fn blocker<'a>(plan: &'a JsonValue, code: &str) -> &'a JsonValue {
    let blockers = plan.as_object().and_then(|plan| plan.get("blockers"));
    blockers
        .unwrap_or_else(|| panic!("no plan: {plan:?}"))
        .as_array()
        .unwrap()
        .iter()
        .find(|blocker| text(blocker, &["code"]) == code)
        .unwrap_or_else(|| panic!("no {code} in {plan:?}"))
}

/// The row of process `pid` in the `holders` of a blocker or a detail.
pub fn holder_row(of: &JsonValue, pid: u32) -> &JsonValue {
    get(of, &["holders"])
        .as_array()
        .unwrap()
        .iter()
        .find(|row| super::ws_sandbox::int(row, &["pid"]) == i64::from(pid))
        .unwrap_or_else(|| panic!("no process {pid} in {of:?}"))
}

/// The path as the kernel takes it: any name, any length.
pub fn verbatim(path: &Path) -> PathBuf {
    match path.to_str().unwrap() {
        full if full.starts_with(r"\\?\") => path.to_path_buf(),
        full => PathBuf::from(format!(r"\\?\{}", full.replace('/', "\\"))),
    }
}

/// Every entry of a tree, by its `/` path, following no link. The bytes of a
/// file that is not on this disk, or that no read may open, are left out.
pub fn everything(tree: &Path) -> BTreeMap<String, Entry> {
    fn walk(dir: &Path, above: &str, found: &mut BTreeMap<String, Entry>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = format!("{above}{name}");
            let full = dir.join(entry.file_name());
            let about = std::fs::symlink_metadata(&full).unwrap();
            let (kind, bytes) = if about.file_type().is_symlink() {
                let target = std::fs::read_link(&full).unwrap_or_default();
                ("link", target.to_string_lossy().into_owned().into_bytes())
            } else if about.is_dir() {
                ("folder", Vec::new())
            } else {
                ("file", std::fs::read(&full).unwrap_or_default())
            };
            let entry = (
                kind,
                about.file_attributes(),
                about.last_write_time(),
                bytes,
            );
            found.insert(path.clone(), entry);
            if kind == "folder" {
                walk(&full, &format!("{path}/"), found);
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(&verbatim(tree), "", &mut found);
    found
}

/// Equal, or which entries are not.
pub fn same(now: &BTreeMap<String, Entry>, before: &BTreeMap<String, Entry>) {
    let differs: Vec<&String> = before
        .keys()
        .chain(now.keys())
        .filter(|path| before.get(*path) != now.get(*path))
        .collect();
    assert!(differs.is_empty(), "changed: {differs:?}");
}

/// Run a Windows tool that must succeed.
pub fn run(program: &str, args: &[&dyn AsRef<OsStr>]) -> String {
    let mut command = Command::new(program);
    for arg in args {
        command.arg(arg.as_ref());
    }
    let out = command.output().unwrap();
    assert!(out.status.success(), "{program}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

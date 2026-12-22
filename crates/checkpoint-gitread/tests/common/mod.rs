//! Shared test machinery: scratch directories, a trusted-git runner, and the
//! two sides of the differential comparison. `ours` asks the reader every
//! question production asks; `theirs` asks git the same.
#![allow(dead_code)]

pub mod packgen;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_fs::PlatformRootedDir;
use checkpoint_gitread::{CannotTell, GitRepo, Limits, Oid, Reason, MODE_GITLINK};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A scratch directory under the system temp dir (or
/// `CKPT_GITREAD_SCRATCH`), removed on drop. It only ever removes the
/// directory this value created.
pub struct Scratch {
    path: PathBuf,
    keep: bool,
}

impl Scratch {
    pub fn new(tag: &str) -> Scratch {
        let root = std::env::var_os("CKPT_GITREAD_SCRATCH")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let path = root.join(format!(
            "gitread-{tag}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create scratch dir");
        Scratch {
            path,
            keep: std::env::var_os("CKPT_GITREAD_KEEP").is_some(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.keep {
            let _ = checkpoint_testdir::remove_tree(&self.path);
        }
    }
}

pub fn scripts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/scripts")
}

/// The test's git: no user or system config, no locks, never an editor.
pub fn git_cmd(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .args([
            "-c",
            "safe.directory=*",
            "-c",
            "core.fsmonitor=",
            "-c",
            "gc.auto=0",
        ]);
    c
}

/// stdout of a git command, or `None` when it failed.
pub fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = git_cmd(dir).args(args).output().ok()?;
    out.status.success().then_some(out.stdout)
}

pub fn git_text(dir: &Path, args: &[&str]) -> Option<String> {
    git(dir, args).map(|b| String::from_utf8_lossy(&b).into_owned())
}

pub fn have_git() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn open_tree(path: &Path) -> Result<PlatformRootedDir, String> {
    PlatformRootedDir::open(path).map_err(|e| format!("{e}"))
}

pub fn open_repo(path: &Path) -> Result<GitRepo, CannotTell> {
    open_repo_with(path, Limits::default())
}

pub fn open_repo_with(path: &Path, limits: Limits) -> Result<GitRepo, CannotTell> {
    let tree = open_tree(path).expect("open the tree handle");
    GitRepo::open(&tree, limits)
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

pub type Section = (&'static str, Result<Vec<String>, CannotTell>);

/// Everything the reader says, section by section.
pub fn ours(repo: &GitRepo) -> Vec<Section> {
    vec![
        (
            "locate",
            Ok(vec![format!("linked {}", repo.location().linked)]),
        ),
        (
            "head",
            repo.head().map(|h| {
                vec![
                    format!("head {}", h.oid.map_or("none".into(), |o| o.to_hex())),
                    format!("branch {}", h.branch.as_deref().unwrap_or("none")),
                ]
            }),
        ),
        ("tree", ours_tree(repo)),
    ]
}

/// HEAD's tree id and every row of it, with each blob's size as read.
fn ours_tree(repo: &GitRepo) -> Result<Vec<String>, CannotTell> {
    let Some(commit) = repo.resolve_commit("HEAD")? else {
        return Ok(Vec::new());
    };
    let tree = repo.commit_tree(&commit)?;
    let mut rows = Vec::new();
    repo.visit_tree(&tree, &mut |row| {
        rows.push(row);
        Ok(())
    })?;
    let mut v = vec![format!("tree {tree}")];
    for row in rows {
        let size = if row.mode == MODE_GITLINK {
            "-".to_string()
        } else {
            repo.read_blob(&row.oid)?.len().to_string()
        };
        v.push(format!(
            "{:06o} {} {size} {}",
            row.mode,
            row.oid,
            lossy(&row.path)
        ));
    }
    Ok(v)
}

/// git's answers to the same questions (`None` where git failed).
pub fn theirs(dir: &Path) -> Vec<Option<Vec<String>>> {
    let g = |args: &[&str]| git_text(dir, args).map(|s| s.trim().to_string());
    let locate = (|| {
        let gd = g(&["rev-parse", "--absolute-git-dir"])?;
        let cd = g(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        Some(vec![format!("linked {}", gd != cd)])
    })();
    let head = g(&["rev-parse", "-q", "--verify", "HEAD"]);
    let branch = g(&["symbolic-ref", "-q", "--short", "HEAD"]);
    let tree = if head.is_some() {
        (|| {
            let mut v = vec![format!("tree {}", g(&["rev-parse", "HEAD^{tree}"])?)];
            let listed = git(
                dir,
                &["ls-tree", "-r", "-z", "--long", "--full-tree", "HEAD"],
            )?;
            for rec in listed.split(|c| *c == 0).filter(|r| !r.is_empty()) {
                let rec = lossy(rec);
                let (meta, path) = rec.split_once('\t')?;
                let f: Vec<&str> = meta.split_whitespace().collect();
                v.push(format!("{} {} {} {path}", f[0], f[2], f[3]));
            }
            Some(v)
        })()
    } else {
        Some(Vec::new())
    };
    vec![
        locate,
        Some(vec![
            format!("head {}", head.unwrap_or_else(|| "none".into())),
            format!("branch {}", branch.unwrap_or_else(|| "none".into())),
        ]),
        tree,
    ]
}

pub fn oid(s: &str) -> Oid {
    Oid::from_hex(s.as_bytes()).expect("a hex oid")
}

/// Print a unified view of two line lists that differ.
pub fn diff_lines(a: &[String], b: &[String]) -> String {
    let (sa, sb): (BTreeSet<&String>, BTreeSet<&String>) = (a.iter().collect(), b.iter().collect());
    let mut out = String::new();
    for x in sa.difference(&sb).take(8) {
        out.push_str(&format!("    ours only:   {x}\n"));
    }
    for x in sb.difference(&sa).take(8) {
        out.push_str(&format!("    git only:    {x}\n"));
    }
    out
}

/// What the reader must do with a repository.
pub enum E {
    /// Every section equals git's.
    Same,
    /// `open` refuses.
    Open(Reason),
    /// `open` succeeds; these sections refuse and the others equal git's.
    Sections(&'static [(&'static str, Reason)]),
}

pub fn check_case(root: &Path, name: &str, expect: &E) -> Result<(), String> {
    let path = root.join(name);
    let repo = match (open_repo(&path), expect) {
        (Err(e), E::Open(want)) if e.reason == *want => return Ok(()),
        (Err(e), E::Open(want)) => {
            return Err(format!("{name}: refused, but expected {want:?}: {e}"))
        }
        (Ok(_), E::Open(want)) => return Err(format!("{name}: opened, expected refusal {want:?}")),
        (Err(e), _) => return Err(format!("{name}: cannot open: {e}")),
        (Ok(r), _) => r,
    };
    let refusals: &[(&str, Reason)] = match expect {
        E::Sections(list) => list,
        _ => &[],
    };
    let mut problems = Vec::new();
    for ((sec, o), t) in ours(&repo).iter().zip(theirs(&path)) {
        let want = refusals.iter().find(|(s, _)| s == sec).map(|(_, r)| *r);
        match (want, o, t) {
            (Some(want), Err(e), _) if e.reason == want => {}
            (Some(want), Err(e), _) => {
                problems.push(format!("[{sec}] expected {want:?}, refused with {e}"))
            }
            (Some(want), Ok(_), _) => {
                problems.push(format!("[{sec}] answered, expected a refusal {want:?}"))
            }
            (None, Err(e), _) => problems.push(format!("[{sec}] refused unexpectedly: {e}")),
            (None, Ok(_), None) => problems.push(format!("[{sec}] answered where git failed")),
            (None, Ok(o), Some(t)) if *o == t => {}
            (None, Ok(o), Some(t)) => {
                problems.push(format!("[{sec}] differs from git:\n{}", diff_lines(o, &t)))
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("{name}:\n  {}", problems.join("\n  ")))
    }
}

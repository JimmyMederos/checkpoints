//! Shared test machinery: scratch directories, a trusted-git runner, and the
//! two sides of the differential comparison. `ours` asks the reader every
//! question; `theirs` asks git the same question with no hostile
//! configuration anywhere in the repositories under test.
#![allow(dead_code)]

pub mod packgen;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_fs::PlatformRootedDir;
use checkpoint_gitread::{
    CannotTell, GitRepo, Limits, Oid, ReachOpts, Reason, RefSet, ReflogScope, StatusOptions,
    WorktreeChangeKind,
};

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

fn nonzero(o: &str) -> String {
    if o.is_empty() || o.bytes().all(|c| c == b'0') {
        "none".into()
    } else {
        o.to_string()
    }
}

pub type Section = (&'static str, Result<Vec<String>, CannotTell>);
pub type RefSection = (&'static str, Option<Vec<String>>);

pub const SECTIONS: &[&str] = &[
    "locate",
    "head",
    "refs",
    "stash",
    "reflogs",
    "worktrees",
    "config",
    "status",
    "untracked",
    "history",
    "staged_lost",
];

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn wt_kind(k: WorktreeChangeKind) -> &'static str {
    match k {
        WorktreeChangeKind::Modified | WorktreeChangeKind::ModeChanged => "M",
        WorktreeChangeKind::Deleted => "D",
        WorktreeChangeKind::TypeChanged => "T",
    }
}

/// Everything the reader says, section by section.
pub fn ours(repo: &GitRepo) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    out.push((
        "locate",
        Ok(vec![format!("linked {}", repo.location().linked)]),
    ));
    out.push((
        "head",
        repo.head().map(|h| {
            vec![
                format!("head {}", h.oid.map_or("none".into(), |o| o.to_hex())),
                format!("branch {}", h.branch.as_deref().unwrap_or("none")),
            ]
        }),
    ));
    out.push((
        "refs",
        repo.refs().map(|l| {
            sorted(
                l.refs
                    .iter()
                    .map(|r| format!("ref {} {}", r.name, r.oid))
                    .collect(),
            )
        }),
    ));
    out.push((
        "stash",
        repo.stashes().map(|s| {
            let mut v = vec![format!("stashes {}", s.len())];
            v.extend(s.iter().map(|e| format!("stash {}", e.oid)));
            v
        }),
    ));
    out.push((
        "reflogs",
        repo.reflog_names().and_then(|names| {
            let mut v = Vec::new();
            for n in names.iter() {
                let c = repo.reflog(n)?.map_or(0, |l| l.len());
                v.push(format!("reflog {n} {c}"));
            }
            Ok(sorted(v))
        }),
    ));
    out.push((
        "worktrees",
        repo.worktrees().map(|ws| {
            let mut v = vec![format!("worktrees_other {}", ws.len() - 1)];
            v.extend(sorted(
                ws.iter()
                    .map(|w| {
                        format!(
                            "wt {} {}",
                            w.head.oid.map_or("none".into(), |o| o.to_hex()),
                            w.head.symref.as_deref().unwrap_or("detached")
                        )
                    })
                    .collect(),
            ));
            v
        }),
    ));
    out.push((
        "config",
        (|| {
            let mut v: Vec<String> = repo
                .config()
                .entries()
                .iter()
                .filter(|e| e.origin == checkpoint_gitread::ConfigOrigin::Common)
                .map(|e| {
                    format!(
                        "cfg {}={}",
                        e.full_key(),
                        e.value.as_deref().unwrap_or("<none>")
                    )
                })
                .collect();
            for r in repo.remotes()?.iter() {
                for u in &r.urls {
                    v.push(format!("remote {} {}", r.name, u));
                }
            }
            Ok(sorted(v))
        })(),
    ));
    out.push(("status", ours_status(repo)));
    out.push((
        "untracked",
        repo.untracked().map(|u| {
            sorted(
                u.iter()
                    .map(|p| format!("untracked {}", lossy(p)))
                    .collect(),
            )
        }),
    ));
    out.push(("history", ours_history(repo)));
    out.push((
        "staged_lost",
        repo.staged_divergent().map(|d| {
            sorted(
                d.iter()
                    .map(|x| format!("staged_lost {}@{}", lossy(&x.path), x.oid))
                    .collect(),
            )
        }),
    ));
    out
}

fn ours_status(repo: &GitRepo) -> Result<Vec<String>, CannotTell> {
    let st = repo.status(StatusOptions { untracked: false })?;
    let links: BTreeSet<&Vec<u8>> = st.gitlinks.iter().collect();
    let mut v = Vec::new();
    let mut modified = BTreeSet::new();
    for c in &st.staged {
        if links.contains(&c.path) {
            continue;
        }
        let k = match c.kind {
            checkpoint_gitread::ChangeKind::Added => "A",
            checkpoint_gitread::ChangeKind::Modified => "M",
            checkpoint_gitread::ChangeKind::Deleted => "D",
            checkpoint_gitread::ChangeKind::TypeChanged => "T",
        };
        v.push(format!("staged {k} {}", lossy(&c.path)));
        modified.insert(c.path.clone());
    }
    for w in &st.worktree {
        v.push(format!("worktree {} {}", wt_kind(w.kind), lossy(&w.path)));
        modified.insert(w.path.clone());
    }
    for p in &st.intent_to_add {
        v.push(format!("worktree A {}", lossy(p)));
        modified.insert(p.clone());
    }
    for p in &st.unmerged {
        v.push(format!("unmerged {}", lossy(p)));
        modified.insert(p.clone());
    }
    for p in &modified {
        v.push(format!("modified {}", lossy(p)));
    }
    let idx = repo.index()?;
    let paths: BTreeSet<&Vec<u8>> = idx.entries.iter().map(|e| &e.path).collect();
    v.push(format!("tracked {}", paths.len()));
    for h in &st.hidden {
        v.push(format!("hidden {}", lossy(h)));
    }
    Ok(sorted(v))
}

fn ours_history(repo: &GitRepo) -> Result<Vec<String>, CannotTell> {
    let mut v = Vec::new();
    let head = repo.head()?;
    let o = ReachOpts { max_ids: 100_000 };
    if head.oid.is_some() {
        v.push(format!(
            "unpushed_head {}",
            repo.reach(&[RefSet::Head], &[RefSet::Remotes], o)?.count
        ));
        for id in &repo.reach(&[RefSet::Head], &[RefSet::Remotes], o)?.ids {
            v.push(format!("unpushed_head_id {id}"));
        }
        v.push(format!(
            "unpushed_all {}",
            repo.reach(
                &[RefSet::Heads, RefSet::Tags, RefSet::Head],
                &[RefSet::Remotes],
                o
            )?
            .count
        ));
        v.push(format!(
            "unheld_head {}",
            repo.reach(
                &[RefSet::Head],
                &[RefSet::Heads, RefSet::Tags, RefSet::Remotes],
                o
            )?
            .count
        ));
        for id in &repo.reflog_only(ReflogScope::Current, o)?.ids {
            v.push(format!("reflog_only {id}"));
        }
        if let Some(b) = &head.branch {
            let upstream = repo.upstream(b)?;
            let up = upstream.as_ref().and_then(|u| u.short_name());
            v.push(format!("upstream {}", up.unwrap_or("none")));
        }
    }
    Ok(sorted(v))
}

/// git's answers to the same questions.
pub fn theirs(dir: &Path) -> Vec<RefSection> {
    let g = |args: &[&str]| git_text(dir, args);
    let mut out: Vec<RefSection> = Vec::new();

    out.push((
        "locate",
        (|| {
            let gd = g(&["rev-parse", "--absolute-git-dir"])?;
            let cd = g(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
            Some(vec![format!("linked {}", gd.trim() != cd.trim())])
        })(),
    ));
    out.push((
        "head",
        (|| {
            let h = g(&["rev-parse", "-q", "--verify", "HEAD"]).map(|s| s.trim().to_string());
            let b = g(&["symbolic-ref", "-q", "--short", "HEAD"]).map(|s| s.trim().to_string());
            // `rev-parse --verify HEAD` fails for an unborn HEAD, and for a
            // HEAD that is garbage: the caller compares with our answer only
            // when git had one.
            g(&["rev-parse", "--git-dir"])?;
            Some(vec![
                format!("head {}", h.unwrap_or_else(|| "none".into())),
                format!("branch {}", b.unwrap_or_else(|| "none".into())),
            ])
        })(),
    ));
    out.push((
        "refs",
        g(&["for-each-ref", "--format=ref %(refname) %(objectname)"])
            .map(|s| sorted(s.lines().map(str::to_string).collect())),
    ));
    out.push((
        "stash",
        g(&["stash", "list", "--format=%H"]).map(|s| {
            let mut v = vec![format!("stashes {}", s.lines().count())];
            v.extend(s.lines().map(|l| format!("stash {l}")));
            v
        }),
    ));
    out.push((
        "reflogs",
        (|| {
            let names = g(&["for-each-ref", "--format=%(refname)"])?;
            let mut v = Vec::new();
            for n in std::iter::once("HEAD").chain(names.lines()) {
                if git(dir, &["reflog", "exists", n]).is_some() {
                    let c = g(&["reflog", "show", "--format=%H", n])?.lines().count();
                    v.push(format!("reflog {n} {c}"));
                }
            }
            Some(sorted(v))
        })(),
    ));
    out.push((
        "worktrees",
        g(&["worktree", "list", "--porcelain"]).map(|s| {
            let mut wts = Vec::new();
            let (mut oid, mut br) = (String::new(), String::from("detached"));
            let mut open = false;
            for l in s.lines().chain(std::iter::once("")) {
                if l.is_empty() {
                    if open {
                        wts.push(format!("wt {} {}", nonzero(&oid), br));
                    }
                    open = false;
                    oid.clear();
                    br = "detached".into();
                } else if l.starts_with("worktree ") {
                    open = true;
                } else if let Some(h) = l.strip_prefix("HEAD ") {
                    oid = h.to_string();
                } else if let Some(b) = l.strip_prefix("branch ") {
                    br = b.to_string();
                }
            }
            let mut v = vec![format!("worktrees_other {}", wts.len().saturating_sub(1))];
            v.extend(sorted(wts));
            v
        }),
    ));
    out.push((
        "config",
        git(dir, &["config", "--local", "--null", "--list"])
            .or_else(|| Some(Vec::new()))
            .map(|b| {
                let mut v = Vec::new();
                for rec in b.split(|c| *c == 0).filter(|r| !r.is_empty()) {
                    let rec = lossy(rec);
                    let (k, val) = match rec.split_once('\n') {
                        Some((k, val)) => (k.to_string(), val.to_string()),
                        None => (rec.clone(), "<none>".to_string()),
                    };
                    v.push(format!("cfg {k}={val}"));
                    if let Some(rest) = k.strip_prefix("remote.") {
                        if let Some(name) = rest.strip_suffix(".url") {
                            v.push(format!("remote {name} {val}"));
                        }
                    }
                }
                sorted(v)
            }),
    ));
    out.push(("status", theirs_status(dir)));
    out.push((
        "untracked",
        git(dir, &["ls-files", "-o", "-z"]).map(|b| {
            sorted(
                b.split(|c| *c == 0)
                    .filter(|r| !r.is_empty())
                    .map(|p| format!("untracked {}", lossy(p)))
                    .collect(),
            )
        }),
    ));
    out.push(("history", theirs_history(dir)));
    out.push(("staged_lost", theirs_staged_lost(dir)));
    out
}

fn theirs_status(dir: &Path) -> Option<Vec<String>> {
    let st = git(
        dir,
        &[
            "-c",
            "status.renames=false",
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=no",
            "--ignore-submodules=all",
        ],
    )?;
    let mut v = Vec::new();
    let mut modified = BTreeSet::new();
    for rec in st.split(|c| *c == 0).filter(|r| !r.is_empty()) {
        let s = lossy(rec);
        let mut it = s.splitn(2, ' ');
        let ty = it.next()?;
        let rest = it.next().unwrap_or("");
        match ty {
            "1" => {
                let f: Vec<&str> = rest.splitn(8, ' ').collect();
                let xy = f.first()?;
                let path = f.get(7)?;
                let (x, y) = (xy.as_bytes()[0] as char, xy.as_bytes()[1] as char);
                if x != '.' {
                    v.push(format!("staged {x} {path}"));
                }
                if y != '.' {
                    v.push(format!("worktree {y} {path}"));
                }
                modified.insert(path.to_string());
            }
            "u" => {
                let f: Vec<&str> = rest.splitn(10, ' ').collect();
                let path = f.get(9)?;
                v.push(format!("unmerged {path}"));
                modified.insert(path.to_string());
            }
            _ => {}
        }
    }
    for p in &modified {
        v.push(format!("modified {p}"));
    }
    let files = git(dir, &["ls-files", "-z"])?;
    let uniq: BTreeSet<&[u8]> = files.split(|c| *c == 0).filter(|r| !r.is_empty()).collect();
    v.push(format!("tracked {}", uniq.len()));
    let lv = git(dir, &["ls-files", "-v", "-z"])?;
    for rec in lv.split(|c| *c == 0).filter(|r| r.len() > 2) {
        let tag = rec[0] as char;
        if tag != 'H' && tag != 'M' && (tag == 'S' || tag.is_ascii_lowercase()) {
            v.push(format!("hidden {}", lossy(&rec[2..])));
        }
    }
    Some(sorted(v))
}

fn theirs_history(dir: &Path) -> Option<Vec<String>> {
    let g = |args: &[&str]| git_text(dir, args);
    let mut v = Vec::new();
    g(&["rev-parse", "--git-dir"])?;
    if g(&["rev-parse", "-q", "--verify", "HEAD"]).is_some() {
        let cnt = |a: &[&str]| -> Option<String> { Some(g(a)?.trim().to_string()) };
        v.push(format!(
            "unpushed_head {}",
            cnt(&["rev-list", "--count", "HEAD", "--not", "--remotes"])?
        ));
        for l in g(&["rev-list", "HEAD", "--not", "--remotes"])?.lines() {
            v.push(format!("unpushed_head_id {l}"));
        }
        v.push(format!(
            "unpushed_all {}",
            cnt(&[
                "rev-list",
                "--count",
                "--branches",
                "--tags",
                "HEAD",
                "--not",
                "--remotes"
            ])?
        ));
        v.push(format!(
            "unheld_head {}",
            cnt(&[
                "rev-list",
                "--count",
                "HEAD",
                "--not",
                "--branches",
                "--tags",
                "--remotes"
            ])?
        ));
        for l in g(&[
            "rev-list",
            "--single-worktree",
            "--reflog",
            "--not",
            "--glob=refs/*",
        ])?
        .lines()
        {
            v.push(format!("reflog_only {l}"));
        }
        if let Some(b) = g(&["symbolic-ref", "-q", "--short", "HEAD"]) {
            let _ = b;
            let up = g(&[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}",
            ])
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "none".into());
            v.push(format!("upstream {up}"));
        }
    }
    Some(sorted(v))
}

fn raw_hash(dir: &Path, path: &str) -> String {
    use std::io::Write;
    use std::process::Stdio;
    let abs = dir.join(path);
    if let Ok(t) = std::fs::read_link(&abs) {
        // A link is hashed as its target text (git hash-object would follow it).
        use std::os::unix::ffi::OsStrExt;
        let mut c = git_cmd(dir)
            .args(["hash-object", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn git");
        c.stdin
            .take()
            .expect("stdin")
            .write_all(t.as_os_str().as_bytes())
            .expect("write");
        let out = c.wait_with_output().expect("git");
        return String::from_utf8_lossy(&out.stdout).trim().to_string();
    }
    if abs.is_file() {
        return git_text(dir, &["hash-object", "--no-filters", "--", path])
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "missing".into());
    }
    "missing".into()
}

fn theirs_staged_lost(dir: &Path) -> Option<Vec<String>> {
    let unborn = git(dir, &["rev-parse", "-q", "--verify", "HEAD"]).is_none();
    let mut v = Vec::new();
    if unborn {
        // Everything in the index is staged.
        let ls = git(dir, &["ls-files", "-s", "-z"])?;
        for rec in ls.split(|c| *c == 0).filter(|r| !r.is_empty()) {
            let s = lossy(rec);
            let (meta, path) = s.split_once(TAB)?;
            let f: Vec<&str> = meta.split(' ').collect();
            if f[0] == "160000" || f[1] == "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391" || f[2] != "0"
            {
                continue;
            }
            if raw_hash(dir, path) != f[1] {
                v.push(format!("staged_lost {path}@{}", f[1]));
            }
        }
        return Some(sorted(v));
    }
    let names = git(
        dir,
        &[
            "diff",
            "--cached",
            "--no-renames",
            "--diff-filter=AMTCR",
            "--name-only",
            "-z",
        ],
    )?;
    for p in names.split(|c| *c == 0).filter(|r| !r.is_empty()) {
        let path = lossy(p);
        let line = git_text(dir, &["ls-files", "-s", "-z", "--", &path])?;
        let line = line.split(NUL).next().unwrap_or("");
        let (meta, _) = line.split_once(TAB)?;
        let f: Vec<&str> = meta.split(' ').collect();
        let (mode, blob) = (f[0], f[1]);
        if mode == "160000" || blob == "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391" {
            continue;
        }
        if raw_hash(dir, &path) != blob {
            v.push(format!("staged_lost {path}@{blob}"));
        }
    }
    Some(sorted(v))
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

const TAB: char = '\u{9}';
const NUL: char = '\u{0}';
/// What the reader must do with a repository.
pub enum E {
    /// Every section equals git's.
    Same,
    /// Every section equals git's, except that the work-tree comparison may
    /// report MORE modified paths: git converts line endings and filters
    /// before comparing, the reader compares raw bytes.
    Raw,
    /// Every section equals git's except `history`, which is refused.
    HistoryRefused(Reason),
    /// `open` refuses.
    Open(Reason),
    /// `open` succeeds; these sections refuse.
    Sections(&'static [(&'static str, Reason)]),
}

pub fn check_case(
    root: &Path,
    name: &str,
    expect: &E,
    report: &mut Vec<String>,
) -> Result<(), String> {
    let path = root.join(name);
    let repo = match (open_repo(&path), expect) {
        (Err(e), E::Open(want)) => {
            if e.reason == *want {
                report.push(format!("REFUSED  {name:<20} {}", e.reason.code()));
                return Ok(());
            }
            return Err(format!(
                "{name}: refused with {} but expected {want:?}: {e}",
                e.reason.code()
            ));
        }
        (Ok(_), E::Open(want)) => return Err(format!("{name}: opened, expected refusal {want:?}")),
        (Err(e), _) => return Err(format!("{name}: cannot open: {e}")),
        (Ok(r), _) => r,
    };
    let ours = ours(&repo);
    let theirs = theirs(&path);
    let mut problems = Vec::new();
    let mut refused = Vec::new();
    for ((sec, o), (sec2, t)) in ours.iter().zip(theirs.iter()) {
        assert_eq!(sec, sec2);
        let must_refuse = match expect {
            E::HistoryRefused(r) if *sec == "history" => Some(*r),
            E::Sections(list) => list.iter().find(|(s, _)| s == sec).map(|(_, r)| *r),
            _ => None,
        };
        match (must_refuse, o, t) {
            (Some(want), Err(e), _) => {
                if e.reason == want {
                    refused.push(format!("{sec}:{}", e.reason.code()));
                } else {
                    problems.push(format!(
                        "[{sec}] refused with {} ({}), expected {want:?}",
                        e.reason.code(),
                        e.detail
                    ));
                }
            }
            (Some(want), Ok(_), _) => {
                problems.push(format!("[{sec}] answered, expected a refusal {want:?}"))
            }
            (None, Err(e), _) => {
                if matches!(expect, E::Sections(_)) {
                    // Another section may depend on the damaged part.
                    refused.push(format!("{sec}:{}", e.reason.code()));
                } else {
                    problems.push(format!("[{sec}] refused unexpectedly: {e}"));
                }
            }
            (None, Ok(o), Some(t)) => {
                if o != t {
                    let mut extra_ok = false;
                    if matches!(expect, E::Raw) && *sec == "status" {
                        // Raw bytes: git converts line endings and filters before it
                        // compares, we do not. The two may disagree about which
                        // work-tree paths are modified, in either direction, and
                        // about nothing else.
                        let both: Vec<&String> = o
                            .iter()
                            .filter(|l| !t.contains(*l))
                            .chain(t.iter().filter(|l| !o.contains(*l)))
                            .collect();
                        extra_ok = both
                            .iter()
                            .all(|l| l.starts_with("worktree M ") || l.starts_with("modified "));
                        if extra_ok {
                            report.push(format!(
                                "   raw-bytes differences in {name}: {}",
                                both.iter()
                                    .map(|s| s.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ));
                        }
                    }
                    if !extra_ok {
                        problems.push(format!("[{sec}] differs from git:\n{}", diff_lines(o, t)));
                    }
                }
            }
            (None, Ok(_), None) => {
                report.push(format!("   note: {name} [{sec}] answered where git failed"));
            }
        }
    }
    if problems.is_empty() {
        report.push(format!(
            "OK       {name:<20} {}",
            if refused.is_empty() {
                "all sections equal git".to_string()
            } else {
                format!("refused {}", refused.join(" "))
            }
        ));
        Ok(())
    } else {
        Err(format!("{name}:\n  {}", problems.join("\n  ")))
    }
}

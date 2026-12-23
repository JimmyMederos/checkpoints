//! `ckpt ws new <name> --recycle`: a released workspace's tree becomes the
//! new workspace in place (docs/HAZARDS.md H150-H154).
//!
//! Every recycled tree is compared, entry by entry (type, permission bits,
//! bytes, link target, empty directories), with what `git worktree add`
//! writes for the same commit, outside what `.ckptignore` names (the
//! carried-forward build output, which must keep its inode and mtime), and
//! its index with git's own (`git ls-files -s`); `git status` must be clean.
//! What the previous agent left (untracked and git-ignored files, an
//! uncommitted edit) must come back whole from `ws restore --to`.
//!
//! A recycle refuses a tree it cannot show no process uses, and a machine
//! with Linux always has processes it cannot inspect without privilege (`ssh-agent`,
//! `systemd --user`), so these tests pass `--sudo-scan` and need
//! passwordless sudo; without it each says SKIPPED loudly and passes.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/dry_run_snapshot.rs"]
mod dry_run_snapshot;
#[path = "cli/recycle_os.rs"]
mod recycle_os;
#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use recycle_os::{as_committed, executable, identity, names_of, sudo_ok, Sitting};
use support::{get, snapshot, text, write, Entry, Out, World};

#[path = "ws_recycle/after_proof.rs"]
mod after_proof;
#[path = "ws_recycle/auto_policy.rs"]
mod auto_policy;
#[path = "ws_recycle/auto_route.rs"]
mod auto_route;
#[path = "ws_recycle/auto_route_more.rs"]
mod auto_route_more;
#[path = "ws_recycle/clean_start.rs"]
mod clean_start;
#[path = "ws_recycle/exact.rs"]
mod exact;
#[path = "ws_recycle/others_on_the_head.rs"]
mod others_on_the_head;
#[cfg(target_os = "linux")]
#[path = "ws_recycle/passing.rs"]
mod passing;
#[path = "ws_recycle/refusals.rs"]
mod refusals;
#[path = "ws_recycle/review_r1.rs"]
mod review_r1;
#[path = "ws_recycle/review_r2.rs"]
mod review_r2;
#[path = "ws_recycle/review_r3.rs"]
mod review_r3;
#[path = "ws_recycle/route_limits.rs"]
mod route_limits;
#[cfg(target_os = "linux")]
#[path = "ws_recycle/sudo_scan.rs"]
mod sudo_scan;

const LIMIT: Duration = Duration::from_secs(120);

fn ck(w: &World, args: &[&str]) -> Out {
    w.ckpt_within(&[], args, LIMIT)
}

fn ok(w: &World, args: &[&str]) -> checkpoint_format::JsonValue {
    let mut all = args.to_vec();
    all.push("--json");
    let out = ck(w, &all);
    assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
    out.json()
}

fn head(w: &World, rev: &str) -> String {
    w.git(&w.proj(), &["rev-parse", rev]).trim().to_string()
}

/// The project of [`World::new`], plus ignore rules (committed: target/ and
/// node_modules/ are rebuildable; .env and *.local git-ignored but
/// valuable), a second line of history (`c2`: every kind of change against
/// `c1`), and a saved project head (a workspace save needs one).
fn world(tag: &str) -> (World, String, String) {
    let w = World::new(tag);
    let proj = w.proj();
    write(
        &proj,
        ".gitignore",
        "target/\nnode_modules/\n.env\n*.local\n",
    );
    write(&proj, ".ckptignore", "target/\nnode_modules/\n");
    // Undo World's exclude of /.ckptignore: here it is tracked.
    let exclude = proj.join(".git/info/exclude");
    let kept: String = fs::read_to_string(&exclude)
        .unwrap()
        .lines()
        .filter(|l| *l != "/.ckptignore")
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(&exclude, kept).unwrap();
    as_committed(&w);
    for i in 0..40 {
        write(&proj, &format!("keep/k{i:02}.txt"), &format!("kept {i}\n"));
    }
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c1"]);
    let c1 = head(&w, "HEAD");
    // c2: content, delete, add, file->dir, dir->file, modes, links, bulk.
    write(&proj, "src/main.rs", "fn main() { println!(\"c2\"); }\n");
    fs::remove_file(proj.join("two.txt")).unwrap();
    write(&proj, "new/added.txt", "added in c2\n");
    fs::remove_file(proj.join("empty.txt")).unwrap();
    write(&proj, "empty.txt/inner.txt", "a file became a directory\n");
    fs::remove_dir_all(proj.join("src/deep")).unwrap();
    write(&proj, "src/deep", "a directory became a file\n");
    executable(&w, "bin/run.sh", false);
    executable(&w, "README.md", true);
    #[cfg(unix)]
    for (link, leads_to) in [("main-link", "README.md"), ("keep/k00.txt", "k01.txt")] {
        fs::remove_file(proj.join(link)).unwrap();
        std::os::unix::fs::symlink(leads_to, proj.join(link)).unwrap();
    }
    for i in 0..300 {
        write(
            &proj,
            &format!("gen/g{i:03}.txt"),
            &format!("generated {i}\n"),
        );
    }
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c2"]);
    let c2 = head(&w, "HEAD");
    let out = ck(&w, &["save", "-m", "project"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    (w, c1, c2)
}

/// An agent's day in workspace `name` at `rev`: build output, secrets,
/// tool state, notes, an uncommitted edit. Then released.
fn agent_day(w: &World, name: &str, rev: &str) -> PathBuf {
    ok(w, &["ws", "new", name, "--rev", rev, "--no-sync"]);
    let ws = w.ws(name);
    write(&ws, "target/debug/app", "binary built at the old commit\n");
    write(&ws, "target/debug/.fingerprint/app/dep", "fingerprint\n");
    write(
        &ws,
        "node_modules/left-pad/index.js",
        "module.exports = 1;\n",
    );
    write(&ws, ".env", "SECRET=hunter2\n");
    write(&ws, "settings.local", "local settings\n");
    write(&ws, ".claude/settings.local.json", "{\"agent\": \"one\"}\n");
    write(&ws, "notes/HANDOFF.md", "what I was doing\n");
    write(&ws, "README.md", "the project, edited and not committed\n");
    let out = ck(w, &["ws", "release", name]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    ws
}

fn rebuildable(path: &str) -> bool {
    path == "target"
        || path.starts_with("target/")
        || path == "node_modules"
        || path.starts_with("node_modules/")
}

/// The tree at `ws` is git's checkout of `commit` (outside the
/// carried-forward roots), git sees it clean, and its index is git's.
fn assert_exact(w: &World, ws: &Path, commit: &str) {
    let ours: Vec<(String, Entry)> = snapshot(ws)
        .into_iter()
        .filter(|(p, _)| !rebuildable(p))
        .collect();
    let reference = w.git_checkout_snapshot(commit);
    if ours != reference {
        let a: std::collections::BTreeMap<_, _> = ours.iter().cloned().collect();
        let b: std::collections::BTreeMap<_, _> = reference.iter().cloned().collect();
        for (k, v) in &a {
            if b.get(k) != Some(v) {
                eprintln!("ours   {k}: {v:?} / git {:?}", b.get(k));
            }
        }
        for k in b.keys() {
            if !a.contains_key(k) {
                eprintln!("missing {k}");
            }
        }
        panic!("the tree differs from git's checkout of {commit}");
    }
    assert_eq!(
        w.git(ws, &["status", "--porcelain"]),
        "",
        "git status is not clean"
    );
    assert_eq!(w.git(ws, &["diff"]), "");
    assert_eq!(w.git(ws, &["diff", "--cached"]), "");
    assert_eq!(w.git(ws, &["rev-parse", "HEAD"]).trim(), commit);
    let dir = w.base.join("reference-index");
    w.git(
        &w.proj(),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            dir.to_str().unwrap(),
            commit,
        ],
    );
    let theirs = w.staged(&dir);
    w.git(
        &w.proj(),
        &["worktree", "remove", "--force", dir.to_str().unwrap()],
    );
    assert_eq!(w.staged(ws), theirs, "the index differs from git's");
}

fn record_by_name(w: &World, name: &str) -> checkpoint_format::JsonValue {
    w.records()
        .into_iter()
        .find(|r| text(r, &["name"]) == name)
        .unwrap_or_else(|| panic!("no record named {name}"))
}

/// Every refusal changes nothing: the tree, its git state and the records
/// are as they were.
fn assert_untouched(w: &World, ws: &Path, before: &[(String, Entry)], records: usize) {
    assert_eq!(snapshot(ws), before, "the tree changed");
    assert_eq!(w.records().len(), records, "a record was left");
    assert_eq!(text(&record_by_name(w, "agent-1"), &["state"]), "ready");
    let names = support::names(ws.parent().unwrap());
    assert!(
        !names.iter().any(|n| n.starts_with(".ckpt-recycle-")),
        "{names:?}"
    );
}

/// Run a recycle into `agent-2` held at the pause right before the first
/// removal, do `meanwhile` there, and return what it ended with.
fn paused_recycle(w: &World, c2: &str, meanwhile: impl FnOnce()) -> Out {
    paused_at("ws-recycle:staged-before-last-checks", w, c2, meanwhile)
}

/// [`paused_recycle`], held at the pause `at`.
fn paused_at(at: &str, w: &World, c2: &str, meanwhile: impl FnOnce()) -> Out {
    let pause = w.base.join("pause");
    fs::create_dir_all(&pause).unwrap();
    let (signal, release) = (pause.join("signal"), pause.join("release"));
    // Those of an earlier pause in this world.
    let _ = (fs::remove_file(&signal), fs::remove_file(&release));
    let mut command = w.ckpt_command(&[
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        c2,
    ]);
    command
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", at)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = command.spawn().unwrap();
    let deadline = std::time::Instant::now() + LIMIT;
    while !signal.exists() {
        assert!(std::time::Instant::now() < deadline, "never paused");
        std::thread::sleep(Duration::from_millis(20));
    }
    meanwhile();
    fs::write(&release, "").unwrap();
    let output = child.wait_with_output().unwrap();
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

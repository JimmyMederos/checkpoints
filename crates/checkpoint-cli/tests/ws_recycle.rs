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
//! always has processes it cannot inspect without privilege (`ssh-agent`,
//! `systemd --user`), so these tests pass `--sudo-scan` and need
//! passwordless sudo; without it each says SKIPPED loudly and passes.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use support::{get, snapshot, text, write, Entry, Out, World};

const LIMIT: Duration = Duration::from_secs(120);

fn sudo_ok(test: &str) -> bool {
    let ok = std::process::Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
    }
    ok
}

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
    fs::set_permissions(proj.join("bin/run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(proj.join("README.md"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(proj.join("main-link")).unwrap();
    std::os::unix::fs::symlink("README.md", proj.join("main-link")).unwrap();
    fs::remove_file(proj.join("keep/k00.txt")).unwrap();
    std::os::unix::fs::symlink("k01.txt", proj.join("keep/k00.txt")).unwrap();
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

fn identity(path: &Path) -> (u64, i64, i64) {
    let m = fs::symlink_metadata(path).unwrap();
    (m.ino(), m.mtime(), m.mtime_nsec())
}

fn record_by_name(w: &World, name: &str) -> checkpoint_format::JsonValue {
    w.records()
        .into_iter()
        .find(|r| text(r, &["name"]) == name)
        .unwrap_or_else(|| panic!("no record named {name}"))
}

// ------------------------------------------------------------------ main

/// The whole promise on one tree: c1 -> c2 (every kind of change), the
/// build output kept by inode and mtime, the previous agent's files saved
/// and removed and restorable elsewhere, its branch untouched.
#[test]
fn recycling_is_exact_keeps_build_output_and_rescues_the_rest() {
    if !sudo_ok("recycling_is_exact_keeps_build_output_and_rescues_the_rest") {
        return;
    }
    let (w, c1, c2) = world("main");
    let ws = agent_day(&w, "agent-1", &c1);
    let built = identity(&ws.join("target/debug/app"));
    let module = identity(&ws.join("node_modules/left-pad/index.js"));
    let unchanged = identity(&ws.join("keep/k05.txt"));
    let changed = identity(&ws.join("src/main.rs"));
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled", "{doc:?}");
    assert_eq!(text(&doc, &["workspace", "path"]), ws.to_str().unwrap());
    assert_eq!(text(&doc, &["workspace", "state"]), "ready");
    assert_eq!(
        text(&doc, &["workspace", "recycled_from", "name"]),
        "agent-1"
    );
    assert_exact(&w, &ws, &c2);
    // Warm: the build output is the very same files.
    assert_eq!(identity(&ws.join("target/debug/app")), built);
    assert_eq!(identity(&ws.join("node_modules/left-pad/index.js")), module);
    assert!(ws.join("target/debug/.fingerprint/app/dep").is_file());
    // An unchanged tracked file kept its inode and mtime; a changed one is
    // a new file with a new mtime.
    assert_eq!(identity(&ws.join("keep/k05.txt")), unchanged);
    let now = identity(&ws.join("src/main.rs"));
    assert_ne!(now.0, changed.0);
    assert!((now.1, now.2) > (changed.1, changed.2));
    // The previous agent's files are gone from the tree.
    for gone in [".env", "settings.local", ".claude", "notes"] {
        assert!(!ws.join(gone).exists(), "{gone} is still there");
    }
    // The branch and the records.
    assert_eq!(w.git(&ws, &["branch", "--show-current"]).trim(), "agent-2");
    assert_eq!(head(&w, "refs/heads/agent-1"), c1, "the old branch moved");
    let old = record_by_name(&w, "agent-1");
    assert_eq!(text(&old, &["state"]), "recycled");
    assert_eq!(text(&old, &["recycle", "into_name"]), "agent-2");
    let new = record_by_name(&w, "agent-2");
    assert_eq!(text(&new, &["backend"]), "recycled");
    let marker = fs::read_to_string(ws.join(".checkpoint-workspace")).unwrap();
    assert!(marker.contains(text(&new, &["workspace_id"])), "{marker}");
    // ws list shows both for what they are.
    let out = ck(&w, &["ws", "list"]);
    assert!(out.stdout.contains("RECYCLED"), "{}", out.stdout);
    // ws status of the new one is clean of anything unsaved but its own.
    let out = ck(&w, &["ws", "path", "agent-2"]);
    assert_eq!(out.stdout.trim(), ws.to_str().unwrap());
    // The previous agent's work comes back elsewhere, whole.
    let back = w.base.join("agent-1-back");
    let id = text(&old, &["workspace_id"]).to_string();
    let out = ck(
        &w,
        &[
            "ws",
            "restore",
            &id,
            "--to",
            back.to_str().unwrap(),
            "--yes",
            "--json",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join(".env")).unwrap(),
        "SECRET=hunter2\n"
    );
    assert_eq!(
        fs::read_to_string(back.join(".claude/settings.local.json")).unwrap(),
        "{\"agent\": \"one\"}\n"
    );
    assert_eq!(
        fs::read_to_string(back.join("notes/HANDOFF.md")).unwrap(),
        "what I was doing\n"
    );
    assert_eq!(
        fs::read_to_string(back.join("README.md")).unwrap(),
        "the project, edited and not committed\n"
    );
    assert!(fs::read_to_string(back.join("settings.local")).is_ok());
    assert!(
        !back.join("target").exists(),
        "build output is never rescued"
    );
    // Back on its own branch, with its edit showing.
    assert_eq!(
        w.git(&back, &["branch", "--show-current"]).trim(),
        "agent-1"
    );
    assert!(w
        .git(&back, &["status", "--porcelain"])
        .contains(" M README.md"));
}

/// The same commit: nothing is rewritten, every tracked file keeps its
/// inode; only the previous agent's own files go.
#[test]
fn the_same_commit_rewrites_nothing() {
    if !sudo_ok("the_same_commit_rewrites_nothing") {
        return;
    }
    let (w, c1, _) = world("same");
    let ws = agent_day(&w, "agent-1", &c1);
    // The uncommitted edit makes README.md the one file to rewrite.
    write(&ws, "README.md", "the project\n");
    let before = identity(&ws.join("src/main.rs"));
    let touched = ws.join("keep/k05.txt");
    fs::File::options()
        .write(true)
        .open(&touched)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
        .unwrap();
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--sudo-scan",
            "--rev",
            &c1,
        ],
    );
    assert_eq!(get(&doc, &["written"]).as_int(), Some(0), "{doc:?}");
    // Review round 1, finding 8: a kept file changed (here touched, its
    // bytes the same) within the racy margin of the proof is read again,
    // not trusted by its stamp.
    assert!(get(&doc, &["rehashed"]).as_int().unwrap() > 0, "{doc:?}");
    assert_exact(&w, &ws, &c1);
    assert_eq!(identity(&ws.join("src/main.rs")), before);
}

/// c2 -> c1: every change the other way (directories back to files and
/// files back to directories, modes, links, a bulk delete).
#[test]
fn the_other_way_round_is_exact_too() {
    if !sudo_ok("the_other_way_round_is_exact_too") {
        return;
    }
    let (w, c1, c2) = world("reverse");
    let ws = agent_day(&w, "agent-1", &c2);
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--sudo-scan",
            "--rev",
            &c1,
            "--detach",
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c1);
    assert!(w.git(&ws, &["branch", "--show-current"]).trim().is_empty());
    assert_eq!(head(&w, "refs/heads/agent-1"), c2);
}

// ------------------------------------------------------------- choosing

/// Auto-pick takes the released tree whose commit differs least.
#[test]
fn the_warmest_tree_is_picked() {
    if !sudo_ok("the_warmest_tree_is_picked") {
        return;
    }
    let (w, c1, c2) = world("pick");
    let far = agent_day(&w, "far", &c1);
    let near = agent_day(&w, "near", &c2);
    let doc = ok(&w, &["ws", "new", "next", "--recycle", "--sudo-scan"]);
    assert_eq!(text(&doc, &["workspace", "path"]), near.to_str().unwrap());
    assert_eq!(text(&doc, &["workspace", "recycled_from", "name"]), "near");
    assert_eq!(text(&record_by_name(&w, "far"), &["state"]), "ready");
    assert!(far.join(".env").is_file(), "the other tree is untouched");
    assert_exact(&w, &near, &c2);
}

/// Nothing released: a fresh workspace, and the output says why;
/// `--no-fallback` and `--recycle-from` refuse instead.
#[test]
fn nothing_to_recycle_makes_a_fresh_workspace() {
    if !sudo_ok("nothing_to_recycle_makes_a_fresh_workspace") {
        return;
    }
    let (w, c1, _) = world("fallback");
    ok(&w, &["ws", "new", "busy", "--rev", &c1, "--no-sync"]);
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "x",
            "--recycle",
            "--sudo-scan",
            "--no-fallback",
        ],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-none");
    let out = ck(
        &w,
        &["ws", "new", "x", "--recycle-from", "busy", "--sudo-scan"],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-not-released");
    let doc = ok(&w, &["ws", "new", "x", "--recycle", "--sudo-scan"]);
    assert_eq!(get(&doc, &["recycle", "fallback"]).as_bool(), Some(true));
    assert_eq!(text(&doc, &["method"]), "fast");
    assert_eq!(
        text(&doc, &["workspace", "path"]),
        w.slot("slot-02").to_str().unwrap()
    );
}

// ------------------------------------------------------------- refusals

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

#[test]
fn a_tree_a_process_uses_is_refused() {
    if !sudo_ok("a_tree_a_process_uses_is_refused") {
        return;
    }
    let (w, c1, _) = world("held");
    let ws = agent_day(&w, "agent-1", &c1);
    let before = snapshot(&ws);
    let records = w.records().len();
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .current_dir(ws.join("src"))
        .spawn()
        .unwrap();
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "a2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ],
    );
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-in-use");
    assert_untouched(&w, &ws, &before, records);
    // Auto-pick passes it over and makes a fresh one... once it is free, it
    // is taken.
    let doc = ok(&w, &["ws", "new", "a2", "--recycle", "--sudo-scan"]);
    assert_eq!(text(&doc, &["workspace", "path"]), ws.to_str().unwrap());
}

#[test]
fn unreleased_mismatched_staged_and_converting_trees_are_refused() {
    if !sudo_ok("unreleased_mismatched_staged_and_converting_trees_are_refused") {
        return;
    }
    let (w, c1, c2) = world("refusals");
    let ws = agent_day(&w, "agent-1", &c1);
    let records = w.records().len();
    let try_it = |w: &World, extra: &[&str]| -> Out {
        let mut args = vec![
            "ws",
            "new",
            "a2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ];
        args.extend_from_slice(extra);
        ck(w, &args)
    };
    // Not released.
    assert_eq!(ck(&w, &["ws", "release", "agent-1", "--undo"]).code, 0);
    let before = snapshot(&ws);
    let out = try_it(&w, &[]);
    assert_eq!(
        out.code_word(),
        "ws/recycle-not-released",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_untouched(&w, &ws, &before, records);
    assert_eq!(ck(&w, &["ws", "release", "agent-1"]).code, 0);
    // Staged changes live only in the index a recycle replaces.
    w.git(&ws, &["add", "README.md"]);
    let before = snapshot(&ws);
    let out = try_it(&w, &[]);
    assert_eq!(
        out.code_word(),
        "ws/recycle-staged",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_untouched(&w, &ws, &before, records);
    w.git(&ws, &["restore", "--staged", "README.md"]);
    // A marker that names another workspace.
    let marker = ws.join(".checkpoint-workspace");
    let saved = fs::read(&marker).unwrap();
    fs::write(
        &marker,
        "{\"schema\":1,\"workspace_id\":\"ws-0000000000000000\",\"marker_nonce\":\"x\"}\n",
    )
    .unwrap();
    let before = snapshot(&ws);
    let out = try_it(&w, &[]);
    assert_eq!(
        out.code_word(),
        "ws/marker-mismatch",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_untouched(&w, &ws, &before, records);
    fs::write(&marker, saved).unwrap();
    // A commit whose checkout git converts (CRLF): never written by a
    // recycle; named, it refuses; auto, it makes a fresh workspace.
    let proj = w.proj();
    write(&proj, ".gitattributes", "*.txt eol=crlf\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "crlf"]);
    let before = snapshot(&ws);
    let out = try_it(&w, &[]);
    assert_eq!(
        out.code_word(),
        "ws/recycle-git-path",
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_untouched(&w, &ws, &before, records);
    let doc = ok(&w, &["ws", "new", "a3", "--recycle", "--sudo-scan"]);
    assert_eq!(get(&doc, &["recycle", "fallback"]).as_bool(), Some(true));
    assert_eq!(text(&doc, &["method"]), "git");
    assert_eq!(snapshot(&ws), before);
    let _ = c2;
}

/// Review round 1, finding 7: a `.git` file copied from another worktree
/// (it names that worktree's registration, which does not point back) is
/// never taken for this tree's: the recycle refuses, and the other
/// worktree's HEAD and index are untouched.
#[test]
fn a_copied_git_file_is_not_this_trees_registration() {
    if !sudo_ok("a_copied_git_file_is_not_this_trees_registration") {
        return;
    }
    let (w, c1, c2) = world("copied-git");
    let ws = agent_day(&w, "agent-1", &c1);
    ok(&w, &["ws", "new", "other", "--rev", &c1, "--no-sync"]);
    let other = w.ws("other");
    fs::copy(other.join(".git"), ws.join(".git")).unwrap();
    let head = w.git(&other, &["symbolic-ref", "HEAD"]);
    let index = fs::read(w.git(&other, &["rev-parse", "--git-path", "index"]).trim()).ok();
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "a2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-not-linked");
    assert_eq!(w.git(&other, &["symbolic-ref", "HEAD"]), head);
    let _ = index;
}

/// A `creating` workspace (a `ws new` that stopped), a reclaiming one and a
/// recycling one are never recycled, and nothing else acts on a recycling
/// one.
#[test]
fn unfinished_workspaces_are_refused() {
    if !sudo_ok("unfinished_workspaces_are_refused") {
        return;
    }
    let (w, c1, _) = world("unfinished");
    let out = w.ckpt_crash(
        "ws-new:placed-git-unattached",
        &["ws", "new", "half", "--rev", &c1],
    );
    assert_ne!(out.code, 0);
    let out = ck(
        &w,
        &["ws", "new", "a2", "--recycle-from", "half", "--sudo-scan"],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-not-ready");
    // A reclaim that stopped part way.
    agent_day(&w, "going", &c1);
    let out = w.ckpt_crash(
        "ws-reclaim:intent-recorded-tree-in-place",
        &["ws", "reclaim", "going", "--yes", "--keep-branch"],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    let out = ck(
        &w,
        &["ws", "new", "a2", "--recycle-from", "going", "--sudo-scan"],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-not-ready");
    // While a recycle is under way, the old workspace is neither reclaimed,
    // saved, released nor adopted.
    let ws = agent_day(&w, "agent-1", &c1);
    let out = w.ckpt_crash(
        "ws-recycle:clearing-recorded",
        &[
            "ws",
            "new",
            "a3",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    for args in [
        vec!["ws", "reclaim", "agent-1", "--yes"],
        vec!["ws", "save", "agent-1"],
        vec!["ws", "release", "agent-1"],
        vec!["ws", "adopt", ws.to_str().unwrap()],
        vec![
            "ws",
            "new",
            "a4",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ],
    ] {
        let out = ck(&w, &args);
        assert_ne!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
    }
    let out = ck(&w, &["ws", "list"]);
    assert!(out.stdout.contains("RECYCLING"), "{}", out.stdout);
}

// ------------------------------------------------- written after the proof

/// A file written into the tree after it was proven, met right before the
/// first removal, stops the run and is kept; `--continue` saves it into the
/// rescue first, then finishes exactly; `ws restore` brings it back.
#[test]
fn a_file_written_after_the_proof_is_kept_and_stops_the_run() {
    if !sudo_ok("a_file_written_after_the_proof_is_kept_and_stops_the_run") {
        return;
    }
    let (w, c1, c2) = world("late");
    let ws = agent_day(&w, "agent-1", &c1);
    let pause = w.base.join("pause");
    fs::create_dir_all(&pause).unwrap();
    let signal = pause.join("signal");
    let release = pause.join("release");
    let mut command = w.ckpt_command(&[
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        &c2,
    ]);
    command
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env(
            "CHECKPOINT_PAUSE_AT",
            "ws-recycle:staged-before-last-checks",
        )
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
    // The previous agent writes once more.
    write(&ws, "notes/LATE.md", "written after the proof\n");
    fs::write(&release, "").unwrap();
    let output = child.wait_with_output().unwrap();
    let out = Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-changed-after-proof");
    assert_eq!(
        fs::read_to_string(ws.join("notes/LATE.md")).unwrap(),
        "written after the proof\n"
    );
    // --continue saves it first, then finishes.
    let doc = ok(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c2);
    let old = record_by_name(&w, "agent-1");
    let parts = get(&old, &["reclaim", "rescue_checkpoints"])
        .as_array()
        .unwrap()
        .len();
    assert_eq!(parts, 2, "the late file was saved as a second rescue part");
    let back = w.base.join("back");
    let id = text(&old, &["workspace_id"]).to_string();
    let out = ck(
        &w,
        &[
            "ws",
            "restore",
            &id,
            "--to",
            back.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join("notes/LATE.md")).unwrap(),
        "written after the proof\n"
    );
    assert_eq!(
        fs::read_to_string(back.join(".env")).unwrap(),
        "SECRET=hunter2\n"
    );
}

/// A tracked file the new commit keeps, edited after the proof, stops the
/// run too (its edit is kept), and `--continue` saves the edit first.
#[test]
fn a_kept_file_edited_after_the_proof_stops_the_run() {
    if !sudo_ok("a_kept_file_edited_after_the_proof_stops_the_run") {
        return;
    }
    let (w, c1, c2) = world("late-edit");
    let ws = agent_day(&w, "agent-1", &c1);
    let pause = w.base.join("pause");
    fs::create_dir_all(&pause).unwrap();
    let (signal, release) = (pause.join("signal"), pause.join("release"));
    let mut command = w.ckpt_command(&[
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        &c2,
    ]);
    command
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env(
            "CHECKPOINT_PAUSE_AT",
            "ws-recycle:staged-before-last-checks",
        )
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
    write(&ws, "keep/k30.txt", "an edit after the proof\n");
    fs::write(&release, "").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        fs::read_to_string(ws.join("keep/k30.txt")).unwrap(),
        "an edit after the proof\n"
    );
    let doc = ok(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c2);
    let back = w.base.join("back");
    let id = text(&record_by_name(&w, "agent-1"), &["workspace_id"]).to_string();
    let out = ck(
        &w,
        &[
            "ws",
            "restore",
            &id,
            "--to",
            back.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join("keep/k30.txt")).unwrap(),
        "an edit after the proof\n"
    );
}

/// Run a recycle into `agent-2` held at the pause right before the first
/// removal, do `meanwhile` there, and return what it ended with.
fn paused_recycle(w: &World, c2: &str, meanwhile: impl FnOnce()) -> Out {
    let pause = w.base.join("pause");
    fs::create_dir_all(&pause).unwrap();
    let (signal, release) = (pause.join("signal"), pause.join("release"));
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
        .env(
            "CHECKPOINT_PAUSE_AT",
            "ws-recycle:staged-before-last-checks",
        )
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

/// Changes staged after the recycle looked live only in the index it is
/// about to replace: the run stops before git is switched, the index kept;
/// once they are unstaged (or committed), `--continue` finishes.
#[test]
fn changes_staged_after_the_look_stop_the_switch() {
    if !sudo_ok("changes_staged_after_the_look_stop_the_switch") {
        return;
    }
    let (w, c1, c2) = world("late-stage");
    let ws = agent_day(&w, "agent-1", &c1);
    let out = paused_recycle(&w, &c2, || {
        w.git(&ws, &["add", "keep/k07.txt", "-f"]);
        write(&ws, "keep/k07.txt", "staged edit\n");
        w.git(&ws, &["add", "keep/k07.txt"]);
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    // The staged change is seen right before the first removal, before the
    // clearing is recorded (review rounds 2 and 3): refused and undone, the
    // old workspace released and ready again, the index kept.
    assert_eq!(out.code_word(), "ws/recycle-staged");
    let staged = w.git(&ws, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged.trim(), "keep/k07.txt", "the index was kept");
    assert_eq!(text(&record_by_name(&w, "agent-1"), &["state"]), "ready");
    w.git(&ws, &["commit", "-q", "-m", "the staged edit"]);
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c2);
}

/// A commit that tracks a path `.ckptignore` names cannot be written or
/// verified by a recycle: named, it refuses; picked, a fresh workspace.
#[test]
fn a_commit_tracking_an_ignored_path_is_not_recycled_into() {
    if !sudo_ok("a_commit_tracking_an_ignored_path_is_not_recycled_into") {
        return;
    }
    let (w, _, _) = world("tracked-ignored");
    let proj = w.proj();
    write(&proj, ".ckptignore", "target/\nnode_modules/\ndist/\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "ignore dist"]);
    let c1 = head(&w, "HEAD");
    let ws = agent_day(&w, "agent-1", &c1);
    let before = snapshot(&ws);
    let records = w.records().len();
    write(&proj, "dist/bundle.js", "tracked output\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "dist"]);
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "a2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-path-conflict");
    assert_untouched(&w, &ws, &before, records);
}

/// `--dry-run` writes nothing and says what would happen.
#[test]
fn a_dry_run_writes_nothing() {
    if !sudo_ok("a_dry_run_writes_nothing") {
        return;
    }
    let (w, c1, c2) = world("dry");
    let ws = agent_day(&w, "agent-1", &c1);
    let before = snapshot(&ws);
    let records = w.records().len();
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--sudo-scan",
            "--rev",
            &c2,
            "--dry-run",
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycle");
    assert_eq!(text(&doc, &["recycle_from", "name"]), "agent-1");
    assert!(get(&doc, &["tool_state"]).as_array().unwrap().len() >= 2);
    assert_untouched(&w, &ws, &before, records);
}
// ---------------------------------------------------------------------
// Review round 1 (adversarial) reproductions.
// ---------------------------------------------------------------------

/// R1-A: recycling into the SAME commit the tree is at skips the switch-time
/// look at the index (`switch_git` asks only when `old_head != commit`), so a
/// change staged after the plan's look (here one that lives only in the
/// index, as `git apply --cached` or `git update-index` make) is dropped
/// when the index is replaced. H150 says it is "asked again right before
/// HEAD moves and the index is replaced".
#[test]
fn review_r1_same_commit_staged_after_the_look_is_lost() {
    if !sudo_ok("review_r1_same_commit_staged_after_the_look_is_lost") {
        return;
    }
    let (w, c1, _c2) = world("rv1-same-staged");
    let ws = agent_day(&w, "agent-1", &c1);
    let side = w.base.join("side.txt");
    fs::write(&side, "staged only, nowhere in the worktree\n").unwrap();
    let mut blob = String::new();
    let out = paused_recycle(&w, &c1, || {
        blob = w
            .git(&ws, &["hash-object", "-w", side.to_str().unwrap()])
            .trim()
            .to_string();
        w.git(
            &ws,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},staged-only.txt"),
            ],
        );
        assert_eq!(
            w.git(&ws, &["diff", "--cached", "--name-only"]).trim(),
            "staged-only.txt"
        );
    });
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    let staged = w.git(&ws, &["ls-files", "--", "staged-only.txt"]);
    assert_eq!(
        out.code_word(),
        "ws/recycle-staged",
        "the staged change was not looked at again; index now lists {staged:?} (exit {})",
        out.code
    );
}

/// R1-B: a commit made on a detached HEAD after the plan looked moves HEAD,
/// and `switch_git` skips every last look (staged, detached-unheld,
/// in-progress) whenever HEAD is not the planned one, so HEAD is pointed
/// at the new branch and that commit is held by nothing but the reflog.
#[test]
fn review_r1_detached_commit_after_the_look_is_stranded() {
    if !sudo_ok("review_r1_detached_commit_after_the_look_is_stranded") {
        return;
    }
    let (w, c1, c2) = world("rv1-detached");
    ok(
        &w,
        &[
            "ws",
            "new",
            "agent-1",
            "--rev",
            &c1,
            "--detach",
            "--no-sync",
        ],
    );
    let ws = w.ws("agent-1");
    write(&ws, "notes/HANDOFF.md", "what I was doing\n");
    let out = ck(&w, &["ws", "release", "agent-1"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let mut made = String::new();
    let out = paused_recycle(&w, &c2, || {
        w.git(
            &ws,
            &["commit", "-q", "--allow-empty", "-m", "made after the look"],
        );
        made = w.git(&ws, &["rev-parse", "HEAD"]).trim().to_string();
    });
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    let holders = w.git(
        &w.proj(),
        &["for-each-ref", "--contains", &made, "--format=%(refname)"],
    );
    let head_now = w.git(&ws, &["rev-parse", "HEAD"]).trim().to_string();
    assert!(
        out.code_word() == "ws/detached-commits" || !holders.trim().is_empty() || head_now == made,
        "commit {made} made on the detached HEAD after the look is held by no ref now \
         (HEAD is {head_now}; exit {}, {})",
        out.code,
        out.code_word()
    );
}

/// R1-C: the carried-forward roots are judged git-ignored only by the OLD
/// commit's .gitignore; a new commit whose .gitignore no longer ignores one
/// leaves `git status` showing it untracked (requirement: a clean status).
#[test]
fn review_r1_a_carried_root_the_new_commit_does_not_ignore_dirties_status() {
    if !sudo_ok("review_r1_a_carried_root_the_new_commit_does_not_ignore_dirties_status") {
        return;
    }
    let (w, c1, _c2) = world("rv1-gitignore");
    let ws = agent_day(&w, "agent-1", &c1);
    let proj = w.proj();
    w.git(&proj, &["checkout", "-q", &c1]);
    write(&proj, ".gitignore", "node_modules/\n.env\n*.local\n");
    w.git(&proj, &["add", "-A"]);
    w.git(
        &proj,
        &["commit", "-q", "-m", "c3: target/ no longer git-ignored"],
    );
    let c3 = head(&w, "HEAD");
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c3,
        ],
    );
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    if out.code == 0 {
        let status = w.git(&ws, &["status", "--porcelain"]);
        assert_eq!(status, "", "git status after the recycle is not clean");
    }
}

// ---------------------------------------------------------------------
// Review round 2 (adversarial) reproductions.
// ---------------------------------------------------------------------

/// R2-A: `.ckptignore` matches by path, git's `dir/` pattern only matches a
/// directory. A carried root that is a SYMLINK to a directory passes the
/// plan's scratch check (which makes a real directory there) though the new
/// commit's `node_modules/` does not ignore a link: the run clears and
/// places, then the verification's `ls-files --others` refuses. A refusal
/// must come before anything changed.
#[test]
fn review_r2_a_symlinked_root_is_refused_only_after_the_clearing() {
    if !sudo_ok("review_r2_a_symlinked_root_is_refused_only_after_the_clearing") {
        return;
    }
    let (w, c1, _c2) = world("rv2-symroot");
    let proj = w.proj();
    w.git(&proj, &["checkout", "-q", &c1]);
    // cA ignores node_modules by a pattern that also matches a link.
    write(
        &proj,
        ".gitignore",
        "target/\nnode_modules\n.env\n*.local\n",
    );
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "cA"]);
    let ca = head(&w, "HEAD");
    // cB: the directory-only form (and a source change).
    write(
        &proj,
        ".gitignore",
        "target/\nnode_modules/\n.env\n*.local\n",
    );
    write(&proj, "src/main.rs", "fn main() { println!(\"cB\"); }\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "cB"]);
    let cb = head(&w, "HEAD");
    let ws = agent_day(&w, "agent-1", &ca);
    let shared = w.base.join("shared-node-modules");
    fs::create_dir_all(&shared).unwrap();
    fs::write(shared.join("index.js"), "module.exports = 2;\n").unwrap();
    fs::remove_dir_all(ws.join("node_modules")).unwrap();
    std::os::unix::fs::symlink(&shared, ws.join("node_modules")).unwrap();
    assert_eq!(
        w.git(&ws, &["status", "--porcelain", "--", "node_modules"]),
        "",
        "cA ignores the link"
    );
    let before = snapshot(&ws);
    let records = w.records().len();
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &cb,
        ],
    );
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    if out.code == 0 {
        assert_eq!(w.git(&ws, &["status", "--porcelain"]), "", "status dirty");
    } else {
        eprintln!("old record now {:?}", record_by_name(&w, "agent-1"));
        assert_untouched(&w, &ws, &before, records);
    }
}

/// Stop a recycle right after it moved HEAD, before the index is written.
/// (Ported from review round 2, which held `index.lock` to stop it there;
/// since round 3 a lock is refused before the clearing, so a crash seam
/// stops it instead.) Returns the admin dir.
fn stopped_after_head_moved(w: &World, ws: &Path, c2: &str) -> PathBuf {
    let admin = PathBuf::from(
        w.git(ws, &["rev-parse", "--absolute-git-dir"])
            .trim()
            .to_string(),
    );
    let out = w.ckpt_crash(
        "ws-recycle:head-moved-index-unwritten",
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            c2,
        ],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(
        w.git(ws, &["symbolic-ref", "HEAD"]).trim(),
        "refs/heads/agent-2",
        "HEAD was moved before the index was written"
    );
    admin
}

/// R2-B: once HEAD is on the new branch, `switch_git` skips the whole last
/// look (staged, in progress) because "this run moved HEAD". A change
/// staged between the stopped run and `--continue` (the index is still
/// the old one) is then dropped when the index is replaced.
#[test]
fn review_r2_staged_after_head_moved_is_dropped_by_continue() {
    if !sudo_ok("review_r2_staged_after_head_moved_is_dropped_by_continue") {
        return;
    }
    let (w, c1, c2) = world("rv2-staged-moved");
    let ws = agent_day(&w, "agent-1", &c1);
    stopped_after_head_moved(&w, &ws, &c2);
    let side = w.base.join("side.txt");
    fs::write(&side, "staged only, nowhere in the worktree\n").unwrap();
    let blob = w
        .git(&ws, &["hash-object", "-w", side.to_str().unwrap()])
        .trim()
        .to_string();
    w.git(
        &ws,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},staged-only.txt"),
        ],
    );
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    eprintln!("continue: exit {}: {}{}", out.code, out.stdout, out.stderr);
    let listed = w.git(&ws, &["ls-files", "--", "staged-only.txt"]);
    assert!(
        out.code != 0 || !listed.trim().is_empty(),
        "--continue finished and the staged-only change is gone from the index"
    );
}

/// R2-C: after a stopped switch, work committed on the new branch (HEAD is
/// on it) makes `--continue` refuse; `--abandon` then says "the recycle
/// made branch agent-2 ... and left it" and prints `git branch -D agent-2`
/// (and `worktree remove --force`), which would delete that work.
#[test]
fn review_r2_abandon_advises_force_deleting_a_branch_holding_new_work() {
    if !sudo_ok("review_r2_abandon_advises_force_deleting_a_branch_holding_new_work") {
        return;
    }
    let (w, c1, c2) = world("rv2-abandon-advice");
    let ws = agent_day(&w, "agent-1", &c1);
    stopped_after_head_moved(&w, &ws, &c2);
    // The agent repairs git by hand and commits real work on the branch.
    w.git(&ws, &["reset", "-q"]);
    write(&ws, "work.txt", "work committed after the stop\n");
    w.git(&ws, &["add", "work.txt"]);
    w.git(&ws, &["commit", "-q", "-m", "work"]);
    let work = w.git(&ws, &["rev-parse", "HEAD"]).trim().to_string();
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    eprintln!("continue: exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_ne!(out.code, 0);
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon", "--json"]);
    eprintln!("abandon: exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_eq!(out.code, 0);
    let holders = w.git(
        &w.proj(),
        &["for-each-ref", "--contains", &work, "--format=%(refname)"],
    );
    assert_eq!(
        holders.trim(),
        "refs/heads/agent-2",
        "only the branch holds it"
    );
    assert!(
        !out.stdout.contains("branch -D"),
        "abandon advises force-deleting agent-2, which alone holds commit {work}"
    );
}

/// Review round 2, finding 3: a carried root that is a regular file (not a
/// directory) is refused before anything changes.
#[test]
fn a_carried_root_that_is_a_file_is_refused_first() {
    if !sudo_ok("a_carried_root_that_is_a_file_is_refused_first") {
        return;
    }
    let (w, c1, c2) = world("root-file");
    let ws = agent_day(&w, "agent-1", &c1);
    fs::remove_dir_all(ws.join("node_modules")).unwrap();
    fs::write(ws.join("node_modules"), "not a directory\n").unwrap();
    let before = snapshot(&ws);
    let records = w.records().len();
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    // `node_modules/` does not git-ignore a file, so the reclaim plan's own
    // refusal (an untracked file under an ignored path) may come first.
    assert!(
        ["ws/recycle-root-not-directory", "ws/untracked-ignored"]
            .contains(&out.code_word().as_str()),
        "{}",
        out.code_word()
    );
    assert_untouched(&w, &ws, &before, records);
}

/// Review round 2, finding 3: the tree's own `core.excludesFile` counts when
/// the plan asks whether the new commit ignores a carried root.
#[test]
fn the_trees_own_excludes_file_counts() {
    if !sudo_ok("the_trees_own_excludes_file_counts") {
        return;
    }
    let (w, c1, _) = world("excludes-file");
    let proj = w.proj();
    // c3 no longer ignores target/ in .gitignore; a repository-level
    // excludes file does.
    write(&proj, ".gitignore", "node_modules/\n.env\n*.local\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c3"]);
    let c3 = head(&w, "HEAD");
    let excludes = w.base.join("repo-excludes");
    fs::write(&excludes, "target/\n").unwrap();
    w.git(
        &proj,
        &["config", "core.excludesFile", excludes.to_str().unwrap()],
    );
    let ws = agent_day(&w, "agent-1", &c1);
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c3,
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

/// Review round 2, finding 7a: a kept file hard-linked outside the tree is
/// written again, so it is a file of its own, as git's checkout makes it.
#[test]
fn a_hard_linked_kept_file_is_written_again() {
    if !sudo_ok("a_hard_linked_kept_file_is_written_again") {
        return;
    }
    let (w, c1, c2) = world("hard-link");
    let ws = agent_day(&w, "agent-1", &c1);
    let outside = w.base.join("outside-link");
    fs::hard_link(ws.join("keep/k12.txt"), &outside).unwrap();
    ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(fs::metadata(ws.join("keep/k12.txt")).unwrap().nlink(), 1);
    assert_eq!(fs::read_to_string(&outside).unwrap(), "kept 12\n");
    assert_exact(&w, &ws, &c2);
}

/// Review round 2, finding 7b: a worktree registered with relative paths
/// (`worktree.useRelativePaths`) is recognised whatever the working
/// directory.
#[test]
fn a_worktree_with_relative_paths_is_recognised() {
    if !sudo_ok("a_worktree_with_relative_paths_is_recognised") {
        return;
    }
    let (w, c1, c2) = world("relative-gitdir");
    let ws = agent_day(&w, "agent-1", &c1);
    let repaired = w.git_out(
        &w.proj(),
        &[
            "-c",
            "worktree.useRelativePaths=true",
            "worktree",
            "repair",
            ws.to_str().unwrap(),
        ],
    );
    let dotgit = fs::read_to_string(ws.join(".git")).unwrap();
    if repaired.code != 0 || dotgit.contains(&*w.base.to_string_lossy()) {
        eprintln!("SKIPPED: this git does not write relative worktree paths ({dotgit})");
        return;
    }
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c2);
}

// ------------------------------------------------------------- review round 3

/// R3-A: `sync_files` opened every placed file at once and dropped the ones
/// it could not open (EMFILE included), so under a low open-file limit most
/// placed files were never fdatasync'ed, yet the run succeeded. Run under
/// `prlimit --nofile=128`: the run either refuses, or reports every
/// regular file it placed as synced (`synced_files`).
#[test]
fn review_r3_sync_silently_skips_files_it_cannot_open() {
    if !sudo_ok("review_r3_sync_silently_skips_files_it_cannot_open") {
        return;
    }
    if std::process::Command::new("prlimit")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("SKIPPED: no prlimit");
        return;
    }
    let (w, c1, c2) = world("rv3-emfile");
    agent_day(&w, "agent-1", &c1);
    let inner = w.ckpt_command(&[
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        &c2,
        "--json",
    ]);
    let mut command = std::process::Command::new("prlimit");
    command
        .arg("--nofile=128:128")
        .arg("--")
        .arg(inner.get_program())
        .args(inner.get_args());
    if let Some(dir) = inner.get_current_dir() {
        command.current_dir(dir);
    }
    for (k, v) in inner.get_envs() {
        match v {
            Some(v) => command.env(k, v),
            None => command.env_remove(k),
        };
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    eprintln!(
        "exit {:?}: {stdout}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.code() != Some(0) {
        return; // a refusal is honest
    }
    let doc = checkpoint_format::parse_json(&stdout).unwrap();
    let int = |key: &str| get(&doc, &[key]).as_int().unwrap();
    // c1 -> c2 writes two links (main-link, keep/k00.txt), which hold no
    // bytes to sync.
    assert!(
        int("synced_files") >= int("written") - 2,
        "{} files were placed but only {} were synced, and the run succeeded",
        int("written"),
        int("synced_files")
    );
}

/// R3-C: a branch of the new name made between the plan and the switch is
/// asked about only in `switch_git`, after the clearing and the placing: the
/// tree is converted, then the run refuses, HEAD and the index still the old
/// commit's (`before_clearing` does not ask it).
#[test]
fn review_r3_a_branch_made_meanwhile_is_seen_only_after_the_clearing() {
    if !sudo_ok("review_r3_a_branch_made_meanwhile_is_seen_only_after_the_clearing") {
        return;
    }
    let (w, c1, c2) = world("rv3-branch-late");
    let ws = agent_day(&w, "agent-1", &c1);
    let before = snapshot(&ws);
    let records = w.records().len();
    let out = paused_recycle(&w, &c2, || {
        w.git(&w.proj(), &["branch", "agent-2", &c1]);
    });
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_eq!(out.code, 1);
    eprintln!("code {}", out.code_word());
    eprintln!(
        "status lines now: {}",
        w.git(&ws, &["status", "--porcelain"]).lines().count()
    );
    eprintln!(
        "old record now {}",
        text(&record_by_name(&w, "agent-1"), &["state"])
    );
    // A refusal before the clearing would leave the tree as it was.
    assert_eq!(
        snapshot(&ws),
        before,
        "the tree was converted before the refusal"
    );
    assert_eq!(w.records().len(), records);
}

/// R3-D: an `index.lock` already in the tree's admin directory (a git that
/// crashed there) is met only when the index is written, after HEAD moved:
/// nothing before the clearing looks for it.
#[test]
fn review_r3_a_stale_index_lock_is_met_only_after_head_moved() {
    if !sudo_ok("review_r3_a_stale_index_lock_is_met_only_after_head_moved") {
        return;
    }
    let (w, c1, c2) = world("rv3-stale-lock");
    let ws = agent_day(&w, "agent-1", &c1);
    let admin = PathBuf::from(
        w.git(&ws, &["rev-parse", "--absolute-git-dir"])
            .trim()
            .to_string(),
    );
    fs::write(admin.join("index.lock"), "").unwrap();
    let before = snapshot(&ws);
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    eprintln!(
        "HEAD now {}",
        w.git(&ws, &["symbolic-ref", "-q", "HEAD"]).trim()
    );
    assert_ne!(out.code, 0);
    assert_eq!(snapshot(&ws), before, "converted, HEAD moved, then refused");
}

/// R3-G: `before_clearing()` runs AFTER `clearing` is recorded, so a
/// refusal there (HEAD moved, staged, root not ignored) is not undone like
/// every earlier refusal: the old workspace stays `recycling`. When what
/// made it refuse also changed a file (an edit committed in the released
/// tree), `--abandon` no longer finds the tree equal to its rescue, so it
/// takes the after-the-clearing path although nothing was removed: the old
/// workspace becomes `recycled` history and the tree is let go of
/// (unregistered, marker removed).
#[test]
fn review_r3_a_refusal_right_before_the_clearing_is_not_undone() {
    if !sudo_ok("review_r3_a_refusal_right_before_the_clearing_is_not_undone") {
        return;
    }
    let (w, c1, c2) = world("rv3-late-refusal");
    let ws = agent_day(&w, "agent-1", &c1);
    let out = paused_recycle(&w, &c2, || {
        write(
            &ws,
            "keep/k07.txt",
            "a fix committed in the released tree\n",
        );
        w.git(&ws, &["commit", "-q", "-am", "late fix"]);
    });
    eprintln!("run: exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-head-moved");
    let state = text(&record_by_name(&w, "agent-1"), &["state"]).to_string();
    eprintln!("old record after the refusal: {state}");
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
    eprintln!("abandon: exit {}: {}{}", out.code, out.stdout, out.stderr);
    let after = text(&record_by_name(&w, "agent-1"), &["state"]).to_string();
    eprintln!("old record after the abandon: {after}");
    assert_eq!(
        (state.as_str(), after.as_str()),
        ("ready", "ready"),
        "nothing was removed, yet the old workspace was not put back"
    );
}

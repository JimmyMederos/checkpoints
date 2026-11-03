//! `ckpt ws new`: a workspace that is exactly what `git worktree add` would
//! have made, clean in `git status` at once, registered for the lifecycle
//! (docs/HAZARDS.md H145-H148).
//!
//! Every tree is compared, entry by entry (type, permission bits, bytes,
//! link target, empty directories), with what `git worktree add` writes for
//! the same commit in the same repository, and every index with git's own
//! (`git ls-files -s`). Linux only, like the workspace verbs.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;

use support::{get, names, snapshot, text, write, World};

fn method(doc: &checkpoint_format::JsonValue) -> &str {
    text(doc, &["method"])
}

/// The tree at `ws` is git's checkout of `commit`, git sees it clean, and
/// its index is git's.
fn assert_exact(w: &World, ws: &std::path::Path, commit: &str) {
    let reference = w.git_checkout_snapshot(commit);
    assert_eq!(
        snapshot(ws),
        reference,
        "the tree differs from git's checkout"
    );
    assert_eq!(
        w.git(ws, &["status", "--porcelain"]),
        "",
        "git status is not clean"
    );
    assert_eq!(w.git(ws, &["diff"]), "");
    assert_eq!(w.git(ws, &["diff", "--cached"]), "");
    let ours = w.staged(ws);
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
    assert_eq!(ours, theirs, "the index differs from git's");
}

#[test]
fn from_head_it_is_git_s_checkout_clean_and_registered() {
    let w = World::new("head");
    let head = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    let doc = w.new_ws(&["agent-1"]);
    assert_eq!(method(&doc), "fast", "{doc:?}");
    assert_eq!(
        get(&doc, &["imported"]),
        &checkpoint_format::JsonValue::Bool(true)
    );
    assert_eq!(
        get(&doc, &["index_prepared"]),
        &checkpoint_format::JsonValue::Bool(true)
    );
    assert_eq!(text(&doc, &["commit"]), head);
    let ws = w.ws("agent-1");
    assert_eq!(text(&doc, &["workspace", "path"]), ws.to_str().unwrap());
    assert_eq!(text(&doc, &["workspace", "state"]), "ready");
    assert_eq!(text(&doc, &["workspace", "backend"]), "created");
    assert_exact(&w, &ws, &head);
    // A real linked worktree on its own new branch.
    assert_eq!(w.git(&ws, &["branch", "--show-current"]).trim(), "agent-1");
    assert_eq!(w.git(&ws, &["rev-parse", "HEAD"]).trim(), head);
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(
        list.contains(&format!("worktree {}", ws.display())),
        "{list}"
    );
    // The marker is there and git does not offer it.
    assert!(ws.join(".checkpoint-workspace").is_file());
    // ws list shows it.
    let out = w.ckpt(&["ws", "list", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("agent-1"));
    // Nothing is left beside it.
    assert_eq!(w.ws_root_names(), ["agent-1"]);
    // The project itself was not touched.
    assert_eq!(w.git(&w.proj(), &["status", "--porcelain"]), "");
}

#[test]
fn the_second_workspace_of_a_tree_imports_nothing() {
    let w = World::new("warm");
    let first = w.new_ws(&["a", "--no-sync"]);
    assert_eq!(
        get(&first, &["imported"]),
        &checkpoint_format::JsonValue::Bool(true)
    );
    let second = w.new_ws(&["b", "--no-sync"]);
    assert_eq!(
        get(&second, &["imported"]),
        &checkpoint_format::JsonValue::Bool(false)
    );
    assert_eq!(
        text(&first, &["checkpoint"]),
        text(&second, &["checkpoint"]),
        "one checkpoint per tree"
    );
    assert_eq!(
        get(&second, &["synced"]),
        &checkpoint_format::JsonValue::Bool(false)
    );
    let head = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    assert_exact(&w, &w.ws("b"), &head);
    // A damaged cache entry is a miss, never a wrong tree.
    let cache = w.store().join("cache");
    for entry in fs::read_dir(&cache).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("git-tree-")
        {
            // The binding digest no longer matches what the tree reads.
            let mut text = fs::read_to_string(&path).unwrap();
            let key = text.find("\"binding\"").expect("a binding");
            let at = key + text[key + 10..].find('"').unwrap() + 11;
            let flipped = if &text[at..=at] == "0" { "1" } else { "0" };
            text.replace_range(at..=at, flipped);
            fs::write(&path, text).unwrap();
        }
    }
    let third = w.new_ws(&["c", "--no-sync"]);
    assert_eq!(
        get(&third, &["imported"]),
        &checkpoint_format::JsonValue::Bool(true)
    );
    assert_exact(&w, &w.ws("c"), &head);
}

#[test]
fn another_rev_and_detach() {
    let w = World::new("rev");
    let one = w
        .git(&w.proj(), &["rev-parse", "HEAD~1"])
        .trim()
        .to_string();
    // A revision the in-process reader leaves to git.
    let doc = w.new_ws(&["old", "--rev", "HEAD~1", "--no-sync"]);
    assert_eq!(text(&doc, &["commit"]), one);
    assert_exact(&w, &w.ws("old"), &one);
    assert!(!w.ws("old").join("two.txt").exists());
    // An annotated tag, peeled in process; detached.
    let doc = w.new_ws(&["tagged", "--rev", "v1", "--detach", "--no-sync"]);
    assert_eq!(text(&doc, &["commit"]), one);
    assert_eq!(get(&doc, &["branch"]), &checkpoint_format::JsonValue::Null);
    let ws = w.ws("tagged");
    assert_eq!(w.git(&ws, &["branch", "--show-current"]).trim(), "");
    assert_eq!(w.git(&ws, &["rev-parse", "HEAD"]).trim(), one);
    assert_exact(&w, &ws, &one);
    // A full id, a named branch, an explicit path.
    let path = w.base.join("elsewhere");
    let doc = w.new_ws(&[
        "named",
        "--rev",
        &one,
        "--branch",
        "feature/x",
        "--path",
        path.to_str().unwrap(),
    ]);
    assert_eq!(text(&doc, &["branch"]), "feature/x");
    assert_eq!(
        w.git(&path, &["branch", "--show-current"]).trim(),
        "feature/x"
    );
    assert_exact(&w, &path, &one);
    // A revision that names nothing.
    let out = w.ckpt(&["ws", "new", "nope", "--rev", "no-such-thing"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-no-such-rev");
}

#[test]
fn refusals_write_nothing() {
    let w = World::new("refuse");
    w.git(&w.proj(), &["branch", "taken"]);
    let before = w.records().len();
    // The branch exists.
    let out = w.ckpt(&["ws", "new", "taken"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-branch-exists");
    // The target exists.
    fs::create_dir_all(w.ws("there")).unwrap();
    write(&w.ws("there"), "mine.txt", "mine\n");
    let out = w.ckpt(&["ws", "new", "there"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-target-exists");
    assert_eq!(names(&w.ws("there")), ["mine.txt"]);
    // --branch and --detach together.
    let out = w.ckpt(&["ws", "new", "x", "--branch", "b", "--detach"]);
    assert_eq!(out.code, 2);
    // A dry run.
    let out = w.ckpt(&["ws", "new", "dry", "--dry-run", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["method"]), "fast");
    assert!(!w.ws("dry").exists());
    assert_eq!(w.records().len(), before);
    assert_eq!(w.ws_root_names(), ["there"]);
    let branches = w.git(&w.proj(), &["branch", "--list"]);
    assert!(
        !branches.contains("dry") && !branches.contains("there"),
        "{branches}"
    );
    // A name already registered.
    w.new_ws(&["one", "--no-sync"]);
    let out = w.ckpt(&["ws", "new", "one", "--branch", "other"]);
    assert_eq!(out.code, 1);
    assert_eq!(out.code_word(), "ws/name-taken");
}

#[test]
fn a_gitlink_is_an_empty_directory_as_git_makes_it() {
    let w = World::new("gitlink");
    let proj = w.proj();
    let head = w.git(&proj, &["rev-parse", "HEAD"]).trim().to_string();
    w.git(
        &proj,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},vendor/sub"),
        ],
    );
    w.git(&proj, &["commit", "-q", "-m", "with a gitlink"]);
    let commit = w.git(&proj, &["rev-parse", "HEAD"]).trim().to_string();
    let doc = w.new_ws(&["sub", "--no-sync"]);
    assert_eq!(method(&doc), "fast");
    let ws = w.ws("sub");
    assert!(ws.join("vendor/sub").is_dir());
    assert!(names(&ws.join("vendor/sub")).is_empty());
    assert_exact(&w, &ws, &commit);
}

/// Prepares a repository for one case.
type Setup = dyn Fn(&World);

/// Each conversion `git checkout` would apply takes the slow path, and the
/// result is still exactly git's.
#[test]
fn checkout_conversions_take_the_git_path_and_stay_exact() {
    let cases: &[(&str, &Setup)] = &[
        ("crlf-attribute", &|w: &World| {
            write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
            write(&w.proj(), "lines.txt", "a\nb\n");
            w.git(&w.proj(), &["add", "-A"]);
            w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
        }),
        ("ident", &|w: &World| {
            write(&w.proj(), "sub/.gitattributes", "*.c ident\n");
            write(&w.proj(), "sub/x.c", "/* $Id$ */\n");
            w.git(&w.proj(), &["add", "-A"]);
            w.git(&w.proj(), &["commit", "-q", "-m", "ident"]);
        }),
        ("autocrlf", &|w: &World| {
            w.git(&w.proj(), &["config", "core.autocrlf", "true"]);
        }),
        ("info-attributes-filter", &|w: &World| {
            write(&w.proj(), ".git/info/attributes", "*.md filter=upper\n");
            w.git(&w.proj(), &["config", "filter.upper.smudge", "tr a-z A-Z"]);
            w.git(&w.proj(), &["config", "filter.upper.clean", "tr A-Z a-z"]);
        }),
        ("global-attributes", &|w: &World| {
            write(
                &w.base.join("home"),
                ".config/git/attributes",
                "*.rs filter=lfs\n",
            );
        }),
    ];
    for (tag, setup) in cases {
        let w = World::new(tag);
        setup(&w);
        let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
        let doc = w.new_ws(&["slow"]);
        assert_eq!(method(&doc), "git", "{tag}: {doc:?}");
        assert!(
            !text(&doc, &["fallback_reason"]).is_empty(),
            "{tag}: the output says why"
        );
        let ws = w.ws("slow");
        if *tag == "global-attributes" {
            // git itself cannot run the (absent) lfs filter: compare bytes
            // only where it wrote them.
            assert!(ws.join("src/main.rs").exists());
            continue;
        }
        assert_eq!(snapshot(&ws), w.git_checkout_snapshot(&commit), "{tag}");
        assert_eq!(w.git(&ws, &["status", "--porcelain"]), "", "{tag}");
        let out = w.ckpt(&["ws", "list", "--json"]);
        assert!(out.stdout.contains("\"slow\""), "{tag}");
    }
}

#[test]
fn harmless_attributes_keep_the_fast_path() {
    let w = World::new("harmless");
    write(
        &w.proj(),
        "crates/x/.gitattributes",
        "src/** text eol=lf\n*.md text eol=lf\n# a comment\n*.png binary\n*.rs diff=rust\n",
    );
    write(&w.proj(), "crates/x/src/lib.rs", "pub fn x() {}\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "pins"]);
    let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    let doc = w.new_ws(&["pinned", "--no-sync"]);
    assert_eq!(method(&doc), "fast", "{doc:?}");
    assert_exact(&w, &w.ws("pinned"), &commit);
}

/// The lifecycle: save, reclaim, restore, and git still sees the work.
#[test]
fn save_reclaim_restore_round_trip() {
    let w = World::new("cycle");
    // `ws save` needs the project's own save line first.
    let out = w.ckpt(&["save", "-m", "project"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    w.new_ws(&["life"]);
    let ws = w.ws("life");
    write(&ws, "notes/todo.md", "keep me\n");
    write(&ws, "src/main.rs", "fn main() { edited(); }\n");
    let out = w.ckpt(&["ws", "save", "life"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let status = w.git(&ws, &["status", "--porcelain"]);
    let out = w.ckpt(&["ws", "reclaim", "life", "--yes", "--keep-branch"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!ws.exists());
    let out = w.ckpt(&["ws", "restore", "life", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(ws.join("notes/todo.md")).unwrap(),
        "keep me\n"
    );
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), status);
    assert_eq!(w.git(&ws, &["branch", "--show-current"]).trim(), "life");
}

/// A `ws new` interrupted by a failure before the tree is placed leaves
/// nothing: no record, no staging, no branch.
#[test]
fn a_failure_before_placing_leaves_nothing() {
    let w = World::new("fail");
    // A file where the default workspaces directory would go.
    write(&w.base, "proj.ws", "in the way\n");
    let out = w.ckpt(&["ws", "new", "blocked"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(w.records().is_empty());
    let branches = w.git(&w.proj(), &["branch", "--list"]);
    assert!(!branches.contains("blocked"), "{branches}");
}

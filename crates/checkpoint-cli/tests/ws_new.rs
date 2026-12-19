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
    // It lives in the first neutral slot; its name is in the registry.
    assert_eq!(ws, w.slot("slot-01"));
    let out = w.ckpt(&["ws", "path", "agent-1"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.stdout.trim(), ws.to_str().unwrap());
    // Nothing is left beside it.
    assert_eq!(w.ws_root_names(), ["slot-01"]);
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
    let there = w.slot("slot-01");
    fs::create_dir_all(&there).unwrap();
    write(&there, "mine.txt", "mine\n");
    let out = w.ckpt(&["ws", "new", "there", "--path", there.to_str().unwrap()]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-target-exists");
    assert_eq!(names(&there), ["mine.txt"]);
    // --branch and --detach together.
    let out = w.ckpt(&["ws", "new", "x", "--branch", "b", "--detach"]);
    assert_eq!(out.code, 2);
    // A dry run.
    let out = w.ckpt(&["ws", "new", "dry", "--dry-run", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["method"]), "fast");
    assert!(!w.ws("dry").exists());
    assert_eq!(w.records().len(), before);
    assert_eq!(w.ws_root_names(), ["slot-01"]);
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

/// Atomic registration, plan refusals: a `gitdir:` conditional include in
/// effect (matched now or not: it can apply differently to the private and
/// the published registration), and refs kept in reftable (per-worktree
/// refs a private registration cannot hold), are refused before anything is
/// written, with their own code.
#[test]
fn repositories_ckpt_cannot_register_privately_are_refused_first() {
    let w = World::new("unregistrable");
    let elsewhere = w.base.join("elsewhere");
    fs::write(
        w.base.join("home/.gitconfig"),
        format!(
            "[includeIf \"gitdir:{}/\"]\n\tpath = /dev/null\n",
            elsewhere.display()
        ),
    )
    .unwrap();
    let out = w.ckpt(&["ws", "new", "a"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-conditional-config");
    fs::remove_file(w.base.join("home/.gitconfig")).unwrap();
    let migrated = w.git_out(&w.proj(), &["refs", "migrate", "--ref-format=reftable"]);
    if migrated.code != 0 {
        eprintln!("SKIPPED reftable: {}", migrated.stderr);
    } else {
        let out = w.ckpt(&["ws", "new", "b"]);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/new-ref-storage");
    }
    assert!(w.records().is_empty());
    assert!(w.ws_root_names().is_empty(), "{:?}", w.ws_root_names());
    assert!(!w.proj().join(".git/ckpt-staging").exists());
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

/// `core.autocrlf=true` (what Git for Windows ships) converts only the paths
/// whose attributes leave their line endings undecided. A project that pins
/// every path keeps the fast path; one path it does not pin, or no attributes
/// at all, is git's to write.
#[test]
fn autocrlf_true_is_judged_by_the_paths_attributes() {
    let cases: &[(&str, &str, &str)] = &[
        ("pinned", "* text=auto eol=lf\n*.png binary\n", "fast"),
        ("unset", "* -text\n", "fast"),
        ("crlf-input", "* crlf=input\n", "fast"),
        ("partly", "*.rs text=auto eol=lf\n", "git"),
        ("text-only", "* text=auto\n", "git"),
        ("none", "", "git"),
    ];
    for (tag, attributes, want) in cases {
        let w = World::new(&format!("autocrlf-{tag}"));
        let proj = w.proj();
        write(&proj, ".gitattributes", attributes);
        write(&proj, "notes.txt", "one\ntwo\n");
        w.git(&proj, &["add", "-A"]);
        w.git(&proj, &["commit", "-q", "-m", tag]);
        w.git(&proj, &["config", "core.autocrlf", "true"]);
        let commit = w.git(&proj, &["rev-parse", "HEAD"]).trim().to_string();
        let doc = w.new_ws(&["agent", "--no-sync"]);
        assert_eq!(method(&doc), *want, "{tag}: {doc:?}");
        let ws = w.ws("agent");
        assert_eq!(snapshot(&ws), w.git_checkout_snapshot(&commit), "{tag}");
        assert_eq!(w.git(&ws, &["status", "--porcelain"]), "", "{tag}");
        if *want == "git" {
            let why = text(&doc, &["fallback_reason"]);
            assert!(why.contains("core.autocrlf"), "{tag}: {why}");
        }
    }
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

// ---------------------------------------------------------------- review
// Regression tests for the adversarial review of df044d4e. Each failed
// there.

/// The bytes of `rel` in a tree `git worktree add -b <branch>` writes (the
/// branch, then the reference worktree, removed again).
fn git_branch_checkout(w: &World, branch: &str, rel: &str) -> Vec<u8> {
    let dir = w.base.join("reference-branch");
    w.git(
        &w.proj(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            dir.to_str().unwrap(),
            "HEAD",
        ],
    );
    let bytes = fs::read(dir.join(rel)).unwrap();
    w.git(
        &w.proj(),
        &["worktree", "remove", "--force", dir.to_str().unwrap()],
    );
    w.git(&w.proj(), &["branch", "-D", branch]);
    bytes
}

/// Finding 1: git before 2.42 does not name the global and system
/// attributes files in `git var -l`; a global `eol=crlf` must still be seen.
#[test]
fn a_global_attributes_file_counts_on_a_git_that_does_not_name_it() {
    let w = World::new("old-git");
    write(&w.proj(), "lines.txt", "a\nb\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "lines"]);
    write(
        &w.base.join("home"),
        ".config/git/attributes",
        "*.txt eol=crlf\n",
    );
    // A git whose `var -l` lacks the GIT_ATTR_* lines (as before 2.42).
    let bin = w.base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let real = String::from_utf8(
        std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let wrapper = bin.join("git");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \" $* \" in *\" var -l \"*) {real} \"$@\" | grep -v '^GIT_ATTR_' ;; \
             *) exec {real} \"$@\" ;; esac\n",
            real = real.trim()
        ),
    )
    .unwrap();
    fs::set_permissions(
        &wrapper,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = w.ckpt_env(&[("PATH", path)], &["ws", "new", "old", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(method(&doc), "git", "{doc:?}");
    assert_eq!(
        fs::read(w.ws("old").join("lines.txt")).unwrap(),
        b"a\r\nb\r\n"
    );
    let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    assert_eq!(snapshot(&w.ws("old")), w.git_checkout_snapshot(&commit));
}

/// Finding 2: `attr.tree` makes git read attributes from another tree.
#[test]
fn attr_tree_takes_the_git_path() {
    let w = World::new("attr-tree");
    let proj = w.proj();
    w.git(&proj, &["checkout", "-q", "-b", "attrs"]);
    write(&proj, ".gitattributes", "*.md eol=crlf\n");
    w.git(&proj, &["commit", "-q", "-am", "attrs"]);
    w.git(&proj, &["checkout", "-q", "main"]);
    w.git(&proj, &["config", "attr.tree", "attrs"]);
    let commit = w.git(&proj, &["rev-parse", "HEAD"]).trim().to_string();
    let doc = w.new_ws(&["w2", "--detach"]);
    assert_eq!(method(&doc), "git", "{doc:?}");
    assert_eq!(snapshot(&w.ws("w2")), w.git_checkout_snapshot(&commit));
}

/// Finding 3: configuration that applies only on the new branch.
#[test]
fn an_include_for_the_new_branch_only_takes_the_git_path() {
    let w = World::new("onbranch");
    write(
        &w.base.join("home"),
        "crlf.inc",
        "[core]\n\tautocrlf = true\n",
    );
    let inc = w.base.join("home/crlf.inc");
    let global = w.base.join("home/.gitconfig");
    fs::write(
        &global,
        format!(
            "[includeIf \"onbranch:agent-*\"]\n\tpath = {}\n",
            inc.display()
        ),
    )
    .unwrap();
    let doc = w.new_ws(&["agent-1"]);
    assert_eq!(method(&doc), "git", "{doc:?}");
    let ws = w.ws("agent-1");
    assert_eq!(
        fs::read(ws.join("README.md")).unwrap(),
        git_branch_checkout(&w, "agent-ref", "README.md")
    );
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

/// Finding 4: a cache entry rewritten to give one file another's content
/// (with its digest recomputed) is caught as each blob is written, and
/// nothing is placed; the next run imports afresh and is exact.
#[test]
fn a_poisoned_cache_entry_never_reaches_the_tree() {
    let w = World::new("poison");
    w.new_ws(&["first", "--no-sync"]);
    support::swap_cached_git_blobs(&w);
    let out = w.ckpt(&["ws", "new", "second", "--no-sync"]);
    assert_eq!(
        out.code, 1,
        "the poisoned entry was used: {}{}",
        out.stdout, out.stderr
    );
    assert_eq!(out.code_word(), "ws/new-content-mismatch");
    assert!(!w.ws("second").exists());
    assert_eq!(w.records().len(), 1);
    let doc = w.new_ws(&["second", "--no-sync"]);
    assert_eq!(
        get(&doc, &["imported"]),
        &checkpoint_format::JsonValue::Bool(true)
    );
    let head = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    assert_exact(&w, &w.ws("second"), &head);
}

#[test]
fn a_damaged_store_blob_never_reaches_a_fresh_workspace() {
    let w = World::new("damaged-blob");
    let address = support::commit_large_blob(&w);
    let seed = w.new_ws(&["first", "--no-sync"]);
    assert_eq!(method(&seed), "fast");
    support::damage_loose_blob(&w, &address);

    let out = w.ckpt(&["ws", "new", "second", "--no-sync"]);
    assert_eq!(out.code_word(), "cas/corrupt-object", "{}", out.stderr);
    assert!(!w.ws("second").exists());
    assert_eq!(w.records().len(), 1);
}

#[test]
fn a_fresh_workspace_skips_a_damaged_pack_for_a_healthy_copy() {
    for later_pack in [false, true] {
        let w = World::new("pack-fallback");
        let address = support::commit_large_blob(&w);
        w.new_ws(&["seed", "--no-sync"]);
        let expected = support::plant_damaged_pack(&w, &address, later_pack);

        let doc = w.new_ws(&["second", "--no-sync"]);
        assert_eq!(method(&doc), "fast");
        assert_eq!(
            get(&doc, &["imported"]),
            &checkpoint_format::JsonValue::Bool(false)
        );
        assert_eq!(
            fs::read(w.ws("second").join("large.bin")).unwrap(),
            expected
        );
    }
}

/// Finding 5: every branch `git worktree add -b` would refuse is refused
/// before anything is written, loose or packed.
#[test]
fn branches_git_would_refuse_are_refused_first() {
    let w = World::new("branch-df");
    w.git(&w.proj(), &["branch", "agent/x"]);
    w.git(&w.proj(), &["branch", "solo"]);
    let cases: &[(&[&str], &str)] = &[
        (&["ws", "new", "agent"], "ws/new-branch-conflict"),
        (
            &["ws", "new", "a", "--branch", "solo/deeper"],
            "ws/new-branch-conflict",
        ),
        (&["ws", "new", "b", "--branch", "HEAD"], "ws/new-bad-branch"),
        (
            &["ws", "new", "c", "--branch", "@{-1}"],
            "ws/new-bad-branch",
        ),
        (&["ws", "new", "d", "--branch", "-x"], "ws/new-bad-branch"),
    ];
    for packed in [false, true] {
        if packed {
            w.git(&w.proj(), &["pack-refs", "--all"]);
        }
        for (args, code) in cases {
            let out = w.ckpt(args);
            assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
            assert_eq!(out.code_word(), *code, "{args:?} packed={packed}");
        }
        assert!(w.records().is_empty());
        assert!(!w.base.join("proj.ws").exists());
    }
}

/// Finding 6: names git looks up in the git directory first.
#[test]
fn pseudo_refs_and_git_dir_names_resolve_as_git_does() {
    let w = World::new("pseudo");
    let proj = w.proj();
    let one = w.git(&proj, &["rev-parse", "HEAD~1"]).trim().to_string();
    let two = w.git(&proj, &["rev-parse", "HEAD"]).trim().to_string();
    w.git(&proj, &["update-ref", "ORIG_HEAD", &one]);
    let doc = w.new_ws(&["orig", "--rev", "ORIG_HEAD", "--detach", "--no-sync"]);
    assert_eq!(text(&doc, &["commit"]), one);
    // `.git/lower` shadows the branch `lower` for git.
    w.git(&proj, &["branch", "lower", &two]);
    fs::write(proj.join(".git/lower"), format!("{one}\n")).unwrap();
    let doc = w.new_ws(&["shadow", "--rev", "lower", "--detach", "--no-sync"]);
    assert_eq!(text(&doc, &["commit"]), one);
}

/// Finding 7: a SHA-256 repository is git's to check out.
#[test]
fn a_sha256_repository_takes_the_git_path() {
    let w = World::new("sha256");
    let proj = w.base.join("proj");
    fs::remove_dir_all(proj.join(".git")).unwrap();
    w.git(
        &proj,
        &["init", "-q", "-b", "main", "--object-format=sha256"],
    );
    w.git(&proj, &["add", "README.md", "src"]);
    w.git(&proj, &["commit", "-q", "-m", "sha256"]);
    let commit = w.git(&proj, &["rev-parse", "HEAD"]).trim().to_string();
    assert_eq!(commit.len(), 64);
    let doc = w.new_ws(&["w"]);
    assert_eq!(method(&doc), "git", "{doc:?}");
    assert!(text(&doc, &["fallback_reason"]).contains("SHA-256"));
    assert_eq!(text(&doc, &["commit"]), commit);
    assert_eq!(w.git(&w.ws("w"), &["status", "--porcelain"]), "");
}

// ---------------------------------------------------------------- review 2

/// Review 2, finding 3: a condition holding `=` (`onbranch:agent=*`) is
/// still a condition.
#[test]
fn an_include_condition_with_an_equals_sign_takes_the_git_path() {
    let w = World::new("onbranch-eq");
    write(
        &w.base.join("home"),
        "crlf.inc",
        "[core]\n\tautocrlf = true\n",
    );
    let inc = w.base.join("home/crlf.inc");
    fs::write(
        w.base.join("home/.gitconfig"),
        format!(
            "[includeIf \"onbranch:agent=*\"]\n\tpath = {}\n",
            inc.display()
        ),
    )
    .unwrap();
    let doc = w.new_ws(&["w1", "--branch", "agent=1"]);
    assert_eq!(method(&doc), "git", "{doc:?}");
    let ws = w.ws("w1");
    assert_eq!(
        fs::read(ws.join("README.md")).unwrap(),
        git_branch_checkout(&w, "agent=2", "README.md")
    );
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

/// Review 2, finding 4: from a linked-worktree project with per-worktree
/// configuration, the new worktree gets what `git worktree add` run in the
/// project gives it (git copies the current worktree's config.worktree),
/// not the main worktree's.
#[test]
fn a_linked_worktree_project_passes_on_its_own_worktree_config() {
    let w = World::new("wtconfig");
    let main = w.proj();
    w.git(&main, &["config", "extensions.worktreeConfig", "true"]);
    w.git(&main, &["config", "--worktree", "user.name", "main-only"]);
    let linked = w.base.join("linked");
    w.git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lin",
            linked.to_str().unwrap(),
        ],
    );
    w.git(
        &linked,
        &["config", "--worktree", "user.name", "linked-only"],
    );
    let out = w.ckpt_in(
        &linked,
        &[
            "init",
            "--project",
            "lin",
            "--root",
            linked.to_str().unwrap(),
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let exclude = main.join(".git/info/exclude");
    let mut excluded = fs::read_to_string(&exclude).unwrap();
    excluded.push_str("/.checkpoints/\n/.ckptignore\n");
    fs::write(&exclude, excluded).unwrap();
    let out = w.ckpt_in(&linked, &["ws", "new", "agent", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["method"]), "fast");
    let ws = w.base.join("linked.ws/slot-01");
    let ours = w.git(&ws, &["config", "--worktree", "--get", "user.name"]);
    let reference = w.base.join("ref-linked");
    w.git(
        &linked,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            reference.to_str().unwrap(),
        ],
    );
    let theirs = w.git(&reference, &["config", "--worktree", "--get", "user.name"]);
    assert_eq!(ours, theirs);
    assert_eq!(ours.trim(), "linked-only");
}

/// Round 4, finding 3: a slot whose tree was deleted by hand while git kept
/// its registration (a locked worktree, as an abandoned recycle leaves it)
/// is not the default target: `git worktree add` would refuse it, and the
/// next free slot is taken instead.
#[test]
fn review_r4_a_slot_git_still_has_registered_is_skipped() {
    let w = World::new("rv4-slot-registered");
    let proj = w.proj();
    let slot = w.slot("slot-01");
    fs::create_dir_all(slot.parent().unwrap()).unwrap();
    w.git(
        &proj,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            slot.to_str().unwrap(),
        ],
    );
    w.git(&proj, &["worktree", "lock", slot.to_str().unwrap()]);
    fs::remove_dir_all(&slot).unwrap();
    let doc = w.new_ws(&["next", "--no-sync"]);
    assert_eq!(
        text(&doc, &["workspace", "path"]),
        w.slot("slot-02").to_str().unwrap()
    );
    // The registration is left as it was.
    let list = w.git(&proj, &["worktree", "list", "--porcelain"]);
    assert!(list.contains(slot.to_str().unwrap()), "{list}");
}

/// R5: a locked registration whose tree was deleted by hand (what an
/// abandoned recycle leaves when the owner deletes the tree without the
/// unlock) is skipped by the default slot only when its `gitdir` is
/// absolute. With `worktree.useRelativePaths` (git 2.48+) the gitdir is
/// relative, the slot is taken, and the new workspace is attached to the
/// STALE registration: on the old branch, with the old index, while ckpt
/// says "new branch agent ... git status is clean".
#[test]
fn review_r5_default_slot_takes_a_relative_stale_registration() {
    let w = World::new("rv5-relpath");
    let proj = w.proj();
    w.git(&proj, &["config", "worktree.useRelativePaths", "true"]);
    let slot = w.slot("slot-01");
    fs::create_dir_all(slot.parent().unwrap()).unwrap();
    w.git(
        &proj,
        &[
            "worktree",
            "add",
            "-q",
            slot.to_str().unwrap(),
            "-b",
            "mine",
        ],
    );
    write(&slot, "theirs.txt", "their work\n");
    w.git(&slot, &["add", "theirs.txt"]);
    w.git(&slot, &["commit", "-q", "-m", "theirs"]);
    w.git(&proj, &["worktree", "lock", slot.to_str().unwrap()]);
    fs::remove_dir_all(&slot).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--json"]);
    eprintln!("{}{}", out.stdout, out.stderr);
    if out.code != 0 {
        return;
    }
    let ws = w.ws("agent");
    let branch = w.git(&ws, &["symbolic-ref", "HEAD"]);
    assert_ne!(
        ws, slot,
        "the default slot was the path git still has registered (relative gitdir)"
    );
    assert_eq!(branch.trim(), "refs/heads/agent");
}

/// R5: the same stale registration at an explicit `--path` (absolute
/// gitdir, plain git config): `ws new` succeeds and says the index is
/// clean, but `git worktree repair` attached the tree to the stale
/// registration (branch `mine`, its index), and `git status` shows the
/// owner's committed file as deleted. A `git commit -a` in the workspace
/// commits that deletion onto the owner's branch.
#[test]
fn review_r5_explicit_path_attaches_to_a_stale_registration() {
    let w = World::new("rv5-stale-path");
    let proj = w.proj();
    let at = w.base.join("wt");
    w.git(
        &proj,
        &["worktree", "add", "-q", at.to_str().unwrap(), "-b", "mine"],
    );
    write(&at, "theirs.txt", "their work\n");
    w.git(&at, &["add", "theirs.txt"]);
    w.git(&at, &["commit", "-q", "-m", "theirs"]);
    w.git(&proj, &["worktree", "lock", at.to_str().unwrap()]);
    fs::remove_dir_all(&at).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--path", at.to_str().unwrap()]);
    eprintln!("{}{}", out.stdout, out.stderr);
    if out.code != 0 {
        return;
    }
    assert_eq!(
        w.git(&at, &["symbolic-ref", "HEAD"]).trim(),
        "refs/heads/agent",
        "ws new said `new branch agent`, but the tree is on the stale registration's branch"
    );
    assert_eq!(w.git(&at, &["status", "--porcelain"]), "");
}

/// A registration whose `gitdir` is there and cannot be read may be the one
/// at the new path: it was taken for none, and the path was registered twice.
#[test]
fn a_registration_that_cannot_be_read_refuses_and_writes_nothing() {
    use std::os::unix::fs::PermissionsExt as _;
    let w = World::new("unread-registration");
    let proj = w.proj();
    let at = w.base.join("wt");
    let path = at.to_str().unwrap();
    w.git(&proj, &["worktree", "add", "-q", path, "-b", "old"]);
    fs::remove_dir_all(&at).unwrap();
    let gitdir = proj.join(".git/worktrees/wt/gitdir");
    let mode = |bits| fs::set_permissions(&gitdir, fs::Permissions::from_mode(bits)).unwrap();
    mode(0o000);
    if fs::read(&gitdir).is_ok() {
        return; // root reads it all the same
    }
    let out = w.ckpt(&["ws", "new", "agent", "--path", path]);
    mode(0o644);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(
        (out.code, out.code_word().as_str()),
        (3, "ws/cannot-tell"),
        "{said}"
    );
    assert!(
        said.contains("worktrees/wt/gitdir cannot be read"),
        "{said}"
    );
    assert!(!at.exists());
    assert_eq!(w.git(&proj, &["branch", "--list", "agent"]), "");
    let again = w.ckpt(&["ws", "new", "agent", "--path", path]);
    assert_eq!(again.code_word(), "ws/new-target-registered");
}

/// R6 (wording, `prune`): a stale (unlocked) registration where the new
/// tree is to go. The refusal said `git worktree prune` drops it. `prune`
/// drops EVERY registration whose tree is not there right now, not only
/// this one: a worktree that was moved with a plain `mv` (or lives on a
/// disk that is not mounted) loses its admin directory, and with it its
/// index (staged work) and its HEAD. Now it says `git worktree remove
/// <path>`, which drops only the one named (it accepts a missing tree):
/// followed as printed, the other worktree keeps its staged work.
#[test]
fn review_r6_printed_prune_drops_another_worktrees_staged_work() {
    let w = World::new("rv6-prune");
    let proj = w.proj();
    let at = w.base.join("wt");
    w.git(
        &proj,
        &["worktree", "add", "-q", at.to_str().unwrap(), "-b", "old"],
    );
    fs::remove_dir_all(&at).unwrap();
    let ext = w.base.join("ext");
    w.git(
        &proj,
        &["worktree", "add", "-q", ext.to_str().unwrap(), "-b", "ext"],
    );
    write(&ext, "staged.txt", "staged only\n");
    w.git(&ext, &["add", "staged.txt"]);
    let away = w.base.join("ext-away");
    fs::rename(&ext, &away).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--path", at.to_str().unwrap()]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("exit {}: {said}", out.code);
    assert_eq!(out.code_word(), "ws/new-target-registered", "{said}");
    // Since round 8 no command is printed for a registration that is not
    // ckpt's: it is described, for the owner to decide. The owner drops
    // only that one (by its path), and the moved worktree keeps its work.
    assert!(said.contains("not with `git worktree prune`"), "{said}");
    assert!(
        !said.contains("worktree remove") && !said.contains("worktree unlock"),
        "{said}"
    );
    assert!(said.contains("yours to decide"), "{said}");
    w.git(&proj, &["worktree", "remove", at.to_str().unwrap()]);
    fs::rename(&away, &ext).unwrap();
    let staged = w.git_out(&ext, &["diff", "--cached", "--name-only"]);
    assert!(
        staged.code == 0 && staged.stdout.contains("staged.txt"),
        "following the printed command dropped {}'s registration and its staged work: {}{}",
        ext.display(),
        staged.stdout,
        staged.stderr
    );
    // Only the stale one went: the path is free for the workspace now.
    let out = w.ckpt(&["ws", "new", "agent", "--path", at.to_str().unwrap()]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

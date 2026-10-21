//! What `ckpt ws reclaim` must not delete, proven through the compiled binary
//! on the paths a plain walk of the tree does not see: version-control
//! metadata and tracked files beneath `.ckptignore`d directories, and writes
//! that land after the rescue was verified. (Mount points are in
//! `ws_reclaim_mounts.rs`; crash windows in `ws_reclaim_crash.rs`.)
//!
//! Each test names a way data was lost, or could have been, and states what
//! is expected instead.
//!
//! Linux only, like the rest of the reclaim tests.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;
use ws_sandbox::{get, git, git_available, int, json, repo, text, with_origin, write, Sandbox};

fn blocker_codes(doc: &JsonValue) -> Vec<String> {
    get(doc, &["blockers"])
        .as_array()
        .unwrap()
        .iter()
        .map(|b| text(b, &["code"]).to_string())
        .collect()
}

fn blocker_messages(doc: &JsonValue) -> String {
    get(doc, &["blockers"])
        .as_array()
        .unwrap()
        .iter()
        .map(|b| text(b, &["message"]).to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A workspace `alpha` whose `.ckptignore` also ignores `third_party/`.
fn world(tag: &str) -> (Sandbox, PathBuf, String) {
    let sb = Sandbox::new(tag);
    let tree = sb.tree("alpha");
    write(&tree, ".ckptignore", "target/\nthird_party/\n");
    let id = sb.adopt(&tree);
    (sb, tree, id)
}

fn commit_in(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    write(dir, "lib.rs", "pub fn only_here() {}\n");
    git(dir, &["add", "-A"]);
    git(
        dir,
        &["commit", "-q", "-m", "a commit that exists nowhere else"],
    );
}

// ---------------------------------------------------------------------
// H2: a repository inside an ignored directory
// ---------------------------------------------------------------------

#[test]
fn a_repository_inside_an_ignored_directory_is_refused_not_deleted() {
    if !git_available() {
        return;
    }
    let (sb, tree, id) = world("ig-repo");
    // `third_party/` is ignored, so the walk never lists it: the repository
    // with a local-only commit is invisible to a status of the tree.
    commit_in(&tree.join("third_party/lib"));

    let dry = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
    let doc = json(&dry);
    assert_eq!(dry.code, 1, "{}{}", dry.stdout, dry.stderr);
    assert!(
        blocker_codes(&doc).contains(&"ws/nested-vcs-ignored".to_string()),
        "{}",
        dry.stdout
    );
    assert!(
        blocker_messages(&doc).contains("third_party/lib/.git"),
        "the path is named: {}",
        dry.stdout
    );

    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/nested-vcs-ignored"),
        "{}",
        out.stderr
    );
    // Nothing was touched: the repository and its only commit are intact.
    assert!(tree.join("third_party/lib/.git").exists());
    let log = git(&tree.join("third_party/lib"), &["log", "--format=%s"]);
    assert!(log.contains("exists nowhere else"), "{log}");
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
    assert!(!sb.ws_dir().join(".ckpt-trash").exists());
}

#[test]
fn every_kind_of_protected_metadata_inside_an_ignored_directory_is_refused() {
    // (what to create inside the ignored directory, how, the path that must
    // be named in the refusal)
    let cases: [(&str, &str, &str); 6] = [
        ("third_party/a/.git", "file", "third_party/a/.git"),
        ("third_party/b/.jj/repo/store", "file", "third_party/b/.jj"),
        ("third_party/c/.sl/store", "file", "third_party/c/.sl"),
        (
            "third_party/d/.checkpoint-workspace",
            "file",
            "third_party/d/.checkpoint-workspace",
        ),
        ("third_party/e/.git/HEAD", "file", "third_party/e/.git"),
        // A Checkpoints store: store.json beside heads/, records/, objects/.
        ("third_party/f/store.json", "store", "third_party/f"),
    ];
    for (path, how, named) in cases {
        let (sb, tree, id) = world("ig-kinds");
        match how {
            "store" => {
                let dir = tree.join(path).parent().unwrap().to_path_buf();
                write(&dir, "store.json", "{}");
                for sub in ["heads", "records", "objects"] {
                    fs::create_dir_all(dir.join(sub)).unwrap();
                }
            }
            _ => write(&tree, path, "x"),
        }
        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
        assert_eq!(out.code, 1, "{path}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/nested-vcs-ignored"),
            "{path}: {}",
            out.stderr
        );
        assert!(
            out.stderr.contains(named),
            "{path}: the offending path is named: {}",
            out.stderr
        );
        assert!(tree.join(path).exists(), "{path} was deleted");
        assert_eq!(text(&sb.record(&id), &["state"]), "ready");
    }
}

#[test]
fn ws_status_lists_metadata_hidden_under_an_ignored_directory() {
    let (sb, tree, _id) = world("ig-status");
    write(&tree, "third_party/lib/.git/HEAD", "ref: refs/heads/main\n");
    let out = sb.ckpt(&[
        "ws",
        "status",
        tree.to_str().unwrap(),
        "--store",
        sb.store().to_str().unwrap(),
        "--json",
    ]);
    let doc = json(&out);
    let paths: Vec<&str> = get(&doc, &["protected", "paths"])
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert!(
        paths.contains(&"third_party/lib/.git"),
        "status hides a repository: {paths:?}"
    );
    assert!(int(&doc, &["protected", "count"]) >= 1);
}

// ---------------------------------------------------------------------
// H3: tracked files beneath an ignored path
// ---------------------------------------------------------------------

/// A standalone clone, everything pushed (so only the files matter), whose
/// `.ckptignore` ignores `vendor/` and which TRACKS `vendor/dep.c`.
fn tracked_vendor(tag: &str) -> (Sandbox, PathBuf, String) {
    let sb = Sandbox::new(tag);
    let dir = repo(&sb, "main");
    write(&dir, ".ckptignore", "target/\nvendor/\n");
    write(&dir, "vendor/dep.c", "int dep(void) { return 1; }\n");
    write(
        &dir,
        "vendor/more/other.c",
        "int other(void) { return 2; }\n",
    );
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "vendor the dependency"]);
    with_origin(&sb, &dir, "main");
    let id = sb.adopt(&dir);
    (sb, dir, id)
}

#[test]
fn an_uncommitted_edit_to_a_tracked_file_under_an_ignored_path_is_refused() {
    if !git_available() {
        return;
    }
    for how in ["unstaged", "staged", "new-and-added"] {
        let (sb, dir, id) = tracked_vendor("ig-tracked");
        let edited = "int dep(void) { return 42; /* my local fix */ }\n";
        let (path, body) = match how {
            "new-and-added" => ("vendor/added.c", "int added(void);\n"),
            _ => ("vendor/dep.c", edited),
        };
        write(&dir, path, body);
        if how != "unstaged" {
            git(&dir, &["add", path]);
        }

        let dry = sb.ckpt(&["ws", "reclaim", "main", "--dry-run", "--json"]);
        let doc = json(&dry);
        assert_eq!(dry.code, 1, "{how}: {}{}", dry.stdout, dry.stderr);
        assert!(
            blocker_codes(&doc).contains(&"ws/modified-tracked-ignored".to_string()),
            "{how}: {}",
            dry.stdout
        );
        assert!(
            blocker_messages(&doc).contains(path),
            "{how}: {}",
            dry.stdout
        );

        let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
        assert_eq!(out.code, 1, "{how}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/modified-tracked-ignored"),
            "{how}: {}",
            out.stderr
        );
        // The edit is still on disk.
        assert_eq!(fs::read_to_string(dir.join(path)).unwrap(), body, "{how}");
        assert_eq!(text(&sb.record(&id), &["state"]), "ready", "{how}");
    }
}

#[test]
fn a_committed_unmodified_tracked_file_under_an_ignored_path_is_safe_to_reclaim() {
    if !git_available() {
        return;
    }
    // Git has these files, pushed: deleting them loses nothing.
    let (sb, dir, id) = tracked_vendor("ig-tracked-clean");
    let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!dir.exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

// ---------------------------------------------------------------------
// H4: the plan says everything it will free
// ---------------------------------------------------------------------

#[test]
fn the_plan_lists_every_ignored_root_sorted_and_names_the_policy_file() {
    let sb = Sandbox::new("plan-roots");
    let tree = sb.tree("alpha");
    write(&tree, ".ckptignore", "target/\n*.cache/\n");
    // 25 ignored roots besides `target/`, each a different size.
    for n in 0..25 {
        write(
            &tree,
            &format!("a{n:02}.cache/blob"),
            &"x".repeat(100 + n * 10),
        );
    }
    sb.adopt(&tree);

    // Human: the first 20 by path, then how many more there are.
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    for n in 0..20 {
        assert!(
            out.stdout.contains(&format!("a{n:02}.cache")),
            "root a{n:02}.cache is not listed:\n{}",
            out.stdout
        );
    }
    assert!(!out.stdout.contains("a20.cache"), "{}", out.stdout);
    assert!(
        out.stdout.contains("and 6 more (see --json)"),
        "26 roots, 20 shown:\n{}",
        out.stdout
    );
    // The roots are in path order, not size order.
    let at = |needle: &str| out.stdout.find(needle).unwrap();
    assert!(at("a00.cache") < at("a01.cache") && at("a18.cache") < at("a19.cache"));
    // Which file the policy came from.
    let policy = tree.join(".ckptignore");
    assert!(
        out.stdout.contains(policy.to_str().unwrap()),
        "the plan does not name {}:\n{}",
        policy.display(),
        out.stdout
    );

    // JSON: all of them, sorted by path, each with its counts.
    let doc = json(&sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]));
    let rows = get(&doc, &["ignored", "paths"]).as_array().unwrap();
    assert_eq!(rows.len(), 26);
    let paths: Vec<&str> = rows.iter().map(|r| text(r, &["path"])).collect();
    let mut sorted = paths.clone();
    sorted.sort_unstable();
    assert_eq!(paths, sorted, "sorted by path");
    assert_eq!(paths[0], "a00.cache");
    assert_eq!(paths[25], "target");
    assert_eq!(int(&rows[3], &["files"]), 1);
    assert_eq!(int(&rows[3], &["bytes"]), 130);
    assert_eq!(int(&doc, &["ignored", "roots"]), 26);
    assert_eq!(
        text(&doc, &["ignored", "policy_file"]),
        policy.to_str().unwrap()
    );
}

#[test]
fn a_plan_with_nothing_ignored_says_there_is_no_policy_to_name() {
    let sb = Sandbox::new("plan-nopolicy");
    let tree = sb.ws_dir().join("bare");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    sb.adopt(&tree);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "bare", "--dry-run", "--json"]));
    assert!(get(&doc, &["ignored", "policy_file"]).as_str().is_none());
    assert!(get(&doc, &["ignored", "paths"])
        .as_array()
        .unwrap()
        .is_empty());
    let out = sb.ckpt(&["ws", "reclaim", "bare", "--dry-run"]);
    assert!(out.stdout.contains("no .ckptignore"), "{}", out.stdout);
}

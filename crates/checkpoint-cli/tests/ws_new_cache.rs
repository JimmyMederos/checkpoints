//! `ckpt ws new` and its import cache (docs/HAZARDS.md H145, H146).
//!
//! A warm `ws new` checks each blob once, by the store's re-hash against its
//! SHA-256 address, and trusts the pairing of that address with the git id
//! the index names because the cache entry's binding digest ties it to the
//! tree as gitread reads it now. These tests show that an entry the digest
//! does not bind (damaged, or filed under another tree) is never used: the
//! tree is imported afresh, every blob checked both ways, and the workspace
//! is exact. Linux only, like the workspace verbs.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::{JsonObject, JsonValue};
use support::{get, snapshot, write, World};

/// The tree at `ws` is git's checkout of `commit`, git sees it clean, and
/// its index is git's.
fn assert_exact(w: &World, ws: &Path, commit: &str) {
    assert_eq!(
        snapshot(ws),
        w.git_checkout_snapshot(commit),
        "the tree differs from git's checkout"
    );
    assert_eq!(w.git(ws, &["status", "--porcelain"]), "");
    assert_eq!(w.git(ws, &["diff"]), "");
    assert_eq!(w.git(ws, &["diff", "--cached"]), "");
    let dir = w.base.join("reference-index");
    let path = dir.to_str().unwrap();
    w.git(
        &w.proj(),
        &["worktree", "add", "-q", "--detach", path, commit],
    );
    let theirs = w.staged(&dir);
    w.git(&w.proj(), &["worktree", "remove", "--force", path]);
    assert_eq!(w.staged(ws), theirs, "the index differs from git's");
}

fn rev(w: &World, what: &str) -> String {
    w.git(&w.proj(), &["rev-parse", what]).trim().to_string()
}

fn cache_path(w: &World, tree: &str) -> PathBuf {
    w.store().join(format!("cache/git-tree-{tree}.json"))
}

/// `(mode, oid, path)` of every non-directory row of `commit`, in order.
fn rows(w: &World, commit: &str) -> Vec<(String, String, String)> {
    let ls = w.git_out(&w.proj(), &["ls-tree", "-r", "-z", commit]);
    ls.stdout
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (meta, path) = l.split_once('\t').unwrap();
            let parts: Vec<&str> = meta.split(' ').collect();
            (parts[0].to_string(), parts[2].to_string(), path.to_string())
        })
        .collect()
}

/// The binding digest of `lines` over `commit`'s rows, as ws new computes
/// it.
fn bind(w: &World, commit: &str, lines: &[String]) -> String {
    let mut binding = String::new();
    for (row, line) in rows(w, commit).iter().zip(lines) {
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
}

fn load(path: &Path) -> (JsonObject, Vec<String>) {
    let doc = checkpoint_format::parse_json(&fs::read_to_string(path).unwrap()).unwrap();
    let doc = doc.as_object().unwrap().clone();
    let lines = doc
        .get("contents")
        .unwrap()
        .as_str()
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    (doc, lines)
}

fn save(path: &Path, mut doc: JsonObject, lines: &[String]) {
    doc.set("contents", JsonValue::from(lines.join("\n") + "\n"));
    let mut bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(doc)).unwrap();
    bytes.push(b'\n');
    fs::write(path, bytes).unwrap();
}

fn imported(doc: &JsonValue) -> bool {
    get(doc, &["imported"]) == &JsonValue::Bool(true)
}

fn line_of(w: &World, commit: &str, path: &str) -> usize {
    rows(w, commit).iter().position(|r| r.2 == path).unwrap()
}

/// An entry whose rows were changed without its digest (two files' content
/// addresses swapped: each address is a real, intact object, so the store's
/// SHA-256 check alone would pass and the index would lie) is a miss: the
/// tree is imported again and the workspace is exact. So is a truncated
/// file.
#[test]
fn a_damaged_cache_entry_is_never_trusted() {
    let w = World::new("cache-damaged");
    let head = rev(&w, "HEAD");
    let tree = rev(&w, "HEAD^{tree}");
    assert!(imported(&w.new_ws(&["first", "--no-sync"])));
    let path = cache_path(&w, &tree);
    let (doc, mut lines) = load(&path);
    assert_eq!(
        bind(&w, &head, &lines),
        doc.get("binding").unwrap().as_str().unwrap(),
        "the test computes the binding as ws new does"
    );
    lines.swap(
        line_of(&w, &head, "README.md"),
        line_of(&w, &head, "src/main.rs"),
    );
    save(&path, doc, &lines);
    let doc = w.new_ws(&["second", "--no-sync"]);
    assert!(imported(&doc), "the damaged entry was used: {doc:?}");
    assert_exact(&w, &w.ws("second"), &head);

    // The import wrote the entry again; this time cut it short.
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
    let doc = w.new_ws(&["third", "--no-sync"]);
    assert!(imported(&doc), "the truncated entry was used: {doc:?}");
    assert_exact(&w, &w.ws("third"), &head);

    // And an intact entry is a hit, exact with one hash per file.
    let doc = w.new_ws(&["fourth", "--no-sync"]);
    assert!(!imported(&doc), "the intact entry was not used: {doc:?}");
    assert_exact(&w, &w.ws("fourth"), &head);
}

/// A stale entry (one tree's entry filed under another tree with the same
/// paths, its `tree` field rewritten to match) is a miss: the digest binds
/// the git ids the old tree had, not the new one's.
#[test]
fn a_stale_cache_entry_is_never_trusted() {
    let w = World::new("cache-stale");
    let old_tree = rev(&w, "HEAD^{tree}");
    assert!(imported(&w.new_ws(&["first", "--no-sync"])));
    // A commit with the same paths and modes, one file's content changed.
    write(&w.proj(), "README.md", "the project, revised\n");
    w.git(&w.proj(), &["commit", "-q", "-am", "three"]);
    let head = rev(&w, "HEAD");
    let new_tree = rev(&w, "HEAD^{tree}");
    let (mut doc, lines) = load(&cache_path(&w, &old_tree));
    assert_eq!(lines.len(), rows(&w, &head).len());
    doc.set("tree", JsonValue::from(new_tree.as_str()));
    save(&cache_path(&w, &new_tree), doc, &lines);
    let doc = w.new_ws(&["second", "--no-sync"]);
    assert!(imported(&doc), "the stale entry was used: {doc:?}");
    assert_exact(&w, &w.ws("second"), &head);
}

/// Finding 4: an entry rewritten with its digest recomputed, giving one
/// file another's content address, binds to the tree by its digest; it is
/// still refused before anything is written, because one content address
/// would stand for two git blobs, and forgotten, so the next run imports
/// afresh and is exact. (A rewrite that permutes addresses consistently,
/// with its digest recomputed, is a forgery by someone who can write the
/// store, outside what the cache guards against: HAZARDS H146.)
#[test]
fn a_poisoned_cache_entry_never_reaches_the_tree() {
    let w = World::new("poison");
    let head = rev(&w, "HEAD");
    let tree = rev(&w, "HEAD^{tree}");
    w.new_ws(&["first", "--no-sync"]);
    let path = cache_path(&w, &tree);
    let (mut doc, mut lines) = load(&path);
    lines[line_of(&w, &head, "README.md")] = lines[line_of(&w, &head, "src/main.rs")].clone();
    doc.set("binding", JsonValue::from(bind(&w, &head, &lines)));
    save(&path, doc, &lines);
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
    assert!(imported(&doc));
    assert_exact(&w, &w.ws("second"), &head);
}

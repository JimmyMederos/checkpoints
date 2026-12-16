//! `ws new --continue` and `--abandon` where something the stopped run made, or
//! its target, cannot be looked at any more: the first refuses and changes
//! nothing, the second always ends the run. It leaves what it cannot read as it
//! is, names it, and frees the name. (Windows: `ws_new_windows/unread.rs`;
//! docs/HAZARDS.md W55)
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use support::{get, names, snapshot, text, write, Out, World};

fn said(out: &Out) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

/// A folder that this account may not read until this is dropped. `None`: this
/// account reads everything.
struct Denied(PathBuf, u32);

impl Denied {
    fn new(folder: &Path) -> Option<Denied> {
        let mode = fs::metadata(folder).unwrap().permissions().mode();
        let denied = Denied(folder.to_path_buf(), mode);
        fs::set_permissions(folder, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(folder).is_ok() {
            eprintln!("SKIP: this account reads every folder");
            return None;
        }
        Some(denied)
    }
}

impl Drop for Denied {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
    }
}

/// A run stopped at `seam`: its target and its container.
fn stopped(w: &World, seam: &str) -> (PathBuf, PathBuf) {
    let out = w.ckpt_crash(&format!("ws-new:{seam}"), &["ws", "new", "agent"]);
    assert!(out.stdout.contains("CRASH-POINT"), "{seam}: {}", said(&out));
    let record = w.records().pop().unwrap();
    (
        PathBuf::from(text(&record, &["path"])),
        PathBuf::from(text(&record, &["create", "staging"])),
    )
}

fn only_lets_go(w: &World, at: &str, code: &str) -> String {
    let record = w.records();
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let all = said(&out);
    assert_eq!(out.code_word(), code, "{at}: {all}");
    assert_eq!(w.records(), record, "{at}: {all}");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let all = said(&out);
    assert_eq!(out.code, 0, "{at}: {all}");
    assert!(w.records().is_empty(), "{at}: {all}");
    assert!(!all.contains("rm -rf"), "{at}: {all}");
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("locked"), "{at}: {list}");
    all
}

#[test]
fn a_container_that_cannot_be_read_is_let_go_of() {
    for seam in ["staged-private", "published", "placing-recorded"] {
        let w = World::new("unread-container");
        let (target, container) = stopped(&w, seam);
        let before = snapshot(&container);
        let Some(denied) = Denied::new(&container) else {
            return;
        };
        let all = only_lets_go(&w, seam, "ws/new-staging-changed");
        assert!(all.contains(container.to_str().unwrap()), "{seam}: {all}");
        drop(denied);
        // The mark that the tree may have been public can be in there, so what
        // such a tree needs of Git stays.
        let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
        let registered = list.contains(target.to_str().unwrap());
        assert_eq!(registered, seam != "staged-private", "{seam}: {list}");
        assert_eq!(snapshot(&container), before, "{seam}: {all}");
        assert!(!target.exists(), "{seam}: {all}");
    }
}

#[test]
fn a_target_that_cannot_be_read_is_let_go_of() {
    for seam in ["staged-private", "published", "placing-recorded"] {
        let w = World::new("unread-target");
        let (target, container) = stopped(&w, seam);
        write(&target, "theirs.txt", "theirs\n");
        let Some(denied) = Denied::new(&target) else {
            return;
        };
        let all = only_lets_go(&w, seam, "ws/cannot-tell");
        assert!(all.contains(target.to_str().unwrap()), "{seam}: {all}");
        assert!(all.contains("cannot be told"), "{seam}: {all}");
        drop(denied);
        assert_eq!(names(&target), ["theirs.txt"], "{seam}: {all}");
        let public = seam == "placing-recorded";
        assert_eq!(container.exists(), public, "{seam}: {all}");
    }
}

/// The record of an older ckpt does not say whether its tree was flushed: then
/// neither does this one, unless it flushes the tree itself.
#[test]
fn a_run_that_does_not_say_is_not_called_synced() {
    use checkpoint_format::JsonValue;
    for (seam, built_again) in [
        ("intent-recorded", true),
        ("published", false),
        ("placed-recorded", false),
    ] {
        let w = World::new("unread-synced");
        w.git(&w.proj(), &["config", "core.autocrlf", "true"]);
        stopped(&w, seam);
        let record = w.records().pop().unwrap();
        let id = text(&record, &["workspace_id"]).to_string();
        let mut create = get(&record, &["create"]).clone().into_object().unwrap();
        assert_eq!(create.get("method"), Some(&JsonValue::from("git")));
        assert!(create.remove("tree_synced").is_some());
        let mut record = record.into_object().unwrap();
        record.set("create", JsonValue::Object(create));
        let bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(record)).unwrap();
        fs::write(
            w.store().join("workspaces").join(format!("{id}.json")),
            bytes,
        )
        .unwrap();
        let out = w.ckpt(&["ws", "new", "agent", "--continue", "--sync", "--json"]);
        assert_eq!(out.code, 0, "{seam}: {}", said(&out));
        let synced = get(&out.json(), &["synced"]).clone();
        assert_eq!(synced, JsonValue::Bool(built_again), "{seam}");
        let told = out.stdout.contains("cannot say that it is on the disk");
        assert_eq!(told, !built_again, "{seam}: {}", said(&out));
    }
}

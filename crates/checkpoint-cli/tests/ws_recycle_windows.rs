//! `ckpt ws new --recycle` on Windows, through the compiled binary: what is
//! different there (docs/HAZARDS.md W58 to W61). What both systems share runs
//! from `ws_recycle.rs`, `ws_recycle_crash.rs` and `ws_recycle_states.rs`.
//!
//! - `converts`: a checkout that Git writes with other bytes; the index.
//! - `entries`: what a tree can hold that a recycle could not keep, or may not
//!   touch.
//! - `in_use`: every way a program can use the tree.
//! - `links`: files with another name outside, and junctions.
//! - `times`: build tools see what changed.

#![cfg(windows)]
#![allow(dead_code)]

#[path = "windows_common/finish.rs"]
mod finish;
#[path = "../../checkpoint-fs/tests/support/holder.rs"]
mod holder;
#[path = "cli/recycle_support.rs"]
mod recycle;
#[path = "cli/recycle_os.rs"]
mod recycle_os;
#[path = "windows_common/shell.rs"]
mod shell;
#[path = "cli/ws_new_support.rs"]
mod support;
#[path = "windows_common/world.rs"]
mod world;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "ws_recycle_windows/converts.rs"]
mod converts;
#[path = "ws_recycle_windows/entries.rs"]
mod entries;
#[path = "ws_recycle_windows/in_use.rs"]
mod in_use;
#[path = "ws_recycle_windows/links.rs"]
mod links;
#[path = "ws_recycle_windows/times.rs"]
mod times;

use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;
use recycle::{assert_exact, assert_rescued, ck, kill, rev, setup, state_of};
use recycle_os::{facts, identity};
use support::{get, text, write, Out, World};
use world::{everything, run, same};

#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

/// `ws new agent-2 --recycle-from agent-1 --rev <c2>` and more.
fn from_agent(w: &World, c2: &str, more: &[&str]) -> Out {
    let args = [
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--rev",
        c2,
    ];
    ck(w, &[&args[..], more].concat())
}

fn recycled(w: &World, c2: &str) -> JsonValue {
    let out = from_agent(w, c2, &["--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(text(&doc, &["action"]), "recycled");
    doc
}

/// Asked for by name it refuses, and left to choose it makes a fresh workspace
/// and says why. Neither changes anything of the tree, in a preview or not.
/// Returns what the refusal said.
fn refused(w: &World, c2: &str, code: &str) -> String {
    let tree = w.ws("agent-1");
    let before = everything(&tree);
    let mut said = String::new();
    for flags in [&["--dry-run"][..], &[]] {
        let out = from_agent(w, c2, flags);
        assert_ne!(out.code, 0, "{code}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), code, "{}{}", out.stdout, out.stderr);
        said = format!("{}{}", out.stdout, out.stderr);
        unchanged(w, &before);
    }
    let auto = ["ws", "new", "agent-2", "--recycle", "--rev", c2];
    let out = ck(w, &[&auto[..], &["--no-fallback"]].concat());
    assert_eq!(out.code_word(), "ws/recycle-none", "{}", out.stderr);
    let out = ck(w, &[&auto[..], &["--json"]].concat());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(get(&doc, &["recycle", "fallback"]).as_bool(), Some(true));
    // A commit that no tree can become is Git's, whatever tree there is.
    let reason = text(&doc, &["recycle", "reason"]);
    let why = if code == "ws/recycle-git-path" {
        "git's to write"
    } else {
        code
    };
    assert!(reason.contains(why), "{reason}");
    assert_ne!(w.ws("agent-2"), tree);
    unchanged(w, &before);
    said
}

/// The tree of `agent-1` is as it was, `ready`, with nothing beside it but
/// other workspaces.
fn unchanged(w: &World, before: &std::collections::BTreeMap<String, world::Entry>) {
    let tree = w.ws("agent-1");
    same(&everything(&tree), before);
    assert_eq!(state_of(w, "agent-1"), "ready");
    let beside = support::names(tree.parent().unwrap());
    assert!(
        beside.iter().all(|name| name.starts_with("slot-")),
        "{beside:?}"
    );
}

/// Run the recycle until right before its last checks, do `meanwhile`, and say
/// how it ended.
fn paused(w: &World, args: &[&str], seam: &str, meanwhile: impl FnOnce()) -> Out {
    let (signal, release) = (w.base.join("signal"), w.base.join("release"));
    let mut command = w.ckpt_command(args);
    command
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", seam)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = finish::Running::new(command.spawn().unwrap());
    let deadline = std::time::Instant::now() + recycle::LIMIT;
    while !signal.exists() {
        assert!(std::time::Instant::now() < deadline, "never paused");
        let ended = child.child().try_wait().unwrap();
        assert!(ended.is_none(), "ended before {seam}: {ended:?}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    meanwhile();
    std::fs::write(&release, "").unwrap();
    let output = child.finish(recycle::LIMIT, seam);
    for file in [signal, release] {
        let _ = std::fs::remove_file(file);
    }
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

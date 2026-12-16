//! `ckpt ws adopt` and `ckpt ws save` on Windows, through the compiled binary
//! (docs/HAZARDS.md W47 to W49). The cases both systems share run from
//! `cli/ws_registry.rs`, `cli/ws_reclaim.rs`, `ws_adopt_crash.rs`,
//! `ws_reclaim_crash.rs` and `ws_save_guard.rs`.
//!
//! - `refused`: what a reclaim must not touch is never registered, and a
//!   refusal changes nothing in the folder, the registry or the heads.
//! - `paths`: one folder is one workspace, however its path is written.
//! - `claimed`: who else has a claim to the folder, also at the same moment.
//! - `marker`: the marker and Git's exclude file, and a step that fails.
//! - `save`: what a save takes, and what it never writes.
//! - `round`: adopt, edit, save, reclaim, and the files back.

#![cfg(windows)]
#![allow(dead_code)]

#[path = "../../checkpoint-fs/tests/support/bindlink.rs"]
mod bindlink;
#[path = "windows_common/finish.rs"]
mod finish;
#[path = "../../checkpoint-fs/tests/support/holder.rs"]
mod holder;
#[path = "windows_common/shell.rs"]
mod shell;
#[path = "windows_common/world.rs"]
mod world;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "ws_adopt_windows/claimed.rs"]
mod claimed;
#[path = "ws_adopt_windows/marker.rs"]
mod marker;
#[path = "ws_adopt_windows/paths.rs"]
mod paths;
#[path = "ws_adopt_windows/refused.rs"]
mod refused;
#[path = "ws_adopt_windows/round.rs"]
mod round;
#[path = "ws_adopt_windows/save.rs"]
mod save;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;
use checkpoint_fs::{NtfsFacts, WinRootedDir};
use world::{everything, run, same, Entry};
use ws_sandbox::{get, git, json, text, write, Out, Sandbox};

const MARKER: &str = ".checkpoint-workspace";

/// The child's side of [`holder`]: nothing in a normal run.
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

/// All that Windows says of an entry but when it was last read: every other
/// time, its attributes, and its number in the change journal, which any change
/// moves, also one of its access list or of a named stream.
type Seen = (Entry, [i64; 3], i64);

fn seen(tree: &Path) -> BTreeMap<String, Seen> {
    let root = WinRootedDir::open(tree).unwrap();
    let facts = |rel: &str| -> NtfsFacts { root.ntfs_facts(rel).unwrap().unwrap() };
    let told = |entry: Entry, facts: NtfsFacts| {
        let times = [
            facts.creation_time,
            facts.last_write_time,
            facts.change_time,
        ];
        (entry, times, facts.usn.expect("the volume has a journal"))
    };
    let mut found: BTreeMap<String, Seen> = everything(tree)
        .into_iter()
        .map(|(path, entry)| {
            let facts = facts(&path);
            (path, told(entry, facts))
        })
        .collect();
    found.insert(".".into(), told(("folder", 0, 0, Vec::new()), facts("")));
    found
}

fn unchanged(now: &BTreeMap<String, Seen>, before: &BTreeMap<String, Seen>) {
    let differs: Vec<_> = before
        .keys()
        .chain(now.keys())
        .filter(|path| before.get(*path) != now.get(*path))
        .collect();
    assert!(differs.is_empty(), "changed: {differs:?}");
}

/// The store's files, without what a lock leaves.
fn stored(sb: &Sandbox) -> BTreeMap<String, Vec<u8>> {
    everything(&sb.store())
        .into_iter()
        .filter(|(path, entry)| entry.0 == "file" && !path.starts_with("lock"))
        .map(|(path, entry)| (path, entry.3))
        .collect()
}

fn adopt(sb: &Sandbox, tree: &str, more: &[&str]) -> Out {
    sb.ckpt(&[&["ws", "adopt", tree, "--json"], more].concat())
}

/// `ws adopt` of `given`, which must do it; what it says.
fn adopts(sb: &Sandbox, given: &str) -> JsonValue {
    let out = adopt(sb, given, &[]);
    assert_eq!(out.code, 0, "{given}: {}{}", out.stdout, out.stderr);
    json(&out)
}

/// The records of the registry, with those that are history.
fn records(sb: &Sandbox) -> Vec<JsonValue> {
    let out = sb.ckpt(&["ws", "list", "--all", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    get(&doc, &["workspaces"]).as_array().unwrap().to_vec()
}

fn path_text(path: &Path) -> &str {
    path.to_str().unwrap()
}

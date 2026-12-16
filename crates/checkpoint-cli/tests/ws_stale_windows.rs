//! `ckpt ws reclaim --stale` and `--move-back` on Windows, through the
//! compiled binary: what Windows does differently, and what must hold all the
//! same (docs/HAZARDS.md W43 to W46). The cases both systems share run from
//! `ws_stale.rs`, `ws_stale_lifecycle.rs`, `ws_stale_crash.rs`,
//! `ws_reclaim_lock.rs` and `ws_reclaim_trash_restore.rs`.
//!
//! - `age`: a tree that was used is never called idle, whatever its times say.
//! - `in_use`: one test child for each way a program can use a tree.
//! - `trash`: what is deleted with nobody watching, and what never is.
//! - `back`: `--move-back` returns the tree whole, or changes nothing.
//! - `others`: one bad workspace, and one stuck program, beside good ones.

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

#[path = "ws_stale_windows/age.rs"]
mod age;
#[path = "ws_stale_windows/back.rs"]
mod back;
#[path = "ws_stale_windows/in_use.rs"]
mod in_use;
#[path = "ws_stale_windows/others.rs"]
mod others;
#[path = "ws_stale_windows/trash.rs"]
mod trash;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_format::JsonValue;
use world::*;
use ws_sandbox::{get, git, int, json, text, write, Out, Sandbox};

/// The child's side of [`holder`]: nothing in a normal run.
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

const STALE: [&str; 4] = ["ws", "reclaim", "--stale", "--json"];
/// Takes a tree whatever its age: what is tested is something else.
const NOW: [&str; 3] = ["--yes", "--idle", "0s"];

/// `ws reclaim --stale --json` with these flags, and its report.
fn stale(sb: &Sandbox, flags: &[&str]) -> (Out, JsonValue) {
    let out = sb.ckpt(&[&STALE, flags].concat());
    assert!(
        out.code == 0 || out.code == 3,
        "{flags:?}: {}{}",
        out.stdout,
        out.stderr
    );
    let doc = json(&out);
    (out, doc)
}

fn row<'a>(doc: &'a JsonValue, name: &str) -> &'a JsonValue {
    get(doc, &["workspaces"])
        .as_array()
        .unwrap()
        .iter()
        .find(|row| text(row, &["workspace", "name"]) == name)
        .unwrap_or_else(|| panic!("no row for {name}"))
}

/// The reasons of a row, by code.
fn reasons(row: &JsonValue) -> BTreeMap<String, String> {
    get(row, &["reasons"])
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                text(r, &["code"]).to_string(),
                text(r, &["message"]).to_string(),
            )
        })
        .collect()
}

fn codes(row: &JsonValue) -> Vec<String> {
    reasons(row).into_keys().collect()
}

fn action<'a>(doc: &'a JsonValue, name: &str) -> Option<&'a JsonValue> {
    get(doc, &["actions"])
        .as_array()
        .unwrap()
        .iter()
        .find(|row| text(row, &["workspace"]) == name)
}

/// The result of the one action on `alpha`.
fn result(doc: &JsonValue) -> &str {
    let action = action(doc, "alpha").unwrap_or_else(|| panic!("nothing was done: {doc:?}"));
    text(action, &["result"])
}

impl World {
    /// Both a dry run and `--yes` skip `alpha` with exactly `code`, and change
    /// neither the tree nor the record. Returns the row of the last.
    fn skipped(&self, code: &str, flags: &[&str]) -> JsonValue {
        let before = everything(&self.tree);
        let record = self.sb.record(&self.id);
        let cannot_tell = [
            "stale/age-unproven",
            "stale/use-unknown",
            "fs/link-unsupported",
        ]
        .contains(&code);
        let mut last = None;
        for run in ["--dry-run", "--yes"] {
            let (out, doc) = stale(&self.sb, &[&[run], flags].concat());
            let alpha = row(&doc, "alpha");
            assert_eq!(codes(alpha), [code], "{run}: {alpha:?}");
            let verdict = if cannot_tell { "cannot_tell" } else { "skip" };
            assert_eq!(text(alpha, &["verdict"]), verdict, "{run}");
            assert_eq!(out.code, if cannot_tell { 3 } else { 0 }, "{run}");
            if run == "--yes" {
                assert!(action(&doc, "alpha").is_none());
            }
            assert_eq!(self.sb.record(&self.id), record, "{run}: the record");
            assert!(self.sb.head(&self.id).is_none(), "{run}: it was saved");
            self.untouched(&before);
            last = Some(alpha.clone());
        }
        last.unwrap()
    }

    /// A stale run takes `alpha` into quarantine, due at once.
    fn quarantined(&self) -> PathBuf {
        let (out, doc) = stale(&self.sb, &[&NOW[..], &["--grace", "0s"]].concat());
        assert_eq!(result(&doc), "quarantined", "{}", out.stdout);
        assert_eq!(self.state(), "quarantined");
        self.trashed()
    }

    fn purges(&self, work: &BTreeMap<String, Entry>) {
        let (out, doc) = stale(&self.sb, &["--yes", "--purge-only"]);
        assert_eq!(result(&doc), "purged", "{}", out.stdout);
        assert_eq!(self.state(), "reclaimed");
        assert!(!self.tree.exists() && !self.trash().exists());
        self.rescue_holds(work);
    }

    /// `--move-back`, which must do it.
    fn moved_back(&self) -> JsonValue {
        let out = self.reclaim(&["--move-back", "--json"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(self.state(), "ready");
        json(&out)
    }
}

/// `work` without what a quarantine frees.
fn rescued_part(work: &BTreeMap<String, Entry>) -> BTreeMap<String, Entry> {
    let kept = |path: &String| path != "build" && !path.starts_with("build/");
    let part = work.iter().filter(|(path, _)| kept(path));
    part.map(|(path, entry)| (path.clone(), entry.clone()))
        .collect()
}

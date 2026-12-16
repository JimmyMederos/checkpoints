//! `ckpt ws restore` on Windows, through the compiled binary
//! (docs/HAZARDS.md W51 to W53). The cases both systems share run from
//! `ws_restore.rs`, `ws_restore_crash.rs`, `ws_restore_impl_review.rs` and
//! `ws_restore_matrix.rs`.
//!
//! - `place`: where no workspace may be, none is restored to.
//! - `target`: what is at the target, or appears there, is never touched.
//! - `contents`: a checkpoint that Windows cannot hold as it was saved.
//! - `private`: who may use the tree and its container, and when they change.
//! - `stopped`: a run that was killed, its commands, and programs in the way.
//! - `attached`: the branch and the registration.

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

#[path = "ws_restore_windows/attached.rs"]
mod attached;
#[path = "ws_restore_windows/contents.rs"]
mod contents;
#[path = "ws_restore_windows/place.rs"]
mod place;
#[path = "ws_restore_windows/private.rs"]
mod private;
#[path = "ws_restore_windows/stopped.rs"]
mod stopped;
#[path = "ws_restore_windows/target.rs"]
mod target;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use checkpoint_format::{JsonObject, JsonValue};
use world::{blocker, everything, run, same, World};
use ws_sandbox::{get, git, json, text, write, Out, Sandbox};

const MARKER: &str = ".checkpoint-workspace";
const INTENT: &str = "ws-restore:intent-recorded-before-staging";
const STAGED: &str = "ws-restore:staged-before-rename";

/// The child's side of [`holder`]: nothing in a normal run.
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

/// A workspace that was reclaimed, and what a restore must bring back.
struct Gone {
    /// The sandbox, the folder it was in, its id.
    w: World,
    work: BTreeMap<String, Vec<u8>>,
}

/// What a checkpoint is for, of a tree: the bytes of its files.
fn work_in(tree: &Path) -> BTreeMap<String, Vec<u8>> {
    everything(tree)
        .into_iter()
        .filter(|(path, entry)| {
            entry.0 == "file"
                && !["build/", "target/"]
                    .iter()
                    .any(|top| path.starts_with(top))
                && ![".git", MARKER].contains(&path.as_str())
        })
        .map(|(path, entry)| (path, entry.3))
        .collect()
}

/// `alpha`, a folder that was adopted, without Git, in `ws/home`.
fn plain(tag: &str) -> Gone {
    plain_named(tag, "alpha")
}

fn plain_named(tag: &str, name: &str) -> Gone {
    let sb = Sandbox::new(tag);
    let tree = sb.ws_dir().join("home").join(name);
    write(&tree, ".ckptignore", "target/\n");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    write(&tree, "docs/notes.md", "uncommitted thoughts\n");
    write(&tree, "target/out.bin", "built\n");
    let id = sb.adopt(&tree);
    reclaimed(World { sb, tree, id })
}

/// `alpha`, a linked worktree that `ws new` made.
fn linked(tag: &str) -> Gone {
    reclaimed(World::new(tag))
}

fn reclaimed(w: World) -> Gone {
    let work = work_in(&w.tree);
    let out = w.sb.ckpt(&["ws", "reclaim", &w.id, "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!w.tree.exists());
    Gone { w, work }
}

impl Gone {
    fn sb(&self) -> &Sandbox {
        &self.w.sb
    }

    fn parent(&self) -> &Path {
        self.w.tree.parent().unwrap()
    }

    fn restore(&self, more: &[&str]) -> Out {
        self.sb()
            .ckpt(&[&["ws", "restore", self.w.id.as_str(), "--json"], more].concat())
    }

    /// It is back at `at`, whole, and registered there.
    fn is_back_at(&self, at: &Path) {
        assert_eq!(work_in(at), self.work);
        let record = self.sb().record(&self.w.id);
        assert_eq!(text(&record, &["state"]), "ready");
        assert_eq!(text(&record, &["path"]), at.to_str().unwrap());
        let marker = std::fs::read_to_string(at.join(MARKER)).unwrap();
        assert!(marker.contains(&self.w.id), "{marker}");
        assert_eq!(containers(at.parent().unwrap()), Vec::<PathBuf>::new());
        assert!(!rescue_stamped(self));
    }

    fn comes_back(&self) {
        let out = self.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        self.is_back_at(&self.w.tree);
    }

    /// As the reclaim left it: nothing at the target, no container.
    fn still_gone(&self) {
        assert_eq!(self.w.state(), "reclaimed");
        assert!(rescue_stamped(self), "the rescue is kept for its time");
        assert_eq!(containers(self.parent()), Vec::<PathBuf>::new());
    }

    /// Both the dry run and `--yes`, with `more`, refuse `code` in the plan:
    /// nothing in the sandbox has changed. Returns the message.
    fn refused_with(&self, env: &[(&str, &str)], more: &[&str], code: &str) -> String {
        let before = (
            everything(&self.sb().ws_dir()),
            self.sb().record(&self.w.id),
        );
        let exit = match code {
            "ws/cannot-tell" | "ws/path-unreadable" => 3,
            _ => 1,
        };
        let args = [&["ws", "restore", self.w.id.as_str(), "--json"], more].concat();
        let dry = self
            .sb()
            .ckpt_env(env, &[&args[..], &["--dry-run"]].concat());
        assert_eq!(dry.code, exit, "{code}: {}{}", dry.stdout, dry.stderr);
        let message = text(blocker(&json(&dry), code), &["message"]).to_string();
        let out = self.sb().ckpt_env(env, &[&args[..], &["--yes"]].concat());
        assert_eq!(out.code, exit, "{code}: {}{}", out.stdout, out.stderr);
        assert_eq!(refusal(&out).0, code, "{}", out.stdout);
        assert!(!message.contains("  "), "{message}");
        for wrong in ["ckpt ws new", "ws adopt", "--path", "rm -", "rmdir", "mv "] {
            assert!(!message.contains(wrong), "{message}");
        }
        same(&everything(&self.sb().ws_dir()), &before.0);
        assert_eq!(self.sb().record(&self.w.id), before.1);
        self.still_gone();
        message
    }

    fn refused(&self, code: &str) -> String {
        self.refused_with(&[], &[], code)
    }

    /// `--yes` with `more`, paused at `seam` while `during` runs.
    fn paused(&self, more: &[&str], seam: &str, during: impl FnOnce()) -> Out {
        self.paused_with(more, seam, &[], during)
    }

    fn paused_with(
        &self,
        more: &[&str],
        seam: &str,
        env: &[(&str, &str)],
        during: impl FnOnce(),
    ) -> Out {
        let args = [
            &["ws", "restore", self.w.id.as_str(), "--json", "--yes"],
            more,
        ]
        .concat();
        self.w.paused_command(&args, seam, env, during)
    }

    /// `--yes`, killed at `seam`.
    fn killed(&self, more: &[&str], seam: &str) {
        let args = [&["ws", "restore", self.w.id.as_str(), "--yes"], more].concat();
        let out = self.sb().ckpt_crash(seam, &args);
        assert!(
            out.stdout.contains(&format!("CRASH-POINT {seam}")),
            "{seam}: {}{}",
            out.stdout,
            out.stderr
        );
    }
}

/// The code of a run that was refused, and its message. One that could not
/// tell prints its plan.
fn refusal(out: &Out) -> (String, String) {
    assert!(out.code != 0, "{}", out.stdout);
    let mut doc = json(out);
    if out.code == 3 {
        doc = get(&doc, &["blockers"]).as_array().unwrap()[0].clone();
    }
    let of = |key: &str| text(&doc, &[key]).to_string();
    (of("code"), of("message"))
}

/// One wait for another program lasts a second, and all of them three.
const SHORT_WAITS: [(&str, &str); 2] = [
    ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
    ("CHECKPOINT_TEST_WAIT_LIMIT_MS", "1000"),
];

/// The private containers of restores in `folder`.
fn containers(folder: &Path) -> Vec<PathBuf> {
    let named = |path: &PathBuf| {
        let name = path.file_name().unwrap().to_string_lossy();
        name.starts_with(".ckpt-restore-")
    };
    let entries = std::fs::read_dir(folder).into_iter().flatten();
    entries.map(|e| e.unwrap().path()).filter(named).collect()
}

fn rescue_stamped(gone: &Gone) -> bool {
    let head = gone.sb().head(&gone.w.id).expect("the rescue head");
    head.as_object().unwrap().get("rescue") == Some(&JsonValue::Bool(true))
}

fn notes(doc: &JsonValue) -> String {
    format!("{:?}", get(doc, &["notes"]))
}

/// Everyone may create and delete in `folder`, and its access list too.
fn open_to_all(folder: &Path) {
    run("icacls", &[&folder, &"/grant", &"*S-1-1-0:(F)"]);
}

fn closed_again(folder: &Path) {
    run("icacls", &[&folder, &"/remove:g", &"*S-1-1-0"]);
}

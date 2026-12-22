//! What a restore plan looks at, what it says, and when `--yes` is enough:
//! ignored content, files whose mode alone changed, and the second
//! confirmation. Real binary, real directories.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{parse_json, JsonValue};

#[path = "restore_plan/nested_worktrees.rs"]
mod nested_worktrees;

struct World {
    base: PathBuf,
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn text(&self) -> String {
        format!("exit {}\n{}{}", self.code, self.stdout, self.stderr)
    }

    fn doc(&self) -> JsonValue {
        parse_json(&self.stdout).unwrap_or_else(|e| panic!("{e}: {}", self.text()))
    }
}

impl World {
    /// A project holding `files`, saved on `main`.
    fn saved(tag: &str, files: &[(&str, &str)]) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-restoreplan-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(base.join("home/proj")).unwrap();
        let world = World { base };
        for (path, text) in files {
            world.write(path, text);
        }
        world.ok(&["init"]);
        world.ok(&["save", "-m", "one"]);
        world
    }

    fn at(&self, path: &str) -> PathBuf {
        self.base.join("home/proj").join(path)
    }

    fn write(&self, path: &str, text: &str) {
        let at = self.at(path);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.at(path)).unwrap()
    }

    fn run(&self, args: &[&str]) -> Out {
        let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
            .current_dir(self.at(""))
            .args(args)
            .env("HOME", self.base.join("home"))
            .env_remove("CHECKPOINT_ENV_KEY")
            .output()
            .expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn ok(&self, args: &[&str]) -> Out {
        let out = self.run(args);
        assert_eq!(out.code, 0, "{args:?}\n{}", out.text());
        out
    }

    /// The bytes the rescue head of the last restore holds for `path`.
    fn rescued(&self, out: &Out, path: &str) -> String {
        let doc = out.doc();
        let head = find(&doc, "rescue_head")
            .and_then(JsonValue::as_str)
            .unwrap_or_else(|| panic!("a rescue head\n{}", out.text()))
            .to_string();
        let to = self.base.join(format!("home/from-{head}"));
        std::fs::create_dir_all(&to).unwrap();
        self.ok(&[
            "restore-files",
            &head,
            "--root",
            to.to_str().unwrap(),
            "--yes",
            "--accept-different-root",
        ]);
        std::fs::read_to_string(to.join(path)).unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

/// The first value under `key`, at any depth.
fn find<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    match value {
        JsonValue::Object(object) => object
            .get(key)
            .or_else(|| object.iter().find_map(|(_, inner)| find(inner, key))),
        JsonValue::Array(rows) => rows.iter().find_map(|inner| find(inner, key)),
        _ => None,
    }
}

fn paths(value: Option<&JsonValue>) -> Vec<String> {
    value
        .and_then(JsonValue::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|row| row.as_str().map(str::to_string))
        .collect()
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

// ---------------------------------------------------------------------------
// Ignored content
// ---------------------------------------------------------------------------

/// `save` never looks below an ignored directory, so neither do the plans: a
/// directory that cannot be read and names a checkpoint cannot hold are as
/// harmless there as they are to `save`.
#[test]
fn unreadable_and_unportable_ignored_content_stops_no_plan() {
    let w = World::saved(
        "unreadable",
        &[(".ckptignore", "/data\n*.log\n"), ("a.txt", "saved")],
    );
    w.write("data/pg/base", "rows");
    w.write("data/12:30.wal", "rows");
    w.write("2026-01-01T12:30.log", "log");
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9.log");
        std::fs::write(w.at("").join(name), "log").unwrap();
    }
    chmod(&w.at("data/pg"), 0o000);
    w.write("a.txt", "edited");
    w.ok(&["save", "-m", "two"]);
    w.write("a.txt", "edited again");

    let diff = w.ok(&["diff", "main", "--json"]);
    assert_eq!(
        find(&diff.doc(), "files_differing"),
        Some(&JsonValue::Int(1)),
        "{}",
        diff.text()
    );
    w.ok(&["take", "main", "--dry-run", "--", "a.txt"]);
    w.ok(&["restore-files", "main", "--dry-run"]);
    w.ok(&["restore-files", "main", "--yes"]);
    assert_eq!(w.read("a.txt"), "edited");
    w.write("a.txt", "edited once more");
    w.ok(&["load", "main", "--yes"]);
    assert_eq!(w.read("a.txt"), "edited");

    chmod(&w.at("data/pg"), 0o700);
    assert_eq!(w.read("data/pg/base"), "rows");
    assert_eq!(w.read("data/12:30.wal"), "rows");
    assert_eq!(w.read("2026-01-01T12:30.log"), "log");
}

/// What is left alone is still named, once per ignored path rather than once
/// per file below it, and a selector below one is not called a typo.
#[test]
fn ignored_content_is_named_once_and_left_alone() {
    let w = World::saved("named", &[(".ckptignore", "/data\n"), ("a.txt", "saved")]);
    for n in 0..5 {
        w.write(&format!("data/deep/{n}.bin"), "x");
    }
    w.write("a.txt", "edited");
    let plan = w.ok(&["load", "main", "--dry-run", "--json"]);
    assert_eq!(
        paths(find(&plan.doc(), "protected_by_ignore")),
        ["data"],
        "{}",
        plan.text()
    );
    for args in [
        &["diff", "main", "--json"][..],
        &["diff", "main", "--json", "--", "data/deep/1.bin"],
    ] {
        let diff = w.ok(args);
        assert_eq!(
            find(&diff.doc(), "ignored_at_capture"),
            Some(&JsonValue::Int(1)),
            "{args:?}\n{}",
            diff.text()
        );
        assert!(!diff.stdout.contains("matches nothing"), "{}", diff.text());
    }
    w.ok(&["load", "main", "--yes"]);
    assert_eq!(w.read("data/deep/4.bin"), "x");
}

/// The checkpoint saved `notes.log` before `*.log` was ignored. Loading it
/// writes that file again, so what the ignored one holds now is rescued first.
#[test]
fn an_ignored_file_the_checkpoint_holds_is_rescued_before_it_is_replaced() {
    let w = World::saved("claimed", &[("a.txt", "a"), ("notes.log", "old notes")]);
    w.write(".ckptignore", "*.log\n");
    w.write("notes.log", "new notes, in no checkpoint");
    w.ok(&["save", "-m", "ignores logs"]);
    let at = w.ok(&["log", "main", "--json"]).doc();
    let first = paths_of_ids(&at).pop().expect("the first save");
    for verb in ["restore-files", "take"] {
        w.write("notes.log", "new notes, in no checkpoint");
        let mut args = vec![verb, &first, "--yes", "--json"];
        if verb == "take" {
            args.extend(["--", "notes.log"]);
        }
        let out = w.ok(&args);
        assert_eq!(w.read("notes.log"), "old notes", "{verb}");
        assert_eq!(
            w.rescued(&out, "notes.log"),
            "new notes, in no checkpoint",
            "{verb}"
        );
    }
}

fn paths_of_ids(log: &JsonValue) -> Vec<String> {
    let mut ids = Vec::new();
    fn collect(value: &JsonValue, ids: &mut Vec<String>) {
        match value {
            JsonValue::Object(object) => {
                for (key, inner) in object.iter() {
                    match inner.as_str() {
                        Some(id) if key == "id" && id.len() == 64 => ids.push(id.to_string()),
                        _ => collect(inner, ids),
                    }
                }
            }
            JsonValue::Array(rows) => rows.iter().for_each(|row| collect(row, ids)),
            _ => {}
        }
    }
    collect(log, &mut ids);
    ids
}

/// The rules that count are the checkpoint's own. What only the current
/// `.ckptignore` covers was not ignored then: it is deleted, but only after
/// the rescue holds it, and where it cannot be read nothing is changed.
#[test]
fn content_only_the_current_ignore_file_covers_is_rescued_or_nothing_changes() {
    let w = World::saved("drift", &[("a.txt", "a")]);
    w.write(".ckptignore", "/cache\n");
    w.write("cache/one", "in no checkpoint");
    chmod(&w.at("cache"), 0o000);
    for args in [
        &["load", "main", "--yes"][..],
        &["restore-files", "main", "--yes"],
        &["diff", "main"],
    ] {
        let refused = w.run(args);
        assert_ne!(refused.code, 0, "{args:?}\n{}", refused.text());
        assert!(
            refused.stderr.contains("saved with that checkpoint"),
            "the way out is not the current .ckptignore, which has the path already\n{}",
            refused.text()
        );
        assert_eq!(w.read(".ckptignore"), "/cache\n");
    }
    chmod(&w.at("cache"), 0o700);
    let out = w.ok(&["load", "main", "--yes", "--json"]);
    assert!(!w.at("cache/one").exists());
    assert_eq!(w.rescued(&out, "cache/one"), "in no checkpoint");
}

/// The other way round: the checkpoint ignored it, the tree no longer does.
#[test]
fn content_only_the_checkpoint_ignored_is_left_where_it_is() {
    let w = World::saved("loosened", &[(".ckptignore", "/cache\n"), ("a.txt", "a")]);
    w.write("cache/one", "in no checkpoint");
    w.write(".ckptignore", "# nothing\n");
    w.write("a.txt", "edited");
    w.ok(&["load", "main", "--yes"]);
    assert_eq!(w.read("cache/one"), "in no checkpoint");
    assert_eq!(w.read("a.txt"), "a");
}

// ---------------------------------------------------------------------------
// The second confirmation
// ---------------------------------------------------------------------------

/// "Take me back": one new file, held by the rescue. `--yes` is enough, and
/// the plan does not claim that the delete destroys anything.
#[test]
fn yes_alone_takes_back_a_tree_with_one_new_file() {
    for verb in ["load", "restore-files"] {
        let w = World::saved("oneextra", &[("a.txt", "a")]);
        w.write("new.txt", "in no checkpoint");
        let plan = w.ok(&[verb, "main", "--dry-run"]);
        assert!(!plan.stdout.contains("UNUSUAL"), "{}", plan.text());
        assert!(!plan.stdout.contains("only copy"), "{}", plan.text());
        assert!(
            plan.stdout
                .contains("1 of these are in no checkpoint yet; the rescue saves them"),
            "{}",
            plan.text()
        );
        let out = w.ok(&[verb, "main", "--yes", "--json"]);
        assert!(!w.at("new.txt").exists());
        assert_eq!(
            paths(find(&out.doc(), "never_captured")),
            ["new.txt"],
            "{}",
            out.text()
        );
        assert_eq!(w.rescued(&out, "new.txt"), "in no checkpoint");
    }
}

/// More than ten files that are more than half of the tree: asks again.
#[test]
fn deleting_most_of_the_tree_still_asks_twice() {
    let w = World::saved("mostly", &[("a.txt", "a")]);
    for n in 0..11 {
        w.write(&format!("new/{n}.txt"), "x");
    }
    let refused = w.run(&["load", "main", "--yes"]);
    assert_eq!(refused.code, 1, "{}", refused.text());
    assert!(
        refused.stderr.contains("restore/unusual-delete-set"),
        "{}",
        refused.text()
    );
    assert!(w.at("new/0.txt").exists());
    let plan = w.ok(&["load", "main", "--dry-run"]);
    assert!(
        plan.stdout.contains("!! UNUSUAL: 11 of the 12 files here"),
        "{}",
        plan.text()
    );
    std::fs::remove_file(w.at("new/0.txt")).unwrap();
    w.ok(&["load", "main", "--yes"]);
}

/// A directory the checkpoint was not taken of, holding a file no checkpoint
/// has: a mistyped `--root` looks like this.
#[test]
fn unsaved_files_in_another_directory_still_ask_twice() {
    let w = World::saved("otherroot", &[("a.txt", "a")]);
    let other = w.base.join("home/other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("mine.txt"), "mine").unwrap();
    let mut args = vec![
        "restore-files",
        "main",
        "--root",
        other.to_str().unwrap(),
        "--accept-different-root",
        "--yes",
    ];
    let refused = w.run(&args);
    assert_eq!(refused.code, 1, "{}", refused.text());
    assert!(
        refused.stderr.contains("restore/unusual-delete-set"),
        "{}",
        refused.text()
    );
    assert!(other.join("mine.txt").exists());
    args.push("--confirm-unusual");
    w.ok(&args);
}

// ---------------------------------------------------------------------------
// Files whose mode alone changed
// ---------------------------------------------------------------------------

#[test]
fn a_mode_change_is_announced_and_reported() {
    let w = World::saved("mode", &[("a.txt", "a"), ("run.sh", "#!/bin/sh\n")]);
    chmod(&w.at("run.sh"), 0o755);
    w.ok(&["save", "-m", "executable"]);
    for verb in ["load", "restore-files", "take"] {
        let run = |flags: &[&str]| {
            let mut args = vec![verb, "main"];
            args.extend(flags);
            if verb == "take" {
                args.extend(["--", "run.sh", "a.txt"]);
            }
            w.ok(&args)
        };
        chmod(&w.at("run.sh"), 0o600);
        let plan = run(&["--dry-run"]);
        assert!(
            plan.stdout.contains("  mode of run.sh: 600 -> 755"),
            "{verb}\n{}",
            plan.text()
        );
        assert!(
            plan.stdout
                .contains("1 already match and will not be touched"),
            "{verb}\n{}",
            plan.text()
        );
        let json = run(&["--dry-run", "--json"]).doc();
        assert_eq!(
            find(&json, "mode_change_count"),
            Some(&JsonValue::Int(1)),
            "{verb}"
        );
        let row = &find(&json, "mode_changes").unwrap().as_array().unwrap()[0];
        assert_eq!(find(row, "path"), Some(&JsonValue::from("run.sh")));
        assert_eq!(find(row, "from"), Some(&JsonValue::Int(0o600)));
        assert_eq!(find(row, "to"), Some(&JsonValue::Int(0o755)));
        assert_eq!(mode(&w.at("run.sh")), 0o600, "a dry run changes nothing");

        let done = run(&["--yes"]);
        assert!(
            done.stdout
                .contains("changed the mode of 1 file(s): run.sh"),
            "{verb}\n{}",
            done.text()
        );
        assert_eq!(mode(&w.at("run.sh")), 0o755);

        chmod(&w.at("run.sh"), 0o600);
        let done = run(&["--yes", "--json"]).doc();
        assert_eq!(
            find(&done, "mode_repaired"),
            Some(&JsonValue::Int(1)),
            "{verb}"
        );
        assert_eq!(mode(&w.at("run.sh")), 0o755);
    }
}

/// A new tree keeps setuid and setgid: writing the bytes strips them, so the
/// mode is set last.
#[test]
fn materialize_keeps_setuid_and_setgid() {
    let w = World::saved("setuid", &[("tool", "bytes")]);
    chmod(&w.at("tool"), 0o6755);
    w.ok(&["save", "-m", "setuid"]);
    let out = w.base.join("home/new");
    w.ok(&["materialize", "main", out.to_str().unwrap()]);
    assert_eq!(mode(&out.join("tool")), 0o6755);
}

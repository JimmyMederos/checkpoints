//! `ckpt load|take|restore-files --continue` and `--abort` (docs/HAZARDS.md
//! R1 to R12). Real binary, both OSes. Every interruption is made the way a
//! real one happens: the process is killed at a seam inside the write pass
//! (`restore:mid-write`), so the record on disk is the one a crash leaves.
//! File names are two or more characters on purpose.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;

use super::support::{run, run_crash, tree_bytes, Outcome, TempDir};

pub(super) const LOAD_YES: [&str; 6] = [
    "load",
    "main",
    "--root",
    "./work",
    "--yes",
    "--confirm-unusual",
];
const RECORD: &str = ".checkpoints/restore/restore-intent.json";

#[path = "resolve/content_guard.rs"]
mod content_guard;
#[cfg(not(target_os = "macos"))]
#[path = "resolve/guard.rs"]
mod guard;
#[path = "resolve/lifecycle.rs"]
mod lifecycle;
#[path = "resolve/lineage.rs"]
mod lineage;
#[path = "resolve/recovery_advice.rs"]
mod recovery_advice;
#[path = "resolve/refusals.rs"]
mod refusals;
#[cfg(unix)]
#[path = "resolve/scoped.rs"]
mod scoped;
pub(super) fn write(temp: &TempDir, rel: &str, text: &str) {
    let path = temp.0.join("work").join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A saved project: `a.txt`, `b.txt`, `c.txt` and `dir/d.txt`, each "saved <name>".
pub(super) fn project(tag: &str) -> TempDir {
    let temp = TempDir::new(tag);
    for name in ["a.txt", "b.txt", "c.txt", "dir/d.txt"] {
        write(&temp, name, &format!("saved {name}\n"));
    }
    assert_eq!(run(&temp.0, &["init", "--project", "resolve"]).code, 0);
    let save = run(
        &temp.0,
        &[
            "save",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
            "-m",
            "first",
        ],
    );
    assert_eq!(save.code, 0, "{}", save.stderr);
    temp
}

pub(super) fn edit_all(temp: &TempDir) {
    for name in ["a.txt", "b.txt", "c.txt", "dir/d.txt"] {
        write(temp, name, &format!("edited {name}\n"));
    }
}

/// The working tree as `path -> text`.
pub(super) fn files(temp: &TempDir) -> BTreeMap<String, String> {
    tree_bytes(&temp.0.join("work"))
        .into_iter()
        .map(|(path, bytes)| {
            (
                path.to_string_lossy().replace('\\', "/"),
                String::from_utf8(bytes).unwrap(),
            )
        })
        .collect()
}

pub(super) fn saved() -> BTreeMap<String, String> {
    ["a.txt", "b.txt", "c.txt", "dir/d.txt"]
        .iter()
        .map(|n| (n.to_string(), format!("saved {n}\n")))
        .collect()
}

pub(super) fn edited() -> BTreeMap<String, String> {
    ["a.txt", "b.txt", "c.txt", "dir/d.txt"]
        .iter()
        .map(|n| (n.to_string(), format!("edited {n}\n")))
        .collect()
}

/// A project whose `load` was killed after it wrote its first file: `a.txt` is
/// the checkpoint's, the rest are still the edited ones, and the record says
/// "writing". The tree before the load was [`edited`].
fn interrupted_load(tag: &str) -> TempDir {
    let temp = project(tag);
    edit_all(&temp);
    let crashed = run_crash(&temp.0, "restore:mid-write", &LOAD_YES);
    assert_ne!(crashed.code, 0, "{}", crashed.stderr);
    assert!(temp.0.join(RECORD).exists());
    let now = files(&temp);
    assert_eq!(now["a.txt"], "saved a.txt\n", "{now:?}");
    assert_eq!(now["b.txt"], "edited b.txt\n", "{now:?}");
    temp
}

fn record(temp: &TempDir) -> JsonValue {
    let text = std::fs::read_to_string(temp.0.join(RECORD)).unwrap();
    checkpoint_format::parse_json(&text).unwrap()
}

fn field<'a>(value: &'a JsonValue, path: &[&str]) -> &'a JsonValue {
    let mut at = value;
    for key in path {
        at = at.as_object().unwrap().get(key).unwrap();
    }
    at
}

pub(super) fn phase(temp: &TempDir) -> String {
    field(&record(temp), &["phase"])
        .as_str()
        .unwrap()
        .to_string()
}

fn lineage_str(temp: &TempDir, key: &str) -> String {
    field(&record(temp), &["lineage", key])
        .as_str()
        .unwrap()
        .to_string()
}

pub(super) fn rescue_heads(temp: &TempDir) -> Vec<String> {
    let out = run(&temp.0, &["heads", "--all"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    out.stdout
        .lines()
        .filter_map(|line| {
            line.trim_start_matches(['*', ' '])
                .split_whitespace()
                .next()
        })
        .filter(|name| name.starts_with("pre-"))
        .map(str::to_string)
        .collect()
}

/// What a rescue head holds, read back by restoring it into a fresh directory.
pub(super) fn rescue_contents(temp: &TempDir, head: &str) -> BTreeMap<String, String> {
    let into = temp.0.join(format!("rescue-of-{head}"));
    std::fs::create_dir_all(&into).unwrap();
    let out = run(
        &temp.0,
        &[
            "restore-files",
            head,
            "--root",
            &format!("./rescue-of-{head}"),
            "--accept-different-root",
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    tree_bytes(&into)
        .into_iter()
        .map(|(path, bytes)| {
            (
                path.to_string_lossy().replace('\\', "/"),
                String::from_utf8(bytes).unwrap(),
            )
        })
        .collect()
}

pub(super) fn code_of(out: &Outcome) -> String {
    let start = out.stderr.find('[').map(|i| i + 1).unwrap_or(0);
    let end = out.stderr[start..]
        .find(']')
        .map(|i| i + start)
        .unwrap_or(start);
    out.stderr[start..end].to_string()
}

fn record_file_of(temp: &TempDir, id: &str) -> PathBuf {
    let dir = temp.0.join(".checkpoints/records").join(&id[..2]);
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap().to_string_lossy().starts_with(id) {
            return path;
        }
    }
    panic!("no record file for {id}");
}

fn store_bytes(temp: &TempDir) -> Vec<(PathBuf, Vec<u8>)> {
    tree_bytes(&temp.0.join(".checkpoints"))
}

// ---------------------------------------------------------------------------
// R5: scoped records
// ---------------------------------------------------------------------------

/// Saved: `dir/a.txt`, `dir/z.txt`, `b.txt`. Before the take the person
/// deleted `dir/a.txt` (so the take CREATES it) and edited the other two. The
/// take is killed after writing `dir/a.txt`. After the stop the person edits
/// `b.txt` (outside the scope) and `dir/z.txt` (inside it).
fn interrupted_take(tag: &str) -> TempDir {
    let temp = TempDir::new(tag);
    for name in ["dir/a.txt", "dir/z.txt", "b.txt"] {
        write(&temp, name, &format!("saved {name}\n"));
    }
    assert_eq!(run(&temp.0, &["init", "--project", "resolve"]).code, 0);
    let save = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(save.code, 0, "{}", save.stderr);
    std::fs::remove_file(temp.0.join("work/dir/a.txt")).unwrap();
    write(&temp, "dir/z.txt", "edited dir/z.txt\n");
    write(&temp, "b.txt", "edited b.txt\n");
    let killed = run_crash(
        &temp.0,
        "restore:mid-write",
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
            "--",
            "dir/a.txt",
            "dir/z.txt",
        ],
    );
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    assert_eq!(files(&temp)["dir/a.txt"], "saved dir/a.txt\n");
    assert_eq!(files(&temp)["dir/z.txt"], "edited dir/z.txt\n");
    temp
}

// ---------------------------------------------------------------------------
// R6: refuse with exact instructions, never guess
// ---------------------------------------------------------------------------

fn assert_nothing_changed(temp: &TempDir, tree: &BTreeMap<String, String>, record_bytes: &[u8]) {
    assert_eq!(&files(temp), tree);
    assert_eq!(std::fs::read(temp.0.join(RECORD)).unwrap(), record_bytes);
}

#[allow(dead_code)]
fn unused(_: &Path) {}

// ---------------------------------------------------------------------------
// S2 (PR #4 review 1, item 1): a late edit between the rescue and the change
// ---------------------------------------------------------------------------

/// The rescue heads made since `before`, read back (listing heads is refused
/// while a restore is interrupted, so this is called once the record is
/// released).
pub(super) fn rescues_made_since(
    temp: &TempDir,
    before: &[String],
) -> Vec<BTreeMap<String, String>> {
    rescue_heads(temp)
        .iter()
        .filter(|h| !before.contains(h))
        .map(|h| rescue_contents(temp, h))
        .collect()
}

pub(super) fn assert_stopped_untouched(out: &Outcome, file: &str) {
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains(file), "{}", out.stderr);
    assert!(
        out.stderr
            .contains("This path was not deleted or overwritten"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("--continue"), "{}", out.stderr);
    // The sentence that names the rescue starts a new sentence.
    assert!(
        out.stderr
            .contains(". This attempt had already saved the tree"),
        "{}",
        out.stderr
    );
}

/// Some rescue holds `file` as `text`.
pub(super) fn some_rescue_holds(
    rescues: &[BTreeMap<String, String>],
    file: &str,
    text: &str,
) -> bool {
    rescues
        .iter()
        .any(|r| r.get(file).map(String::as_str) == Some(text))
}

/// Give `rel` an old modification time (an hour ago), so the file is not
/// "recently modified" and the stamp alone has to settle it on Linux.
fn age(temp: &TempDir, rel: &str) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(temp.0.join("work").join(rel))
        .unwrap();
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
}

// ---------------------------------------------------------------------------
// S3 (PR #4 review 1, item 2): a record whose directory is gone has a way out
// ---------------------------------------------------------------------------

/// What every refusal that can strand a record must say: the exact record
/// path, to rename it and keep it, and which rescue head holds what.
fn assert_names_the_way_out(temp: &TempDir, text: &str) {
    let record = temp
        .0
        .join(".checkpoints")
        .join("restore")
        .join("restore-intent.json");
    let shown = record.display().to_string();
    let shown = shown.strip_prefix(r"\\?\").unwrap_or(&shown);
    assert!(text.contains(shown), "no record path {shown}: {text}");
    assert!(text.contains("rename"), "{text}");
    assert!(text.contains("keep"), "{text}");
    assert!(text.contains("restore-intent.json.kept"), "{text}");
    // PR #4 review 2, item 4: the by-hand restore needs the flag for a moved
    // directory, and a record moved aside leaves a tree that may be half
    // restored, which `ckpt save` would record.
    assert!(text.contains("--accept-different-root"), "{text}");
    assert!(text.contains("HALF RESTORED"), "{text}");
    assert!(text.contains("save from recording that mixture"), "{text}");
    assert!(text.contains("ckpt restore-files"), "{text}");
    let head = field(&self::record(temp), &["rescue_head"])
        .as_str()
        .unwrap()
        .to_string();
    assert!(text.contains(&head), "no rescue head {head}: {text}");
    assert!(
        text.contains("before the restore began"),
        "does not say what the head holds: {text}"
    );
}

/// After the by-hand step (rename the record, keep it) the store works again
/// and the rescue head still holds the tree as it was.
fn follow_the_way_out(temp: &TempDir, tree_arg: &str, rescued_a: &str) {
    let record = temp.0.join(RECORD);
    let kept = temp.0.join(format!("{RECORD}.kept"));
    let head = field(&self::record(temp), &["rescue_head"])
        .as_str()
        .unwrap()
        .to_string();
    std::fs::rename(&record, &kept).unwrap();
    let save = run(
        &temp.0,
        &["save", "--root", tree_arg, "--store", ".checkpoints"],
    );
    assert_eq!(save.code, 0, "{}{}", save.stdout, save.stderr);
    let held = rescue_contents(temp, &head);
    assert_eq!(held["a.txt"], rescued_a);
}

// ---------------------------------------------------------------------------
// Hardening (PR #4 review 1, item 4): the record is not believed on its word
// ---------------------------------------------------------------------------

fn rewrite_record(temp: &TempDir, change: impl FnOnce(String) -> String) -> Vec<u8> {
    let text = std::fs::read_to_string(temp.0.join(RECORD)).unwrap();
    let changed = change(text.clone());
    assert_ne!(changed, text, "the edit changed nothing");
    std::fs::write(temp.0.join(RECORD), &changed).unwrap();
    changed.into_bytes()
}

//! `ckpt ws status` end to end through the compiled binary: usage, the five
//! `saved` answers, the stable `--json` document, git facts from real
//! repositories (skipped when `git` is not installed), unreadable paths, and
//! the promise that nothing in the tree is ever written.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::JsonValue;

use super::support::BIN;

struct Project(PathBuf);

impl Project {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-ws-status-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Project(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, rel: &str, body: &str) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn ckpt(&self, args: &[&str]) -> Out {
        run_in(&self.0, args)
    }

    /// `init` + `save` with the store in its default place.
    fn init_and_save(&self) {
        assert_eq!(self.ckpt(&["init", "--project", "demo"]).code, 0);
        let saved = self.ckpt(&["save", "--files", "--root", "."]);
        assert_eq!(saved.code, 0, "{}", saved.stderr);
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(self.0.join("locked"), fs::Permissions::from_mode(0o755));
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run_in(dir: &Path, args: &[&str]) -> Out {
    let output = Command::new(BIN)
        .current_dir(dir)
        .args(args)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .output()
        .expect("spawn ckpt");
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn json(out: &Out) -> JsonValue {
    checkpoint_format::parse_json(&out.stdout)
        .unwrap_or_else(|err| panic!("not json ({err:?}): {}", out.stdout))
}

/// `get(&doc, &["saved", "state"])`.
fn get<'a>(value: &'a JsonValue, path: &[&str]) -> &'a JsonValue {
    let mut here = value;
    for key in path {
        here = here
            .as_object()
            .and_then(|object| object.get(key))
            .unwrap_or_else(|| panic!("missing {key} in {path:?}"));
    }
    here
}

fn text<'a>(value: &'a JsonValue, path: &[&str]) -> &'a str {
    get(value, path)
        .as_str()
        .unwrap_or_else(|| panic!("{path:?} is not a string"))
}

fn int(value: &JsonValue, path: &[&str]) -> i64 {
    get(value, path)
        .as_int()
        .unwrap_or_else(|| panic!("{path:?} is not an integer"))
}

fn keys(value: &JsonValue) -> Vec<&str> {
    value.as_object().unwrap().iter().map(|(k, _)| k).collect()
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ws_needs_a_known_subcommand() {
    let project = Project::new("usage");
    for args in [&["ws"][..], &["ws", "frobnicate"][..]] {
        let out = project.ckpt(args);
        assert_eq!(out.code, 2, "{}", out.stdout);
        assert!(out.stderr.contains("REFUSED [cli/usage]"), "{}", out.stderr);
        assert!(out.stderr.contains("ws status"), "{}", out.stderr);
    }
    let out = project.ckpt(&["ws", "status", "a", "b"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("REFUSED [cli/usage]"), "{}", out.stderr);
}

#[test]
fn the_usage_text_lists_the_ws_namespace() {
    let project = Project::new("help");
    let overview = project.ckpt(&["--help"]);
    assert_eq!(overview.code, 0);
    assert!(
        overview.stdout.contains("ckpt help ws"),
        "{}",
        overview.stdout
    );
    let out = project.ckpt(&["help", "ws"]);
    assert_eq!(out.code, 0);
    assert!(out.stdout.contains("ckpt ws status"), "{}", out.stdout);
    let init = project.ckpt(&["help", "init"]);
    assert!(init.stdout.contains("[--root <dir>]"), "{}", init.stdout);
    assert!(init.stdout.contains("--project <id>"), "{}", init.stdout);
}

#[test]
fn with_no_store_the_tree_is_still_classified_and_saved_says_no_store() {
    let project = Project::new("no-store");
    project.write("src/lib.rs", "12345");
    project.write("target/debug/app", "0123456789");
    project.write(".ckptignore", "target/\n");
    let out = project.ckpt(&["ws", "status", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["verdict"]), "ok");
    assert_eq!(text(&doc, &["saved", "state"]), "no_store");
    assert_eq!(int(&doc, &["classes", "project_data", "files"]), 2);
    assert_eq!(int(&doc, &["classes", "ignored", "files"]), 1);
    assert_eq!(int(&doc, &["classes", "ignored", "bytes"]), 10);
    let largest = get(&doc, &["classes", "ignored", "largest"])
        .as_array()
        .unwrap();
    assert_eq!(largest.len(), 1);
    assert_eq!(text(&largest[0], &["path"]), "target");
    let human = project.ckpt(&["ws", "status"]);
    assert_eq!(human.code, 0);
    assert!(human.stdout.contains("no store here"), "{}", human.stdout);
    assert!(human.stdout.contains("target 10 B"), "{}", human.stdout);
}

#[test]
fn an_initialised_store_with_no_save_has_no_head() {
    let project = Project::new("no-head");
    project.write("a.txt", "a");
    assert_eq!(project.ckpt(&["init", "--project", "demo"]).code, 0);
    let doc = json(&project.ckpt(&["ws", "status", "--json"]));
    assert_eq!(text(&doc, &["saved", "state"]), "no_head");
}

#[test]
fn saved_turns_unsaved_for_project_data_and_ignores_ignored_changes() {
    let project = Project::new("saved");
    project.write("src/lib.rs", "one");
    project.write("docs/plan.md", "plan");
    project.write(".ckptignore", "target/\n");
    project.write("target/out", "build");
    project.init_and_save();

    let status = |extra: &[&str]| {
        let mut args = vec!["ws", "status", "--json"];
        args.extend(extra);
        json(&project.ckpt(&args))
    };
    let doc = status(&[]);
    assert_eq!(text(&doc, &["saved", "state"]), "saved");
    assert_eq!(text(&doc, &["saved", "head"]), "main");

    // Ignored content may change freely: it is not part of the question.
    project.write("target/out", "a different, longer build");
    project.write("target/new", "x");
    assert_eq!(text(&status(&[]), &["saved", "state"]), "saved");

    // Same size, different bytes: caught by hashing, not by size.
    project.write("src/lib.rs", "two");
    project.write("notes/todo.md", "new");
    fs::remove_file(project.path().join("docs/plan.md")).unwrap();
    let doc = status(&[]);
    assert_eq!(text(&doc, &["saved", "state"]), "unsaved");
    assert_eq!(int(&doc, &["saved", "paths"]), 3);
    assert_eq!(int(&doc, &["saved", "added"]), 1);
    assert_eq!(int(&doc, &["saved", "modified"]), 1);
    assert_eq!(int(&doc, &["saved", "removed"]), 1);
    let sample: Vec<&str> = get(&doc, &["saved", "sample"])
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(sample, ["docs/plan.md", "notes/todo.md", "src/lib.rs"]);

    let human = project.ckpt(&["ws", "status"]);
    assert_eq!(human.code, 0);
    assert!(
        human.stdout.contains("NO: 3 path(s) differ from head main"),
        "{}",
        human.stdout
    );

    // Saving again makes it saved again.
    assert_eq!(project.ckpt(&["save", "--files", "--root", "."]).code, 0);
    assert_eq!(text(&status(&[]), &["saved", "state"]), "saved");
}

#[test]
fn a_path_argument_and_a_store_elsewhere_work_from_any_directory() {
    let project = Project::new("path-arg");
    let elsewhere = Project::new("path-arg-cwd");
    let store = Project::new("path-arg-store");
    project.write("a.txt", "a");
    let store_dir = store.path().join("store");
    let store_arg = store_dir.to_str().unwrap();
    let root_arg = project.path().to_str().unwrap();
    assert_eq!(
        elsewhere
            .ckpt(&["init", "--store", store_arg, "--project", "demo"])
            .code,
        0
    );
    let saved = elsewhere.ckpt(&["--store", store_arg, "save", "--files", "--root", root_arg]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);

    let out = elsewhere.ckpt(&["ws", "status", root_arg, "--store", store_arg, "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["saved", "state"]), "saved");
    assert_eq!(text(&doc, &["store"]), store_arg);
    assert!(text(&doc, &["root"]).ends_with(project.path().file_name().unwrap().to_str().unwrap()));

    // Without --store the default is <path>/.checkpoints, which is absent.
    let doc = json(&elsewhere.ckpt(&["ws", "status", root_arg, "--json"]));
    assert_eq!(text(&doc, &["saved", "state"]), "no_store");
}

#[test]
fn the_json_document_has_the_documented_shape() {
    let project = Project::new("shape");
    project.write("a.txt", "a");
    project.init_and_save();
    let doc = json(&project.ckpt(&["ws", "status", "--json"]));
    assert_eq!(
        keys(&doc),
        [
            "schema",
            "root",
            "store",
            "verdict",
            "classes",
            "protected",
            "mounts",
            "vcs",
            "saved",
            "policy"
        ]
    );
    assert_eq!(int(&doc, &["schema"]), 1);
    // No mount points in an ordinary tree: the key is there, empty.
    assert_eq!(int(&doc, &["mounts", "count"]), 0);
    assert_eq!(
        keys(get(&doc, &["classes"])),
        ["vcs_tracked", "project_data", "ignored", "cannot_tell"]
    );
    assert_eq!(
        keys(get(&doc, &["classes", "vcs_tracked"])),
        ["files", "bytes"]
    );
    assert_eq!(
        keys(get(&doc, &["classes", "ignored"])),
        ["files", "bytes", "roots", "largest"]
    );
    assert_eq!(
        keys(get(&doc, &["classes", "cannot_tell"])),
        ["count", "paths"]
    );
    assert_eq!(keys(get(&doc, &["protected"])), ["count", "paths"]);
    assert_eq!(keys(get(&doc, &["saved"])), ["state", "head", "checkpoint"]);
    // The store directory is protected metadata, reported apart.
    let protected: Vec<&str> = get(&doc, &["protected", "paths"])
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(protected, [".checkpoints"]);
}

#[test]
fn status_never_writes_to_the_tree() {
    if !git_available() {
        return;
    }
    let project = Project::new("read-only");
    project.write("src/lib.rs", "fn main() {}\n");
    project.write(".ckptignore", "target/\n");
    project.write("target/out", "build");
    git(project.path(), &["init", "-q"]);
    git(project.path(), &["add", "-A"]);
    git(project.path(), &["commit", "-q", "-m", "one"]);
    project.init_and_save();
    // Dirty the stat data git and the cache both look at.
    project.write("src/lib.rs", "fn main() { /* edited */ }\n");

    let before = snapshot(project.path());
    for _ in 0..2 {
        let out = project.ckpt(&["ws", "status"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
    }
    let after = snapshot(project.path());
    assert_eq!(before, after, "ws status changed the tree");
}

/// Every file under `root` (the store's derived cache excepted) with its
/// size, mtime and bytes; directories with their mtimes.
fn snapshot(root: &Path) -> BTreeMap<String, String> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if rel.starts_with(".checkpoints/cache") {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            let mtime = meta.modified().unwrap();
            if meta.is_dir() {
                out.insert(rel, format!("dir {mtime:?}"));
                walk(&path, root, out);
            } else {
                let body = fs::read(&path).unwrap_or_default();
                out.insert(rel, format!("{} {mtime:?} {body:?}", meta.len()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn git_facts_come_from_the_repository() {
    if !git_available() {
        return;
    }
    let project = Project::new("git-facts");
    let remote = Project::new("git-facts-remote");
    git(remote.path(), &["init", "-q", "--bare"]);
    git(project.path(), &["init", "-q"]);
    project.write("kept.rs", "kept");
    project.write("edited.rs", "old");
    git(project.path(), &["add", "-A"]);
    git(project.path(), &["commit", "-q", "-m", "one"]);
    git(
        project.path(),
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    git(project.path(), &["push", "-q", "origin", "main"]);
    project.write("edited.rs", "new and different");
    git(project.path(), &["commit", "-q", "-am", "two"]);
    project.write("edited.rs", "dirty again");
    project.write("fresh.md", "untracked");

    let out = project.ckpt(&["ws", "status", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["vcs", "kind"]), "git");
    assert_eq!(text(&doc, &["vcs", "branch"]), "main");
    assert_eq!(get(&doc, &["vcs", "detached"]), &JsonValue::Bool(false));
    assert_eq!(text(&doc, &["vcs", "head"]).len(), 40);
    assert_eq!(int(&doc, &["vcs", "modified"]), 1);
    assert_eq!(int(&doc, &["vcs", "untracked"]), 1);
    assert_eq!(int(&doc, &["vcs", "unpushed"]), 1);
    assert_eq!(get(&doc, &["vcs", "in_progress"]), &JsonValue::Null);
    assert_eq!(int(&doc, &["classes", "vcs_tracked", "files"]), 1);
    assert_eq!(int(&doc, &["classes", "project_data", "files"]), 2);

    let human = project.ckpt(&["ws", "status"]);
    assert!(
        human.stdout.contains("git main @ ")
            && human.stdout.contains("1 modified, 1 untracked, 1 unpushed"),
        "{}",
        human.stdout
    );

    // A detached HEAD is said so.
    git(project.path(), &["checkout", "-q", "--detach", "HEAD"]);
    let doc = json(&project.ckpt(&["ws", "status", "--json"]));
    assert_eq!(get(&doc, &["vcs", "detached"]), &JsonValue::Bool(true));
    assert_eq!(get(&doc, &["vcs", "branch"]), &JsonValue::Null);
}

#[cfg(unix)]
#[test]
fn an_unreadable_path_exits_three_and_is_named() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new("cannot-tell");
    project.write("ok.txt", "ok");
    project.write("locked/inside.txt", "x");
    let locked = project.path().join("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&locked).is_ok() {
        return; // privileges that ignore permission bits (root)
    }
    let out = project.ckpt(&["ws", "status", "--json"]);
    assert_eq!(out.code, 3, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["verdict"]), "cannot_tell");
    assert_eq!(int(&doc, &["classes", "cannot_tell", "count"]), 1);
    let first = &get(&doc, &["classes", "cannot_tell", "paths"])
        .as_array()
        .unwrap()[0];
    assert_eq!(text(first, &["path"]), "locked");
    assert_eq!(text(first, &["code"]), "EACCES");

    let human = project.ckpt(&["ws", "status"]);
    assert_eq!(human.code, 3);
    assert!(human.stdout.contains("CANNOT TELL"), "{}", human.stdout);
    assert!(human.stdout.contains("locked (EACCES)"), "{}", human.stdout);
}

#[test]
fn a_missing_root_is_refused() {
    let project = Project::new("missing-root");
    let out = project.ckpt(&["ws", "status", "does-not-exist"]);
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(!out.stderr.is_empty(), "a refusal says why");
}

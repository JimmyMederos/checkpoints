//! Project discovery is useful before the first save. The only writes
//! belong to the per-user catalog, even when the input is a linked tree.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::JsonValue;
use checkpoint_testdir::TestDir;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use ws_sandbox::{get, git, int, snapshot, text, BIN};

fn repo(base: &Path, name: &str) -> PathBuf {
    let dir = base.join(name);
    fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["commit", "-qm", "start", "--allow-empty"]);
    dir
}

fn command(base: &Path) -> Command {
    let mut c = Command::new(BIN);
    c.current_dir(base)
        .env("HOME", base)
        .env("XDG_STATE_HOME", base.join("state"))
        .args(["projects", "--json"]);
    c
}

fn run(base: &Path, args: &[&str], code: i32) -> JsonValue {
    let out = command(base).args(args).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    checkpoint_format::parse_json_bytes(&out.stdout).unwrap()
}

fn rows(doc: &JsonValue) -> &[JsonValue] {
    get(doc, &["projects"]).as_array().unwrap()
}

#[test]
fn one_registration_by_linked_tree_or_subdirectory_and_no_project_changes() {
    let base = TestDir::new("projects-linked");
    let main = repo(&base, "an app");
    git(&main, &["worktree", "add", "--detach", "../agent"]);
    let agent = base.join("agent");
    fs::create_dir(agent.join("src")).unwrap();
    fs::write(agent.join(".env"), "ignored settings").unwrap();
    symlink(&main, base.join("alias")).unwrap();
    let before = (snapshot(&main), snapshot(&agent));
    assert!(rows(&run(&base, &[], 0)).is_empty());
    assert!(!base.join("state").exists());
    let added = run(&base, &["add", "agent/src", "an app", "alias"], 0);
    assert_eq!(int(&added, &["changed"]), 1);
    assert_eq!(text(&rows(&added)[0], &["path"]), main.to_str().unwrap());
    let dir = base.join("state/ckpt");
    let file = dir.join("projects.json");
    let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&file), 0o600);
    let bytes = fs::read(&file).unwrap();
    assert_eq!(int(&run(&base, &["add", "agent"], 0), &["changed"]), 0);
    let listed = run(&base, &["list"], 0);
    assert_eq!(rows(&listed), rows(&added));
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert_eq!(int(&run(&base, &["remove", "agent"], 0), &["changed"]), 1);
    assert!(rows(&run(&base, &[], 0)).is_empty());
    assert_eq!((snapshot(&main), snapshot(&agent)), before);
    assert!(!main.join(".checkpoints").exists());
    assert!(!agent.join(".checkpoint-workspace").exists());
}

#[test]
fn changing_a_registered_path_cannot_rebind_the_project() {
    let base = TestDir::new("projects-change");
    let first = repo(&base, "first");
    let second = repo(&base, "second");
    run(&base, &["add", "first", "second"], 0);
    fs::rename(&first, base.join("old")).unwrap();
    repo(&base, "first");
    let report = run(&base, &["list"], 3);
    assert!(text(&rows(&report)[0], &["error"]).contains("changed"));
    assert!(get(&rows(&report)[1], &["error"]).is_null());
    assert_eq!(
        text(&run(&base, &["add", "first"], 1), &["code"]),
        "projects/changed"
    );
    fs::rename(&second, base.join("offline")).unwrap();
    assert_eq!(
        int(&run(&base, &["remove", "second", "first"], 0), &["changed"]),
        2
    );
    assert!(rows(&run(&base, &[], 0)).is_empty());
    assert_eq!(int(&run(&base, &["add", "first"], 0), &["changed"]), 1);
}

#[test]
fn an_invalid_batch_is_atomic_and_damaged_catalogs_are_preserved() {
    let base = TestDir::new("projects-invalid");
    repo(&base, "first");
    repo(&base, "second");
    run(&base, &["add", "first"], 0);
    let file = base.join("state/ckpt/projects.json");
    let before = fs::read(&file).unwrap();
    assert_eq!(
        text(&run(&base, &["add", "second", "."], 1), &["code"]),
        "projects/no-project"
    );
    assert_eq!(fs::read(&file).unwrap(), before);
    for bytes in [
        r#"{"schema":99,"projects":[]}"#,
        r#"{"schema":1,"projects":[{}]}"#,
        "incomplete",
    ] {
        fs::write(&file, bytes).unwrap();
        assert_eq!(
            text(&run(&base, &["add", "second"], 1), &["code"]),
            "projects/invalid-catalog"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), bytes);
    }
}

#[test]
fn concurrent_adds_serialize_on_the_catalog_directory() {
    let base = TestDir::new("projects-concurrent");
    let names: Vec<_> = (0..6).map(|i| format!("project-{i}")).collect();
    for name in &names {
        repo(&base, name);
    }
    let children: Vec<_> = names
        .iter()
        .map(|name| {
            command(&base)
                .args(["add", name])
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(rows(&run(&base, &[], 0)).len(), names.len());
}

#[test]
fn the_home_fallback_ignores_relative_state_paths_and_never_follows_catalog_links() {
    let base = TestDir::new("projects-fallback");
    repo(&base, "first");
    let add = || {
        command(&base)
            .env("XDG_STATE_HOME", "relative")
            .args(["add", "first"])
            .output()
            .unwrap()
            .status
    };
    assert!(add().success());
    assert!(!base.join("relative").exists());
    let dir = base.join(".local/state/ckpt");
    let file = dir.join("projects.json");
    fs::rename(&file, base.join("original")).unwrap();
    symlink(base.join("original"), &file).unwrap();
    assert!(!add().success());
    assert!(file.is_symlink());
    fs::remove_file(&file).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!add().success());
    assert!(!file.exists());
}

#[test]
fn removing_a_stale_nested_project_never_forgets_the_enclosing_repository() {
    let base = TestDir::new("projects-nested");
    let outer = repo(&base, "outer");
    let inner = repo(&outer, "inner");
    run(&base, &["add", "outer", "outer/inner"], 0);
    fs::rename(inner.join(".git"), base.join("old-git")).unwrap();
    let removed = run(&base, &["remove", "outer/inner"], 0);
    assert_eq!(text(&rows(&removed)[0], &["path"]), inner.to_str().unwrap());
    let left = run(&base, &["list"], 0);
    assert_eq!(text(&rows(&left)[0], &["path"]), outer.to_str().unwrap());
}

#[test]
fn the_catalog_directory_cannot_be_a_symlink_into_a_worktree() {
    let base = TestDir::new("projects-redirect");
    let project = repo(&base, "repo");
    fs::set_permissions(&project, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(base.join("state")).unwrap();
    symlink(&project, base.join("state/ckpt")).unwrap();
    let before = snapshot(&project);
    run(&base, &["add", "repo"], 1);
    assert_eq!(snapshot(&project), before);
}

#[test]
fn a_missing_state_directory_and_an_empty_path_cannot_register_or_forget_anything() {
    let base = TestDir::new("projects-paths");
    let project = repo(&base, "app");
    let no_home = |args: &[&str]| {
        command(&project)
            .env_remove("HOME")
            .env_remove("XDG_STATE_HOME")
            .args(args)
            .output()
            .unwrap()
    };
    assert!(no_home(&["list"]).status.success());
    let refused = no_home(&["add", "."]);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(
        text(
            &checkpoint_format::parse_json_bytes(&refused.stdout).unwrap(),
            &["code"]
        ),
        "projects/no-state-dir"
    );
    run(&base, &["add", "app"], 0);
    let result = command(&base)
        .current_dir(&project)
        .args(["remove", ""])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert_eq!(rows(&run(&base, &[], 0)).len(), 1);
}

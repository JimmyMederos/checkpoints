//! The only surviving copy of an action may be in account state.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::Path;

use checkpoint_format::JsonValue;
use ws_sandbox::{get, git, json, text, Out, Sandbox};

/// Always invoke from outside the project so history and recovery work
/// identically even after its whole directory has disappeared.
fn action(world: &Sandbox, root: &Path, args: &[&str]) -> Out {
    let result = world
        .command(&["action", "--json", "--root", root.to_str().unwrap()])
        .args(args)
        .current_dir(&world.0)
        .env("XDG_STATE_HOME", world.0.join("state"))
        .env_remove("CKPT_AGENT_SESSION")
        .output()
        .unwrap();
    Out {
        code: result.status.code().unwrap_or(-1),
        stdout: String::from_utf8(result.stdout).unwrap(),
        stderr: String::from_utf8(result.stderr).unwrap(),
    }
}

fn success(world: &Sandbox, root: &Path, args: &[&str]) -> JsonValue {
    let out = action(world, root, args);
    assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
    json(&out)
}

#[test]
fn recover_untracked_work_after_git_clean_then_removal_of_the_whole_project() {
    let world = Sandbox::bare("action-gone");
    let root = world.0.join("app");
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("draft"), "first draft").unwrap();
    let run = success(
        &world,
        &root,
        &["run", "--", "sh", "-c", "printf revised > draft"],
    );
    let id = text(&run, &["id"]);
    assert!(!root.join(".checkpoints").exists());
    assert!(!root.join(".ckptignore").exists());
    git(&root, &["clean", "-fdx"]);
    assert!(!root.join("draft").exists());
    let recover = |side, target| ["recover", id, side, "--into", target];
    success(&world, &root, &recover("before", "first"));
    assert_eq!(
        fs::read(world.0.join("first/draft")).unwrap(),
        b"first draft"
    );
    assert!(!world.0.join("first/.git").exists());
    fs::remove_dir_all(&root).unwrap();
    let history = success(&world, &root.join(""), &["history"]);
    let rows = get(&history, &["actions"]).as_array().unwrap();
    assert_eq!(text(&rows[0], &["id"]), id);
    assert_ne!(action(&world, &root, &recover("after", "app")).code, 0);
    success(&world, &root, &recover("after", "second"));
    assert_eq!(fs::read(world.0.join("second/draft")).unwrap(), b"revised");
    assert!(!root.exists());

    fs::create_dir(&root).unwrap();
    fs::write(root.join("draft"), "unrelated").unwrap();
    let denied = action(&world, &root, &["run", "--", "sh", "-c", "rm draft"]);
    assert_ne!(denied.code, 0);
    assert_eq!(fs::read(root.join("draft")).unwrap(), b"unrelated");
    success(&world, &root, &recover("before", "third"));
    assert_eq!(
        fs::read(world.0.join("third/draft")).unwrap(),
        b"first draft"
    );
}

#[test]
fn an_existing_project_store_is_neither_the_action_store_nor_part_of_its_saves() {
    let world = Sandbox::new("action-local");
    let root = world.project();
    let local = root.join(".checkpoints");
    let heads = fs::read_dir(local.join("records")).unwrap().count();
    let config = fs::read(local.join("store.json")).unwrap();
    fs::write(local.join("private"), "store only").unwrap();
    fs::write(root.join("draft"), "first").unwrap();
    let run = success(
        &world,
        &root,
        &["run", "--", "sh", "-c", "printf second > draft"],
    );
    assert_eq!(fs::read(local.join("store.json")).unwrap(), config);
    assert_eq!(fs::read_dir(local.join("records")).unwrap().count(), heads);
    fs::remove_dir_all(local).unwrap();
    for (side, expected) in [("before", "first"), ("after", "second")] {
        let id = text(&run, &["id"]);
        success(&world, &root, &["recover", id, side, "--into", side]);
        let restored = world.0.join(side);
        assert!(!restored.join(".checkpoints").exists());
        assert_eq!(
            fs::read_to_string(restored.join("draft")).unwrap(),
            expected
        );
    }
}

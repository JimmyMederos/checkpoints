//! Scheduled cleanup can never stand in for a handoff or free ignored data.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::JsonValue;
use checkpoint_fs::PlatformRootedDir;
use checkpoint_workspace::{reclaim, registry::Registry};
use std::{fs, time::Duration};
use ws_sandbox::{get, git, json, snapshot, text, Sandbox};

fn run(sb: &Sandbox, args: &[&str], codes: &[i32]) -> JsonValue {
    let state = sb.0.join("state");
    let home = sb.0.to_str().unwrap();
    let out = sb.ckpt_env(
        &[("HOME", home), ("XDG_STATE_HOME", state.to_str().unwrap())],
        &[args, &["--json"]].concat(),
    );
    assert!(
        codes.contains(&out.code),
        "{args:?} {} {}",
        out.stdout,
        out.stderr
    );
    json(&out)
}

#[test]
fn scope_and_minimum_age_are_mandatory_even_with_yes() {
    let sb = Sandbox::new("cleanup-policy-args");
    git(&sb.project(), &["init", "-qb", "main"]);
    let policy = ["cleanup", "policy", ".", "--idle", "24h", "--yes"];
    let refused = run(&sb, &policy, &[1]);
    assert_eq!(text(&refused, &["code"]), "cleanup/not-registered");
    run(&sb, &["projects", "add", "."], &[0]);
    let before = snapshot(&sb.0);
    for args in [
        &["--idle", "24h"][..],
        &["."],
        &[".", ".", "--idle", "24h"],
        &[".", "--idle", "86399s"],
        &[".", "--idle", "7d", "--handoff"],
        &[".", "--idle", "7d", "--output-only"],
        &[".", "--idle", "7d", "--archive-output"],
        &[".", "--idle", "7d", "--auto"],
    ] {
        let error = run(&sb, &[&["cleanup", "policy", "--yes"], args].concat(), &[2]);
        assert_eq!(text(&error, &["code"]), "cli/usage");
    }
    assert_eq!(before, snapshot(&sb.0));
    fs::rename(sb.project().join(".git"), sb.0.join("old")).unwrap();
    git(&sb.project(), &["init", "-qb", "main"]);
    let changed = run(&sb, &policy, &[1]);
    assert_eq!(text(&changed, &["code"]), "cleanup/not-registered");
}

#[test]
fn a_newly_changed_released_worktree_is_left_alone_even_with_yes() {
    let sb = Sandbox::new("cleanup-policy-idle");
    git(&sb.project(), &["init", "-qb", "main"]);
    git(&sb.project(), &["add", "README.md"]);
    git(&sb.project(), &["commit", "-qm", "init"]);
    git(
        &sb.project(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    git(
        &sb.project(),
        &["worktree", "add", "-qb", "topic", "../ws/linked"],
    );
    let tree = sb.ws_dir().join("linked");
    let id = sb.adopt(&tree);
    run(&sb, &["ws", "release", &id], &[0]);
    run(&sb, &["projects", "add", "."], &[0]);
    let before = snapshot(&sb.0);
    for flags in [&[][..], &["--yes"]] {
        let doc = run(
            &sb,
            &[&["cleanup", "policy", ".", "--idle", "1d"], flags].concat(),
            &[0, 3],
        );
        assert_eq!(get(&doc, &["inspected"]), &1.into());
        assert!(get(&doc, &["matches"]).as_array().unwrap().is_empty());
    }
    assert_eq!(before, snapshot(&sb.0));
    // A damaged marker makes the whole project incomplete.
    fs::write(tree.join(".checkpoint-workspace"), "damaged").unwrap();
    let doc = run(
        &sb,
        &["cleanup", "policy", ".", "--idle", "7d", "--yes"],
        &[3],
    );
    assert_eq!(get(&doc, &["incomplete"]), &true.into());
    assert!(tree.join("README.md").exists());
}

#[test]
fn excluded_data_appearing_after_the_plan_is_returned_intact() {
    let sb = Sandbox::new("cleanup-policy-late");
    let tree = sb.ws_dir().join("released");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join(".ckptignore"), "cache/\n").unwrap();
    fs::write(tree.join("main"), "important").unwrap();
    let id = sb.adopt(&tree);
    let registry = Registry::open(sb.store());
    let record = registry.set_released(&id, true).unwrap();
    let plan = reclaim::plan(
        &registry,
        record,
        &reclaim::ReclaimOptions {
            stale: true,
            ..Default::default()
        },
    )
    .unwrap();
    let config = checkpoint_store::upgrade::read_config(
        &sb.store(),
        &PlatformRootedDir::open(&sb.store()).unwrap(),
    )
    .unwrap();
    let identity = reclaim::identity_from(config.project_id(), config.root_id());
    let stale = reclaim::StaleOptions {
        released_only: true,
        idle: Duration::ZERO,
        sudo_scan: false,
        grace: Duration::from_secs(86400),
    };
    fs::create_dir(tree.join("cache")).unwrap();
    fs::write(tree.join("cache/note"), "late work").unwrap();
    let err = reclaim::quarantine_clean(&registry, &identity, plan, &stale).unwrap_err();
    assert_eq!(err.code, "ws/stale-changed", "{err:?}");
    assert!(err.message.contains("excluded output appeared"), "{err:?}");
    assert_eq!(fs::read(tree.join("cache/note")).unwrap(), b"late work");
    assert_eq!(registry.resolve(&id).unwrap().state, "ready");
}

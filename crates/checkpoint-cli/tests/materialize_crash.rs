//! Real-process kill proofs for `ckpt materialize`.
//!
//! Every crash seam in `checkpoint_format::seam::FRESH_TREE_CRASH_POINTS` is
//! armed in a child `ckpt` (`CHECKPOINT_ALLOW_CRASH_POINTS=1` plus
//! `CHECKPOINT_CRASH_AT=<seam>`), which is killed at that exact boundary. Then
//! a cold look: before the rename the target does not exist and the only
//! thing left is one `.ckpt-materialize-*` staging directory, which a new
//! run ignores and which can simply be removed; after it the whole tree is at
//! the target and the staging directory is empty. Never part of a tree at
//! the target. The executed set is asserted equal to the declared slice.
#![cfg(target_os = "linux")]

#[path = "cli/materialize_support.rs"]
mod support;

use std::fs;
use std::sync::Mutex;

use support::{names, snapshot, World};

static PROVEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn kill_at(world: &World, seam: &str, target: &std::path::Path) -> support::Out {
    let output = world
        .command(&["materialize", "main", &target.to_string_lossy()])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", seam)
        .output()
        .unwrap();
    let out = support::Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    assert!(!output.status.success(), "{seam}: the run must die");
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {seam}")),
        "{seam}: {}",
        out.all()
    );
    PROVEN.lock().unwrap().push(seam.to_string());
    out
}

fn staging(world: &World) -> Vec<String> {
    names(&world.out())
        .into_iter()
        .filter(|n| n.starts_with(".ckpt-materialize-"))
        .collect()
}

fn before_the_rename(seam: &str) {
    let world = World::new("crash-before");
    let target = world.out().join("tree");
    kill_at(&world, seam, &target);
    assert!(!target.exists(), "{seam}: no target before the rename");
    let left = staging(&world);
    assert_eq!(left.len(), 1, "{seam}: one staging directory: {left:?}");
    assert_eq!(names(&world.out()), left, "{seam}: nothing else");
    // A new run is not confused by it, and it can simply be removed.
    let out = world.run(&["materialize", "main", &target.to_string_lossy()]);
    assert_eq!(out.code, 0, "{seam}: {}", out.all());
    assert_eq!(snapshot(&target), world.expected(), "{seam}");
    fs::remove_dir_all(world.out().join(&left[0])).unwrap();
    assert_eq!(names(&world.out()), vec!["tree"]);
}

fn after_the_rename(seam: &str) {
    let world = World::new("crash-after");
    let target = world.out().join("tree");
    kill_at(&world, seam, &target);
    assert_eq!(
        snapshot(&target),
        world.expected(),
        "the whole tree is placed"
    );
    let left = staging(&world);
    assert_eq!(left.len(), 1);
    assert!(names(&world.out().join(&left[0])).is_empty(), "empty");
    // Running again refuses: the tree is there.
    let out = world.run(&["materialize", "main", &target.to_string_lossy()]);
    assert_eq!(out.code, 1, "{}", out.all());
}

/// Every declared seam, killed here, and nothing else.
#[test]
fn every_fresh_tree_crash_seam_leaves_no_target_or_the_whole_tree() {
    for seam in checkpoint_format::seam::FRESH_TREE_CRASH_POINTS {
        match *seam {
            "fresh-tree:mid-write" | "fresh-tree:written-unplaced" => before_the_rename(seam),
            "fresh-tree:placed-staging-left" => after_the_rename(seam),
            other => panic!("no kill proof for {other}"),
        }
    }
    let mut proven = PROVEN.lock().unwrap().clone();
    proven.sort();
    let mut declared: Vec<String> = checkpoint_format::seam::FRESH_TREE_CRASH_POINTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    declared.sort();
    assert_eq!(
        proven, declared,
        "executed kill proofs == FRESH_TREE_CRASH_POINTS"
    );
}

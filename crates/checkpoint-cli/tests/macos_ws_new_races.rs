//! Fresh Git checkout on APFS: what a run holds is checked at its name, and
//! a directory swapped, linked or mounted in its place receives nothing.
#![cfg(target_os = "macos")]
#![allow(dead_code)] // The shared support also serves the other targets.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;

mod macos_support;
mod macos_ws_support;
use macos_support::{listing, one_image_test_at_a_time};
use macos_ws_support::{attach, entries, field, git, image, json, only_entry, paused, Repo};

const PRIVATE_MADE: &str = "ws-new:darwin-private-made";
const BEFORE_CHECKOUT: &str = "ws-new:darwin-before-checkout";
const STAGED: &str = "ws-new:darwin-staged-before-publication";

fn new_at(target: &std::path::Path) -> Vec<String> {
    [
        "ws",
        "new",
        "agent",
        "--path",
        target.to_str().unwrap(),
        "--detach",
        "--json",
    ]
    .map(String::from)
    .to_vec()
}

fn run_paused(repo: &Repo, args: &[String], seam: &str, change: impl FnOnce()) {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = paused(repo, &args, seam, change);
    let doc = json(&out, 1);
    assert_eq!(
        field(&doc, "code").as_str(),
        Some("ws/new-staging-changed"),
        "{}{}",
        out.stdout,
        out.stderr
    );
}

/// Nothing was published or placed, and the run keeps its name.
fn assert_unpublished(repo: &Repo, target: &std::path::Path) {
    assert!(fs::symlink_metadata(target).is_err());
    assert_eq!(
        entries(&repo.project.join(".git/worktrees")),
        Vec::<String>::new()
    );
    assert_eq!(repo.record("agent").state, "creating");
}

#[test]
fn a_link_put_in_place_of_the_staged_tree_or_registration_is_never_published() {
    for (tag, tree) in [("ws-new-tree-link", true), ("ws-new-private-link", false)] {
        let repo = Repo::new(tag);
        let target = repo.scratch.0.join("target");
        let moved = repo.scratch.0.join("moved");
        // The link leads to the directory ckpt holds, so a check that
        // follows links would pass and the rename would publish the link.
        run_paused(&repo, &new_at(&target), STAGED, || {
            let at = if tree {
                PathBuf::from(repo.record("agent").create.unwrap().staging.unwrap()).join("tree")
            } else {
                only_entry(&repo.project.join(".git/ckpt-staging"))
            };
            fs::rename(&at, &moved).unwrap();
            symlink(&moved, &at).unwrap();
        });
        assert_unpublished(&repo, &target);
        if tree {
            assert!(!moved.join(".git").exists());
        }
    }
}

#[test]
fn a_registration_replaced_before_it_is_written_receives_nothing() {
    let repo = Repo::new("ws-new-private-swap");
    let target = repo.scratch.0.join("target");
    let mut substitute = None;
    run_paused(&repo, &new_at(&target), PRIVATE_MADE, || {
        let at = only_entry(&repo.project.join(".git/ckpt-staging"));
        fs::rename(&at, repo.scratch.0.join("moved")).unwrap();
        fs::create_dir(&at).unwrap();
        substitute = Some(at);
    });
    assert_eq!(listing(&substitute.unwrap()), Vec::new());
    assert_unpublished(&repo, &target);
}

#[test]
fn a_tree_replaced_before_checkout_receives_no_files() {
    let repo = Repo::new("ws-new-checkout-link");
    let target = repo.scratch.0.join("target");
    let outside = repo.scratch.0.join("outside");
    fs::create_dir(&outside).unwrap();
    run_paused(&repo, &new_at(&target), BEFORE_CHECKOUT, || {
        let at = PathBuf::from(repo.record("agent").create.unwrap().staging.unwrap()).join("tree");
        fs::rename(&at, repo.scratch.0.join("moved")).unwrap();
        symlink(&outside, &at).unwrap();
    });
    assert_eq!(listing(&outside), Vec::new());
    assert_unpublished(&repo, &target);

    if std::env::var("CKPT_TEST_HDIUTIL").as_deref() != Ok("1") {
        println!("SKIPPED the exFAT half: set CKPT_TEST_HDIUTIL=1");
        return;
    }
    // A volume with another case rule, or none git can be told, mounted at
    // the tree's name: git never checks out onto it.
    let _images = one_image_test_at_a_time();
    let repo = Repo::new("ws-new-checkout-mount");
    let disk = image(&repo.scratch.0, "ExFAT");
    let target = repo.scratch.0.join("target");
    let mut mounted = None;
    run_paused(&repo, &new_at(&target), BEFORE_CHECKOUT, || {
        let at = PathBuf::from(repo.record("agent").create.unwrap().staging.unwrap()).join("tree");
        fs::rename(&at, repo.scratch.0.join("moved")).unwrap();
        fs::create_dir(&at).unwrap();
        mounted = Some((attach(&disk, &at), at));
    });
    let (attached, at) = mounted.unwrap();
    assert!(!at.join("src").exists());
    drop(attached);
    assert_unpublished(&repo, &target);
}

#[test]
fn a_registration_or_staging_linked_away_before_checkout_receives_nothing() {
    // P linked to another repository's Git directory: git, given P as its
    // GIT_DIR, would read that repository's settings and rewrite its index.
    let repo = Repo::new("ws-new-checkout-private-link");
    let target = repo.scratch.0.join("target");
    // A clone holds the commit being checked out, so git, given its Git
    // directory, would get as far as rewriting its index.
    let victim = repo.scratch.0.join("victim");
    git(
        &repo.scratch.0,
        &[
            "clone",
            "-q",
            repo.project.to_str().unwrap(),
            victim.to_str().unwrap(),
        ],
    );
    let index = fs::read(victim.join(".git/index")).unwrap();
    run_paused(&repo, &new_at(&target), BEFORE_CHECKOUT, || {
        let at = only_entry(&repo.project.join(".git/ckpt-staging"));
        fs::rename(&at, repo.scratch.0.join("moved")).unwrap();
        symlink(victim.join(".git"), &at).unwrap();
    });
    assert_eq!(fs::read(victim.join(".git/index")).unwrap(), index);
    assert_unpublished(&repo, &target);

    // S linked to where it was moved: the tree below it is still the held
    // one, but the path git is given now passes through a link.
    let repo = Repo::new("ws-new-checkout-staging-link");
    let target = repo.scratch.0.join("target");
    let moved = repo.scratch.0.join("moved");
    run_paused(&repo, &new_at(&target), BEFORE_CHECKOUT, || {
        let at = PathBuf::from(repo.record("agent").create.unwrap().staging.unwrap());
        fs::rename(&at, &moved).unwrap();
        symlink(&moved, &at).unwrap();
    });
    assert_eq!(listing(&moved.join("tree")), Vec::new());
    assert_unpublished(&repo, &target);
}

#[test]
fn a_workspaces_directory_made_meanwhile_is_used_only_when_safe() {
    for (tag, mode, refused) in [
        ("ws-new-parent-race", 0o755, false),
        ("ws-new-parent-race-unsafe", 0o777, true),
    ] {
        let repo = Repo::new(tag);
        let parent = repo.scratch.0.join("project.ws");
        // Another `ws new` makes the default `.ws` directory after this
        // one planned to make it.
        let out = paused(
            &repo,
            &["ws", "new", "agent", "--detach", "--json"],
            PRIVATE_MADE,
            || {
                fs::create_dir(&parent).unwrap();
                fs::set_permissions(&parent, fs::Permissions::from_mode(mode)).unwrap();
            },
        );
        if refused {
            assert_eq!(
                field(&json(&out, 1), "code").as_str(),
                Some("ws/new-parent-unsafe")
            );
            assert_eq!(entries(&parent), Vec::<String>::new());
            assert_eq!(repo.record("agent").state, "creating");
        } else {
            json(&out, 0);
            let record = repo.record("agent");
            assert_eq!(record.state, "ready");
            assert_eq!(
                PathBuf::from(&record.path),
                parent.canonicalize().unwrap().join("slot-01")
            );
            assert!(parent.join("slot-01/.git").is_file());
        }
    }
}

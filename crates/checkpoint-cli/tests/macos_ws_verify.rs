//! Verification on both APFS case modes, through the staged manifest.
#![cfg(target_os = "macos")]
#![allow(dead_code)] // The shared support also serves fresh checkout tests.

use std::fs;
use std::os::unix::fs::symlink;

use checkpoint_fs::PlatformRootedDir;
use checkpoint_workspace::registry::TornRisk;
use checkpoint_workspace::verify::verify_tree;

mod macos_support;
mod macos_ws_support;
use macos_support::{ckpt, ok, one_image_test_at_a_time};
use macos_ws_support::{attach, field, git, git_input, image, json, paused, Repo};

fn assert_flagged(repo: &Repo) {
    let record = repo.record("agent");
    assert_eq!(record.torn_risk(), Some(TornRisk::RestartUnknown));
    assert!(record.create.unwrap().tree_verified_at.is_none());
}

#[test]
fn verify_flushes_the_apfs_tree_and_clears_restart_unknown() {
    let repo = Repo::new("ws-verify-success");
    fs::write(
        repo.project.join(".gitattributes"),
        b"*.txt text eol=crlf\n",
    )
    .unwrap();
    git(&repo.project, &["add", ".gitattributes"]);
    git(&repo.project, &["commit", "-qm", "eol"]);
    let tree = repo.create("agent");
    assert_flagged(&repo);
    let listed = json(&ok(&repo.project, &["ws", "list", "--json"]), 0);
    let row = &field(&listed, "workspaces").as_array().unwrap()[0];
    assert_eq!(field(row, "torn_risk").as_str(), Some("restart_unknown"));
    let index = git(&tree, &["rev-parse", "--git-path", "index"]);
    let index = tree.join(index.trim());
    let before = fs::read(&index).unwrap();
    let out = json(&ok(&tree, &["ws", "verify", "agent", "--json"]), 0);
    assert_eq!(field(&out, "action").as_str(), Some("verified"));
    assert_eq!(field(&out, "checked").as_int(), Some(2));
    assert_eq!(field(&out, "synced").as_int(), Some(2));
    assert_eq!(fs::read(&index).unwrap(), before);
    assert_eq!(fs::read(tree.join("src/file.txt")).unwrap(), b"first\r\n");
    let record = repo.record("agent");
    assert!(record.create.as_ref().unwrap().tree_verified_at.is_some());
    assert_eq!(record.torn_risk(), None);
    let again = json(&ok(&repo.project, &["ws", "verify", "agent", "--json"]), 0);
    assert_eq!(field(&again, "action").as_str(), Some("nothing_to_do"));
}

#[test]
fn a_torn_file_that_git_calls_clean_is_reported_and_kept() {
    let repo = Repo::new("ws-verify-tear");
    let tree = repo.create("agent");
    git(&tree, &["config", "core.trustctime", "false"]);
    // Make the stat snapshot older than the index even on Git builds
    // that only compare modification times at whole-second resolution.
    let file = tree.join("src/file.txt");
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let handle = fs::OpenOptions::new().write(true).open(&file).unwrap();
    handle.set_modified(modified).unwrap();
    git(&tree, &["update-index", "--refresh"]);
    fs::write(&file, [0; 6]).unwrap();
    handle.set_modified(modified).unwrap();
    assert_eq!(git(&tree, &["diff-files", "--name-only"]), "");

    let out = json(
        &ckpt(&repo.project, &["ws", "verify", "agent", "--json"]),
        1,
    );
    assert_eq!(field(&out, "action").as_str(), Some("differs"));
    let differs = field(&out, "differs").as_array().unwrap();
    assert_eq!(differs[0].as_str(), Some("src/file.txt"));
    assert_eq!(fs::read(file).unwrap(), [0; 6]);
    assert_flagged(&repo);
}

#[test]
fn a_changed_file_or_index_after_hashing_keeps_the_warning() {
    for (tag, index) in [
        ("ws-verify-changed-file", false),
        ("ws-verify-changed-index", true),
    ] {
        let repo = Repo::new(tag);
        let tree = repo.create("agent");
        let out = paused(
            &repo,
            &["ws", "verify", "agent", "--json"],
            "ws-verify:hashed-before-sync",
            || {
                fs::write(tree.join("src/file.txt"), b"edited while verifying\n").unwrap();
                if index {
                    git(&tree, &["add", "src/file.txt"]);
                }
            },
        );
        assert_eq!(field(&json(&out, 3), "action").as_str(), Some("changed"));
        assert_flagged(&repo);
    }
}

#[test]
fn aliases_in_an_imported_index_are_refused_even_if_git_marks_them_changed() {
    let repo = Repo::new("ws-verify-index-alias");
    let tree = repo.create("agent");
    let object = git(&tree, &["rev-parse", "HEAD:src/file.txt"]);
    let input = format!(
        "100644 {}\tCafé/one\0\
                         100644 {}\tCafe\u{301}/two\0",
        object.trim(),
        object.trim()
    );
    git_input(
        &tree,
        &["update-index", "-z", "--index-info"],
        input.as_bytes(),
    );
    let out = ckpt(&repo.project, &["ws", "verify", "agent", "--json"]);
    assert_eq!(
        field(&json(&out, 1), "code").as_str(),
        Some("ws/apfs-name-conflict")
    );
    assert_flagged(&repo);
}

#[test]
fn a_symlink_replacing_a_tracked_directory_never_receives_a_verification() {
    let repo = Repo::new("ws-verify-symlink-swap");
    let tree = repo.create("agent");
    let outside = repo.scratch.0.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file.txt"), b"first\n").unwrap();
    let out = paused(
        &repo,
        &["ws", "verify", "agent", "--json"],
        "ws-verify:listed-before-hash",
        || {
            fs::rename(tree.join("src"), repo.scratch.0.join("parked")).unwrap();
            symlink(&outside, tree.join("src")).unwrap();
        },
    );
    assert_eq!(field(&json(&out, 3), "action").as_str(), Some("changed"));
    assert_eq!(fs::read(outside.join("file.txt")).unwrap(), b"first\n");
    assert_flagged(&repo);
}

#[test]
fn a_late_mount_over_a_tracked_directory_keeps_the_warning() {
    if std::env::var("CKPT_TEST_HDIUTIL").as_deref() != Ok("1") {
        println!("SKIPPED a_late_mount_over_a_tracked_directory_keeps_the_warning: set CKPT_TEST_HDIUTIL=1");
        return;
    }
    let _images = one_image_test_at_a_time();
    let repo = Repo::new("ws-verify-mount");
    let disk = image(&repo.scratch.0, "APFS");
    let tree = repo.create("agent");
    let src = tree.join("src");
    let mut mounted = None;
    let out = paused(
        &repo,
        &["ws", "verify", "agent", "--json"],
        "ws-verify:listed-before-hash",
        || {
            fs::rename(&src, repo.scratch.0.join("parked")).unwrap();
            fs::create_dir(&src).unwrap();
            mounted = Some(attach(&disk, &src));
            fs::write(src.join("file.txt"), b"first\n").unwrap();
        },
    );
    assert_eq!(field(&json(&out, 3), "action").as_str(), Some("changed"));
    assert_eq!(fs::read(src.join("file.txt")).unwrap(), b"first\n");
    assert_flagged(&repo);
}

#[test]
fn failed_file_and_directory_barriers_keep_the_warning() {
    let repo = Repo::new("ws-verify-barrier");
    let tree = repo.create("agent");
    let root = PlatformRootedDir::open(&tree).unwrap();
    let file = root.open_regular_file("src/file.txt").unwrap().unwrap();
    let identity = checkpoint_fs::backend::file_identity(&file)
        .unwrap()
        .unwrap();
    let fail = || std::io::Error::other("injected barrier failure");
    {
        let _hook = checkpoint_fs::directory_sync_test::observe_file(move |id, _| {
            if id == identity {
                Err(fail())
            } else {
                Ok(())
            }
        });
        let err = verify_tree(&repo.registry(), &repo.record("agent")).unwrap_err();
        assert_eq!(err.code, "ws/verify-not-durable");
        assert!(err.message.contains("injected barrier failure"), "{err}");
        assert_flagged(&repo);
    }
    {
        let identity = root.open_child_root_no_xdev("src").unwrap().identity();
        let _hook = checkpoint_fs::directory_sync_test::observe(move |id| {
            if id == identity {
                Err(fail())
            } else {
                Ok(())
            }
        });
        let err = verify_tree(&repo.registry(), &repo.record("agent")).unwrap_err();
        assert_eq!(err.code, "ws/verify-not-durable");
        assert!(err.message.contains("injected barrier failure"), "{err}");
        assert_flagged(&repo);
    }
}

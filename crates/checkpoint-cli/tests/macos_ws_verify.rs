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
    // As `ws path` and `ws release`: a path selects nothing on macOS.
    let by_path = ckpt(
        &repo.project,
        &["ws", "verify", tree.to_str().unwrap(), "--json"],
    );
    assert_eq!(
        field(&json(&by_path, 1), "code").as_str(),
        Some("ws/no-such-workspace")
    );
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
        let listing = git(&tree, &["ls-files", "-s", "-v"]);
        let out = paused(
            &repo,
            &["ws", "verify", "agent", "--json"],
            "ws-verify:hashed-before-sync",
            || {
                if index {
                    // The index file is rewritten, the file and every
                    // entry Git lists stay as they were: only the index
                    // witness sees it. One of the two versions differs from
                    // the current one, so Git writes the index at least once.
                    git(&tree, &["update-index", "--index-version", "3"]);
                    git(&tree, &["update-index", "--index-version", "4"]);
                } else {
                    fs::write(tree.join("src/file.txt"), b"edited while verifying\n").unwrap();
                }
            },
        );
        assert_eq!(field(&json(&out, 3), "action").as_str(), Some("changed"));
        assert_flagged(&repo);
        if index {
            assert_eq!(git(&tree, &["ls-files", "-s", "-v"]), listing);
            assert_eq!(fs::read(tree.join("src/file.txt")).unwrap(), b"first\n");
        }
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

#[test]
fn mounts_and_other_volumes_refuse_verification() {
    if std::env::var("CKPT_TEST_HDIUTIL").as_deref() != Ok("1") {
        println!("SKIPPED mounts_and_other_volumes_refuse_verification: set CKPT_TEST_HDIUTIL=1");
        return;
    }
    let _images = one_image_test_at_a_time();
    let repo = Repo::new("ws-verify-volumes");
    let disk = image(&repo.scratch.0, "ExFAT");
    let tree = repo.create("agent");
    let refuses = |code: &str| {
        let out = ckpt(&repo.project, &["ws", "verify", "agent", "--json"]);
        assert_eq!(field(&json(&out, 1), "code").as_str(), Some(code));
        assert_flagged(&repo);
    };
    // A volume mounted inside the workspace before verification starts.
    let src = tree.join("src");
    let parked = repo.scratch.0.join("parked");
    fs::rename(&src, &parked).unwrap();
    fs::create_dir(&src).unwrap();
    let mounted = attach(&disk, &src);
    fs::write(src.join("file.txt"), b"first\n").unwrap();
    refuses("fs/mount-boundary");
    drop(mounted);
    fs::remove_dir(&src).unwrap();
    fs::rename(&parked, &src).unwrap();

    // The workspace itself on exFAT.
    let moved = repo.scratch.0.join("moved-tree");
    fs::rename(&tree, &moved).unwrap();
    fs::create_dir(&tree).unwrap();
    let mounted = attach(&disk, &tree);
    refuses("ws/unsupported-filesystem");
    drop(mounted);
    fs::remove_dir(&tree).unwrap();
    fs::rename(&moved, &tree).unwrap();

    // The store on exFAT.
    let store = repo.project.join(".checkpoints");
    let original = repo.scratch.0.join("store-before-mount");
    fs::rename(&store, &original).unwrap();
    fs::create_dir(&store).unwrap();
    let _mounted = attach(&disk, &store);
    copy_tree(&original, &store);
    refuses("store/unsupported-filesystem");
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A commit holding exactly these blobs, written without any filter.
fn commit_blobs(repo: &Repo, files: &[(&str, &[u8])]) -> String {
    let mut input = Vec::new();
    for (path, bytes) in files {
        let blob = git_input(
            &repo.project,
            &["hash-object", "-w", "--no-filters", "--stdin"],
            bytes,
        );
        input.extend_from_slice(format!("100644 {}\t{path}\0", blob.trim()).as_bytes());
    }
    git_input(
        &repo.project,
        &["update-index", "-z", "--index-info"],
        &input,
    );
    let tree = git(&repo.project, &["write-tree"]);
    git(
        &repo.project,
        &["commit-tree", tree.trim(), "-p", "HEAD", "-m", "case rule"],
    )
    .trim()
    .to_owned()
}

#[test]
fn attributes_match_under_the_workspace_volume_case_rule() {
    if std::env::var("CKPT_TEST_HDIUTIL").as_deref() != Ok("1") {
        println!(
            "SKIPPED attributes_match_under_the_workspace_volume_case_rule: set CKPT_TEST_HDIUTIL=1"
        );
        return;
    }
    let _images = one_image_test_at_a_time();
    let repo = Repo::new("ws-verify-case-rule");
    // The workspace goes on a volume with the other case rule. `*.TXT`
    // matches `src/file.txt` only where case is folded.
    let folds_on_workspace = repo.case_sensitive();
    let disk = image(
        &repo.scratch.0,
        if folds_on_workspace {
            "APFS"
        } else {
            "Case-sensitive APFS"
        },
    );
    let mount = repo.scratch.0.join("external");
    fs::create_dir(&mount).unwrap();
    let _mounted = attach(&disk, &mount);
    let parent = mount.join("parent");
    fs::create_dir(&parent).unwrap();
    git(
        &repo.project,
        &["config", "filter.upper.clean", "LC_ALL=C tr a-z A-Z"],
    );
    // The blob is what the workspace's own rule makes of the file `ws new`
    // checked out there; the Git directory's rule would make another.
    let blob: &[u8] = if folds_on_workspace {
        git(
            &repo.project,
            &["config", "filter.upper.smudge", "LC_ALL=C tr A-Z a-z"],
        );
        b"FIRST\n"
    } else {
        b"first\n"
    };
    let rev = commit_blobs(
        &repo,
        &[
            (".gitattributes", b"*.TXT filter=upper\n"),
            ("src/file.txt", blob),
        ],
    );
    let target = parent.join("agent");
    ok(
        &repo.project,
        &[
            "ws",
            "new",
            "agent",
            "--rev",
            &rev,
            "--path",
            target.to_str().unwrap(),
            "--detach",
        ],
    );
    assert_eq!(fs::read(target.join("src/file.txt")).unwrap(), b"first\n");
    let out = json(&ok(&repo.project, &["ws", "verify", "agent", "--json"]), 0);
    assert_eq!(field(&out, "action").as_str(), Some("verified"));
    // Both files hashed and synced: neither was set aside as modified, as
    // a racily clean file compared under the other rule would be.
    assert_eq!(field(&out, "checked").as_int(), Some(2));
    assert_eq!(field(&out, "synced").as_int(), Some(2));
    assert_eq!(field(&out, "modified").as_int(), Some(0));
    assert_eq!(repo.record("agent").torn_risk(), None);
}

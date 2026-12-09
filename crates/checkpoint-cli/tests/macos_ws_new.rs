//! Fresh Git checkout on both APFS case modes, through the staged manifest.
#![cfg(target_os = "macos")]
#![allow(dead_code)] // The shared support also serves the verifier target.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod macos_support;
mod macos_ws_support;
use checkpoint_workspace::registry::MARKER_FILE;
use macos_support::{ckpt, listing, ok, one_image_test_at_a_time};
use macos_ws_support::{attach, field, git, git_input, image, json, paused, Repo};

const STAGED: &str = "ws-new:darwin-staged-before-publication";

#[test]
fn default_slot_is_previewed_then_published_as_a_clean_linked_checkout() {
    let repo = Repo::new("ws-new-default");
    let expected = repo
        .scratch
        .0
        .canonicalize()
        .unwrap()
        .join("project.ws/slot-01");
    let before = listing(&repo.scratch.0);
    let preview = json(
        &ok(
            &repo.project,
            &["ws", "new", "agent", "--dry-run", "--json"],
        ),
        0,
    );
    assert_eq!(field(&preview, "method").as_str(), Some("git"));
    assert_eq!(field(&preview, "target").as_str(), expected.to_str());
    assert_eq!(listing(&repo.scratch.0), before);

    let created = ok(&repo.project, &["ws", "new", "agent"]);
    assert!(created.stdout.contains("ckpt ws verify agent"));
    let record = repo.record("agent");
    let tree = Path::new(&record.path);
    assert_eq!(tree, expected);
    assert_eq!(record.state, "ready");
    assert_eq!(record.create.as_ref().unwrap().tree_synced, Some(false));
    assert!(tree.join(MARKER_FILE).is_file());
    assert!(tree.join(".git").is_file());
    assert_eq!(git(tree, &["branch", "--show-current"]).trim(), "agent");
    assert_eq!(git(tree, &["status", "--porcelain"]), "");
    assert_eq!(fs::read(tree.join("src/file.txt")).unwrap(), b"first\n");
    let admin = git(tree, &["rev-parse", "--absolute-git-dir"]);
    assert!(!Path::new(admin.trim()).join("locked").exists());
    assert_eq!(fs::read_dir(tree.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn explicit_path_branch_revision_and_detached_checkout_apply_git_conversions() {
    let repo = Repo::new("ws-new-modes");
    let first = git(&repo.project, &["rev-parse", "HEAD"]);
    fs::write(
        repo.project.join(".gitattributes"),
        b"*.txt text eol=crlf\n",
    )
    .unwrap();
    fs::write(repo.project.join("src/file.txt"), b"second\n").unwrap();
    git(&repo.project, &["add", ".gitattributes", "src"]);
    git(&repo.project, &["commit", "-qm", "second"]);
    for (name, tail, branch, bytes) in [
        (
            "branched",
            &["--branch", "agents/feature", "--rev", "HEAD~1"][..],
            "agents/feature",
            &b"first\n"[..],
        ),
        (
            "detached",
            &["--detach", "--threads", "2"][..],
            "",
            &b"second\r\n"[..],
        ),
    ] {
        let path = repo.scratch.0.join(name);
        let mut args = vec![
            "ws",
            "new",
            name,
            "--path",
            path.to_str().unwrap(),
            "--json",
        ];
        args.extend_from_slice(tail);
        let doc = json(&ok(&repo.project, &args), 0);
        let tree = PathBuf::from(repo.record(name).path);
        assert_eq!(tree, path.canonicalize().unwrap());
        assert_eq!(fs::read(tree.join("src/file.txt")).unwrap(), bytes);
        assert_eq!(git(&tree, &["branch", "--show-current"]).trim(), branch);
        assert_eq!(git(&tree, &["status", "--porcelain"]), "");
        if !branch.is_empty() {
            assert_eq!(field(&doc, "commit").as_str(), Some(first.trim()));
        }
    }
}

fn commit_with_paths(repo: &Repo, paths: &[&str]) -> String {
    let object = git(&repo.project, &["rev-parse", "HEAD:src/file.txt"]);
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(format!("100644 {}\t{path}\0", object.trim()).as_bytes());
    }
    git_input(
        &repo.project,
        &[
            "-c",
            "core.ignorecase=false",
            "update-index",
            "-z",
            "--index-info",
        ],
        &input,
    );
    let tree = git(&repo.project, &["write-tree"]);
    git(
        &repo.project,
        &["commit-tree", tree.trim(), "-m", "name fixture"],
    )
    .trim()
    .to_owned()
}

fn refuse_untouched(repo: &Repo, args: &[&str], code: &str) {
    let before = listing(&repo.scratch.0);
    let out = ckpt(&repo.project, args);
    assert_eq!(field(&json(&out, 1), "code").as_str(), Some(code));
    assert_eq!(listing(&repo.scratch.0), before);
    assert!(repo.registry().list().unwrap().records.is_empty());
}

#[test]
fn a_case_pair_in_implicit_directories_uses_the_destination_case_rule() {
    let repo = Repo::new("ws-new-case");
    let rev = commit_with_paths(&repo, &["Dir/first", "dir/second"]);
    let args = ["ws", "new", "agent", "--rev", &rev, "--detach", "--json"];
    if repo.case_sensitive() {
        ok(&repo.project, &args);
        let record = repo.record("agent");
        let root = Path::new(&record.path);
        assert_eq!(fs::read(root.join("Dir/first")).unwrap(), b"first\n");
        assert_eq!(fs::read(root.join("dir/second")).unwrap(), b"first\n");
        assert!(!root.join("dir/first").exists());
    } else {
        refuse_untouched(&repo, &args, "ws/apfs-name-conflict");
    }
}

#[test]
fn canonical_and_reserved_aliases_refuse_before_intent_and_in_preview() {
    for (tag, paths) in [
        ("ws-new-canonical", &["Café/one", "Cafe\u{301}/two"][..]),
        ("ws-new-reserved", &[".checkpoint-workspace/child"][..]),
    ] {
        let repo = Repo::new(tag);
        let rev = commit_with_paths(&repo, paths);
        for preview in [false, true] {
            let mut args = vec!["ws", "new", "agent", "--rev", &rev, "--detach", "--json"];
            if preview {
                args.push("--dry-run");
            }
            refuse_untouched(&repo, &args, "ws/apfs-name-conflict");
        }
    }
}

#[test]
fn canonical_branch_aliases_follow_git_admin_volume_even_for_packed_refs() {
    let repo = Repo::new("ws-new-packed");
    git(&repo.project, &["branch", "Café/old"]);
    git(&repo.project, &["pack-refs", "--all"]);
    refuse_untouched(
        &repo,
        &[
            "ws",
            "new",
            "agent",
            "--branch",
            "Cafe\u{301}/new",
            "--json",
        ],
        "ws/apfs-name-conflict",
    );
}

#[test]
fn each_non_apfs_write_root_refuses_before_intent() {
    if std::env::var("CKPT_TEST_HDIUTIL").as_deref() != Ok("1") {
        println!("SKIPPED each_non_apfs_write_root_refuses_before_intent: set CKPT_TEST_HDIUTIL=1");
        return;
    }
    let _images = one_image_test_at_a_time();
    let repo = Repo::new("ws-new-exfat");
    let disk = image(&repo.scratch.0, "ExFAT");
    let mount = repo.scratch.0.join("external");
    fs::create_dir(&mount).unwrap();
    let mounted = attach(&disk, &mount);
    let target = mount.join("target");
    // The volume is compared separately from the APFS project, store and admin.
    for preview in [false, true] {
        let mut args = vec![
            "ws",
            "new",
            "agent",
            "--path",
            target.to_str().unwrap(),
            "--json",
        ];
        if preview {
            args.push("--dry-run");
        }
        let out = ckpt(&repo.project, &args);
        assert_eq!(
            field(&json(&out, 1), "code").as_str(),
            Some("ws/unsupported-filesystem")
        );
        assert!(!target.exists());
        assert!(repo.registry().list().unwrap().records.is_empty());
    }

    let external_git = mount.join("git");
    let separate = Repo::on("ws-new-exfat-admin", Some(&external_git));
    let before = listing(&external_git);
    refuse_untouched(
        &separate,
        &["ws", "new", "agent", "--json"],
        "ws/unsupported-filesystem",
    );
    assert_eq!(listing(&external_git), before);
    drop(mounted);

    let store = repo.project.join(".checkpoints");
    let original = repo.scratch.0.join("store-before-mount");
    fs::rename(&store, &original).unwrap();
    fs::create_dir(&store).unwrap();
    let _mounted = attach(&disk, &store);
    copy_tree(&original, &store);
    let before = listing(&store);
    let out = ckpt(&repo.project, &["ws", "new", "agent", "--detach", "--json"]);
    assert_eq!(
        field(&json(&out, 1), "code").as_str(),
        Some("store/unsupported-filesystem")
    );
    assert_eq!(listing(&store), before);
    assert!(!repo.scratch.0.join("project.ws").exists());
}

fn copy_tree(from: &Path, to: &Path) {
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

#[test]
fn separate_apfs_destination_uses_its_own_case_policy() {
    if std::env::var("CKPT_TEST_HDIUTIL").as_deref() != Ok("1") {
        println!(
            "SKIPPED separate_apfs_destination_uses_its_own_case_policy: set CKPT_TEST_HDIUTIL=1"
        );
        return;
    }
    let _images = one_image_test_at_a_time();
    let repo = Repo::new("ws-new-cross-volume");
    let sensitive = !repo.case_sensitive();
    let disk = image(
        &repo.scratch.0,
        if sensitive {
            "Case-sensitive APFS"
        } else {
            "APFS"
        },
    );
    let mount = repo.scratch.0.join("external");
    fs::create_dir(&mount).unwrap();
    let _mounted = attach(&disk, &mount);
    let parent = mount.join("parent");
    fs::create_dir(&parent).unwrap();
    let target = parent.join("target");
    let rev = commit_with_paths(&repo, &["Dir/first", "dir/second"]);
    let args = [
        "ws",
        "new",
        "agent",
        "--rev",
        &rev,
        "--path",
        target.to_str().unwrap(),
        "--detach",
        "--json",
    ];
    if sensitive {
        ok(&repo.project, &args);
        assert!(target.join("Dir/first").is_file());
        assert!(target.join("dir/second").is_file());
        assert!(!target.join("dir/first").exists());
    } else {
        let out = ckpt(&repo.project, &args);
        assert_eq!(
            field(&json(&out, 1), "code").as_str(),
            Some("ws/apfs-name-conflict")
        );
        assert!(!target.exists());
        assert!(repo.registry().list().unwrap().records.is_empty());
    }
}

#[test]
fn an_occupied_target_after_checkout_is_preserved() {
    assert_eq!(
        checkpoint_format::seam::DARWIN_WS_NEW_PAUSE_POINTS,
        &[STAGED]
    );
    let repo = Repo::new("ws-new-target-race");
    let target = repo.scratch.0.join("target");
    let out = paused(
        &repo,
        &[
            "ws",
            "new",
            "agent",
            "--path",
            target.to_str().unwrap(),
            "--detach",
            "--json",
        ],
        STAGED,
        || {
            fs::create_dir(&target).unwrap();
            fs::write(target.join("owner"), b"another writer").unwrap();
        },
    );
    assert_eq!(
        field(&json(&out, 1), "code").as_str(),
        Some("ws/new-target-exists")
    );
    assert_eq!(
        listing(&target),
        [("owner".into(), b"another writer".to_vec())]
    );
    assert_eq!(repo.record("agent").state, "creating");
}

#[test]
fn a_late_mount_over_staging_or_admin_stops_publication() {
    if std::env::var("CKPT_TEST_HDIUTIL").as_deref() != Ok("1") {
        println!(
            "SKIPPED a_late_mount_over_staging_or_admin_stops_publication: set CKPT_TEST_HDIUTIL=1"
        );
        return;
    }
    let _images = one_image_test_at_a_time();
    for (tag, staging) in [
        ("ws-new-staging-mount", true),
        ("ws-new-admin-mount", false),
    ] {
        let repo = Repo::new(tag);
        let disk = image(&repo.scratch.0, "APFS");
        let target = repo.scratch.0.join("target");
        let admin = repo.project.join(".git/worktrees");
        fs::create_dir(&admin).unwrap();
        let mut mounted = None;
        let out = paused(
            &repo,
            &[
                "ws",
                "new",
                "agent",
                "--path",
                target.to_str().unwrap(),
                "--detach",
            ],
            STAGED,
            || {
                let mount = if staging {
                    let path = PathBuf::from(repo.record("agent").create.unwrap().staging.unwrap());
                    fs::rename(&path, repo.scratch.0.join("parked")).unwrap();
                    fs::create_dir(&path).unwrap();
                    path
                } else {
                    admin.clone()
                };
                let attach = attach(&disk, &mount);
                fs::write(mount.join("sentinel"), b"other volume").unwrap();
                mounted = Some((attach, mount));
            },
        );
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        let (_, mount) = mounted.as_ref().unwrap();
        assert_eq!(fs::read(mount.join("sentinel")).unwrap(), b"other volume");
        assert!(!target.exists());
        assert_eq!(repo.record("agent").state, "creating");
    }
}

#[test]
fn a_kill_with_private_checkout_preserves_artifacts_and_gives_supported_advice() {
    let repo = Repo::new("ws-new-interrupted");
    let out = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(&repo.project)
        .args(["ws", "new", "agent", "--detach"])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "ws-new:staged-private")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("CRASH-POINT ws-new:staged-private"));
    let record = repo.record("agent");
    assert_eq!(record.state, "creating");
    let create = record.create.unwrap();
    assert!(Path::new(&create.staging.unwrap())
        .join("tree/src/file.txt")
        .is_file());
    assert!(Path::new(&create.register.unwrap().private)
        .join("index")
        .is_file());
    assert!(!Path::new(&record.path).exists());
    let retry = ckpt(&repo.project, &["ws", "new", "agent", "--detach"]);
    assert_eq!(retry.code, 1);
    assert!(
        retry.stderr.contains("use another workspace name"),
        "{}",
        retry.stderr
    );
    assert!(!retry.stderr.contains("--continue") && !retry.stderr.contains("--abandon"));
}

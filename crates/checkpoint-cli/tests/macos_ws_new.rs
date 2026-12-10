//! Fresh Git checkout on both APFS case modes, through the staged manifest.
#![cfg(target_os = "macos")]
#![allow(dead_code)] // The shared support also serves the verifier target.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

mod macos_support;
mod macos_ws_support;
use checkpoint_workspace::registry::MARKER_FILE;
use macos_support::{ckpt, listing, ok, one_image_test_at_a_time};
use macos_ws_support::{attach, entries, field, git, git_input, image, json, paused, Repo};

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
            // Let Git hold names that alias `.git` on HFS+ or NTFS, as an
            // index imported from elsewhere might.
            "-c",
            "core.protectHFS=false",
            "-c",
            "core.protectNTFS=false",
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
        // APFS ignores default-ignorable code points in names.
        ("ws-new-ignorable", &["Dir\u{200B}x/one", "Dirx/two"][..]),
        ("ws-new-dotgit", &["sub/.g\u{200C}it/config"][..]),
        ("ws-new-gitfile", &[".git.ckpt\u{200D}-new"][..]),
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
fn an_occupied_target_after_checkout_is_preserved_and_not_retried() {
    assert!(checkpoint_format::seam::DARWIN_WS_NEW_PAUSE_POINTS.contains(&STAGED));
    let repo = Repo::new("ws-new-target-race");
    let mut target = None;
    // The default slot: a target taken after intent is not the slot race a
    // new plan retries with the next slot.
    let out = paused(
        &repo,
        &["ws", "new", "agent", "--detach", "--json"],
        STAGED,
        || {
            let path = PathBuf::from(repo.record("agent").path);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("owner"), b"another writer").unwrap();
            target = Some(path);
        },
    );
    assert_eq!(
        field(&json(&out, 1), "code").as_str(),
        Some("ws/new-placing-blocked")
    );
    let target = target.unwrap();
    assert_eq!(
        listing(&target),
        [("owner".into(), b"another writer".to_vec())]
    );
    assert_eq!(repo.record("agent").state, "creating");
    assert_eq!(repo.registry().list().unwrap().records.len(), 1);
    // The slot and the run's staging, nothing more.
    assert_eq!(entries(target.parent().unwrap()).len(), 2);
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
                "--json",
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
        assert_eq!(
            field(&json(&out, 1), "code").as_str(),
            Some(if staging {
                "ws/new-staging-changed"
            } else {
                "ws/new-admin-unsafe"
            })
        );
        let (attached, mount) = mounted.unwrap();
        assert_eq!(
            listing(&mount),
            [("sentinel".into(), b"other volume".to_vec())]
        );
        drop(attached);
        assert_eq!(entries(&admin), Vec::<String>::new());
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

#[test]
fn unsafe_destinations_refuse_before_intent() {
    let repo = Repo::new("ws-new-unsafe-destinations");
    let new_at = |target: &Path| {
        vec![
            "ws".to_string(),
            "new".into(),
            "agent".into(),
            "--path".into(),
            target.to_str().unwrap().into(),
            "--detach".into(),
            "--json".into(),
        ]
    };
    let refuse = |target: &Path, code: &str| {
        let args = new_at(target);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        refuse_untouched(&repo, &args, code);
    };
    refuse(&repo.project.join("inside"), "ws/new-target-nested");
    // A parent others may rename entries in: world- or group-writable,
    // without the sticky bit.
    for mode in [0o777, 0o775] {
        let shared = repo.scratch.0.join(format!("shared-{mode:o}"));
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(mode)).unwrap();
        refuse(&shared.join("target"), "ws/new-parent-unsafe");
    }
    // A Git administration directory that is a link.
    let elsewhere = repo.scratch.0.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, repo.project.join(".git/worktrees")).unwrap();
    refuse(&repo.scratch.0.join("target"), "ws/new-admin-unsafe");
    assert_eq!(entries(&elsewhere), Vec::<String>::new());
}

#[test]
fn directories_ckpt_makes_keep_out_group_and_other_writers() {
    let repo = Repo::new("ws-new-umask");
    // The fixture's own directories as ckpt requires them, whatever umask
    // the test runs under; `info` is left for ckpt to make.
    for dir in [&repo.scratch.0, &repo.project, &repo.project.join(".git")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::remove_dir_all(repo.project.join(".git/info")).unwrap();
    // Under a umask that lets the group write, the `.ws` directory and the
    // Git directory's `ckpt-staging`, `worktrees` and `info` are made
    // without it.
    let out = Command::new("/bin/sh")
        .arg("-c")
        .arg("umask 002; exec \"$0\" ws new agent --detach --json")
        .arg(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(&repo.project)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(repo.record("agent").state, "ready");
    for dir in [
        repo.scratch.0.join("project.ws"),
        repo.project.join(".git/ckpt-staging"),
        repo.project.join(".git/worktrees"),
        repo.project.join(".git/info"),
    ] {
        let mode = fs::symlink_metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o022, 0, "{} is {mode:o}", dir.display());
    }
}

#[test]
fn a_worktree_named_through_a_link_or_another_spelling_overlaps() {
    let repo = Repo::new("ws-new-overlap");
    // Git writes the real path; a `gitdir` naming the tree through a link
    // (as `/tmp` names `/private/tmp`) is the same place.
    let other = repo.scratch.0.join("other");
    git(
        &repo.project,
        &["worktree", "add", "--detach", other.to_str().unwrap()],
    );
    let alias = repo.scratch.0.join("alias");
    symlink(&repo.scratch.0, &alias).unwrap();
    fs::write(
        repo.project.join(".git/worktrees/other/gitdir"),
        format!("{}\n", alias.join("other/.git").display()),
    )
    .unwrap();
    let inside = other.join("nested");
    refuse_untouched(
        &repo,
        &[
            "ws",
            "new",
            "agent",
            "--path",
            inside.to_str().unwrap(),
            "--detach",
            "--json",
        ],
        "ws/new-target-registered",
    );

    // A registration of a tree that is gone, named in the decomposed form:
    // nothing on disk spells either name, so only the APFS comparison of
    // the two spellings finds the overlap.
    let gone = repo.project.join(".git/worktrees/gone");
    fs::create_dir(&gone).unwrap();
    fs::write(
        gone.join("gitdir"),
        format!("{}\n", repo.scratch.0.join("Cafe\u{301}/.git").display()),
    )
    .unwrap();
    let composed = repo.scratch.0.join("Café");
    refuse_untouched(
        &repo,
        &[
            "ws",
            "new",
            "agent",
            "--path",
            composed.to_str().unwrap(),
            "--detach",
            "--json",
        ],
        "ws/new-target-registered",
    );
}

#[test]
fn an_exclude_file_in_another_encoding_keeps_its_bytes() {
    let repo = Repo::new("ws-new-exclude-bytes");
    let exclude = repo.project.join(".git/info/exclude");
    let mut before = fs::read(&exclude).unwrap();
    // A Latin-1 pattern, not UTF-8, and no newline at the end.
    before.extend_from_slice(b"caf\xe9-cache/");
    fs::write(&exclude, &before).unwrap();
    ok(&repo.project, &["ws", "new", "agent", "--detach"]);
    let after = fs::read(&exclude).unwrap();
    assert!(after.starts_with(&before));
    let lines: Vec<&[u8]> = after.split(|b| *b == b'\n').collect();
    assert!(lines.contains(&&b"caf\xe9-cache/"[..]));
    assert_eq!(
        lines
            .iter()
            .filter(|line| **line == MARKER_FILE.as_bytes())
            .count(),
        1
    );
}

#[test]
fn an_unborn_branch_in_another_worktree_counts_for_aliases() {
    let repo = Repo::new("ws-new-unborn-alias");
    let other = repo.scratch.0.join("other");
    git(
        &repo.project,
        &["worktree", "add", "--detach", other.to_str().unwrap()],
    );
    // Checked out there, never committed: no ref exists for it.
    git(&other, &["symbolic-ref", "HEAD", "refs/heads/Café/old"]);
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
fn a_worktree_config_is_copied_without_bare_and_worktree() {
    let repo = Repo::new("ws-new-worktree-config");
    git(
        &repo.project,
        &["config", "core.repositoryformatversion", "1"],
    );
    git(
        &repo.project,
        &["config", "extensions.worktreeConfig", "true"],
    );
    let project = repo.project.canonicalize().unwrap();
    // `core.worktree` names the project itself, so the project still works.
    let config = format!(
        "[core]\n\tbare = false\n\tworktree = {}\n\teditor = vi\n[ckpt \"test\"]\n\tkept = yes\n",
        project.display()
    );
    fs::write(repo.project.join(".git/config.worktree"), &config).unwrap();
    // A temporary directory under which `.git` is not a repository: no
    // git process looks for a repository around a copy of the file.
    let hostile = repo.scratch.0.join("tmp");
    fs::create_dir(&hostile).unwrap();
    fs::write(hostile.join(".git"), b"not a repository\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(&repo.project)
        .args(["ws", "new", "agent", "--detach", "--json"])
        .env("TMPDIR", &hostile)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = PathBuf::from(repo.record("agent").path);
    let admin = git(&tree, &["rev-parse", "--absolute-git-dir"]);
    assert_eq!(
        fs::read_to_string(Path::new(admin.trim()).join("config.worktree")).unwrap(),
        "[core]\n\teditor = vi\n[ckpt \"test\"]\n\tkept = yes\n"
    );
    assert_eq!(git(&tree, &["config", "ckpt.test.kept"]).trim(), "yes");
    assert_eq!(
        git(&tree, &["rev-parse", "--show-toplevel"]).trim(),
        tree.to_str().unwrap()
    );
}

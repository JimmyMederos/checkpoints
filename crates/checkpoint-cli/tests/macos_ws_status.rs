//! Workspace observation on both APFS case modes, through the staged manifest.
#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use checkpoint_capture::{root_identity, stat_cache::cache_file_for};
use checkpoint_format::{parse_json, JsonValue};
use checkpoint_workspace::registry::{AdoptRequest, Registry};

mod macos_support;
use macos_support::{
    ckpt, hdiutil, listing, ok, one_image_test_at_a_time, Attached, Outcome, Scratch,
};

const IGNORED_LISTED: &str = "ws-status:ignored-listed-before-stat";
const IGNORED_CHILD_STATTED: &str = "ws-status:ignored-child-before-open";

#[test]
fn the_status_pause_slice_is_owned_by_this_suite() {
    assert_eq!(
        checkpoint_format::seam::WS_STATUS_PAUSE_POINTS,
        &[IGNORED_LISTED, IGNORED_CHILD_STATTED]
    );
}

fn sandbox(tag: &str) -> (Scratch, PathBuf) {
    let scratch = Scratch::new(tag);
    let project = scratch.0.join("project");
    fs::create_dir(&project).unwrap();
    ok(&project, &["init", "--project", "status-test"]);
    fs::write(project.join(".ckptignore"), b"build/\n").unwrap();
    fs::write(project.join("notes"), b"project data\n").unwrap();
    (scratch, project)
}

fn json(out: Outcome, code: i32) -> JsonValue {
    assert_eq!(out.code, code, "{}\n{}", out.stdout, out.stderr);
    parse_json(&out.stdout).unwrap_or_else(|err| panic!("{err:?}: {}", out.stdout))
}

fn field<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    value
        .as_object()
        .and_then(|o| o.get(key))
        .unwrap_or_else(|| panic!("missing {key}: {value:?}"))
}

fn status(project: &Path, code: i32) -> JsonValue {
    json(ckpt(project, &["ws", "status", "--json"]), code)
}

fn tally(doc: &JsonValue, class: &str, files: i64, bytes: i64) {
    let totals = field(field(doc, "classes"), class);
    assert_eq!(field(totals, "files").as_int(), Some(files), "{doc:?}");
    assert_eq!(field(totals, "bytes").as_int(), Some(bytes), "{doc:?}");
}

fn paths<'a>(doc: &'a JsonValue, group: &str) -> Vec<&'a str> {
    field(field(doc, group), "paths")
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect()
}

fn assert_uncertain(doc: &JsonValue, path: &str, code: &str) {
    assert_eq!(
        field(doc, "verdict").as_str(),
        Some("cannot_tell"),
        "{doc:?}"
    );
    let rows = field(field(field(doc, "classes"), "cannot_tell"), "paths");
    assert!(
        rows.as_array().unwrap().iter().any(|row| {
            field(row, "path").as_str() == Some(path) && field(row, "code").as_str() == Some(code)
        }),
        "{rows:?}"
    );
}

#[test]
fn status_uses_the_project_head_for_unmanaged_and_own_head_for_registered() {
    let (scratch, project) = sandbox("status-identity");
    ok(&project, &["save"]);
    let unmanaged = status(&project, 0);
    assert_eq!(field(&unmanaged, "verdict").as_str(), Some("ok"));
    assert_eq!(
        field(field(&unmanaged, "saved"), "state").as_str(),
        Some("saved")
    );

    let tree = scratch.0.join("worktree");
    fs::create_dir(&tree).unwrap();
    for file in ["notes", ".ckptignore"] {
        fs::copy(project.join(file), tree.join(file)).unwrap();
    }
    let store = project.join(".checkpoints");
    // Prepare a registered record and marker without relying on CLI adoption.
    Registry::open(&store)
        .adopt(AdoptRequest {
            tree: &tree,
            name: Some("agent"),
            project_id: Some("status-test"),
        })
        .unwrap();
    let managed = status(&tree, 0);
    assert_eq!(
        field(field(&managed, "saved"), "state").as_str(),
        Some("no_head")
    );
    assert_eq!(
        field(&managed, "store").as_str(),
        store.canonicalize().unwrap().to_str()
    );
    let listed = json(ckpt(&project, &["ws", "list", "--status", "--json"]), 0);
    let rows = field(&listed, "workspaces").as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(field(&rows[0], "status"), &managed);
}

fn git(project: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(project)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

fn file_stamp(path: &Path) -> (u64, i64, i64, i64, i64) {
    let m = fs::metadata(path).unwrap();
    (
        m.ino(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}

#[test]
fn status_leaves_the_store_cache_and_git_index_untouched() {
    let (scratch, project) = sandbox("status-readonly");
    git(&project, &["init", "-q"]);
    git(&project, &["add", "notes"]);
    git(
        &project,
        &[
            "-c",
            "user.email=ckpt@example.com",
            "-c",
            "user.name=ckpt",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "notes",
        ],
    );
    ok(&project, &["save"]);
    let cache = cache_file_for(&project.join(".checkpoints"), &root_identity(&project));
    let index = project.join(".git/index");
    // Give Git stale stat data for a file whose bytes still match the index.
    fs::File::open(project.join("notes"))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    fs::write(project.join("changed"), b"since save").unwrap();
    let before = listing(&scratch.0);
    let stamps = (file_stamp(&cache), file_stamp(&index));
    let doc = status(&project, 0);
    assert_eq!(field(field(&doc, "vcs"), "kind").as_str(), Some("git"));
    assert_eq!(
        field(field(&doc, "saved"), "state").as_str(),
        Some("unsaved")
    );
    assert_eq!(listing(&scratch.0), before);
    assert_eq!((file_stamp(&cache), file_stamp(&index)), stamps);
}

fn create_image(scratch: &Path, fs_type: &str) -> PathBuf {
    if fs_type == "ExFAT" {
        let image = scratch.join("nested.dmg");
        hdiutil(&[
            "create",
            "-size",
            "64m",
            "-layout",
            "NONE",
            "-fs",
            "ExFAT",
            "-volname",
            "CKPTSTATUS",
            image.to_str().unwrap(),
        ]);
        return image;
    }
    let image = scratch.join("nested");
    hdiutil(&[
        "create",
        "-type",
        "SPARSE",
        "-size",
        "32m",
        "-fs",
        fs_type,
        "-volname",
        "ckpt-status",
        image.to_str().unwrap(),
    ]);
    image.with_extension("sparseimage")
}

fn attach(image: &Path, mount: &Path) -> Attached {
    let old_device = fs::metadata(mount).unwrap().dev();
    hdiutil(&[
        "attach",
        "-nobrowse",
        "-mountpoint",
        mount.to_str().unwrap(),
        image.to_str().unwrap(),
    ]);
    let attached = Attached(mount.into());
    assert_ne!(fs::metadata(mount).unwrap().dev(), old_device);
    attached
}

#[test]
fn mounted_images_under_ignored_and_ordinary_paths_are_reported_and_skipped() {
    if std::env::var("CKPT_TEST_HDIUTIL").as_deref() != Ok("1") {
        println!("SKIPPED mounted_images_under_ignored_and_ordinary_paths_are_reported_and_skipped: set CKPT_TEST_HDIUTIL=1");
        return;
    }
    let _images = one_image_test_at_a_time();
    for (tag, rel, fs_type) in [
        ("status-ignored-mount", "build/image", "APFS"),
        ("status-ordinary-mount", "image", "ExFAT"),
    ] {
        let (scratch, project) = sandbox(tag);
        let mount = project.join(rel);
        fs::create_dir_all(&mount).unwrap();
        fs::create_dir_all(project.join("build/local/.jj")).unwrap();
        fs::write(project.join("build/local/data"), b"local").unwrap();
        ok(&project, &["save"]);
        let before = status(&project, 0);
        assert_eq!(
            paths(&before, "protected")
                .iter()
                .filter(|p| p.starts_with("build/"))
                .copied()
                .collect::<Vec<_>>(),
            ["build/local/.jj"]
        );
        let image = create_image(&scratch.0, fs_type);
        let _attached = attach(&image, &mount);
        fs::create_dir(mount.join(".jj")).unwrap();
        fs::write(mount.join("foreign"), b"other volume's data").unwrap();

        let doc = status(&project, 0);
        assert_eq!(paths(&doc, "mounts"), [rel]);
        assert_eq!(field(&doc, "classes"), field(&before, "classes"));
        assert_eq!(paths(&doc, "protected"), paths(&before, "protected"));
        assert_eq!(field(field(&doc, "saved"), "state").as_str(), Some("saved"));
    }
}

/// The signal witnesses that status reached the requested interleaving.
fn paused_status(scratch: &Path, project: &Path, seam: &str, change: impl FnOnce()) -> JsonValue {
    let signal = scratch.join("paused");
    let release = scratch.join("release");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(["ws", "status", "--json"])
        .current_dir(project)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", seam)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        // The change may attach a disk image, which can outlast the default
        // release wait (issue #149).
        .env(
            "CHECKPOINT_PAUSE_TIMEOUT_MS",
            macos_support::IMAGE_PAUSE_TIMEOUT_MS,
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + macos_support::seam_reach_deadline();
    while !signal.exists() {
        assert!(
            child.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "status never reached {seam}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    change();
    fs::write(release, b"go").unwrap();
    let out = child.wait_with_output().unwrap();
    json(
        Outcome {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        },
        3,
    )
}

#[test]
fn a_mount_attached_during_the_ignored_walk_makes_status_uncertain() {
    if std::env::var("CKPT_TEST_HDIUTIL").as_deref() != Ok("1") {
        println!("SKIPPED a_mount_attached_during_the_ignored_walk_makes_status_uncertain: set CKPT_TEST_HDIUTIL=1");
        return;
    }
    let _images = one_image_test_at_a_time();
    for (tag, seam) in [
        ("status-late-mount-before-stat", IGNORED_LISTED),
        ("status-late-mount-before-open", IGNORED_CHILD_STATTED),
    ] {
        let (scratch, project) = sandbox(tag);
        let mount = project.join("build/child");
        fs::create_dir_all(&mount).unwrap();
        let image = create_image(&scratch.0, "APFS");
        let mut attached = None;
        let doc = paused_status(&scratch.0, &project, seam, || {
            attached = Some(attach(&image, &mount));
            fs::create_dir(mount.join(".jj")).unwrap();
            fs::write(mount.join("foreign"), b"other volume's data").unwrap();
        });
        assert_eq!(paths(&doc, "mounts"), ["build/child"]);
        assert_uncertain(&doc, "build/child", "fs/mount-boundary");
        tally(&doc, "ignored", 0, 0);
        assert!(!paths(&doc, "protected").contains(&"build/child/.jj"));
    }
}

#[test]
fn a_directory_swapped_for_a_symlink_during_the_ignored_walk_is_uncertain() {
    let (scratch, project) = sandbox("status-link-swap");
    let child = project.join("build/child");
    let outside = scratch.0.join("outside");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir_all(outside.join(".jj")).unwrap();
    fs::write(outside.join("foreign"), b"outside bytes").unwrap();
    let doc = paused_status(&scratch.0, &project, IGNORED_CHILD_STATTED, || {
        fs::rename(&child, scratch.0.join("parked")).unwrap();
        symlink(&outside, &child).unwrap();
    });
    assert_uncertain(&doc, "build/child", "fs/type-mismatch");
    tally(&doc, "ignored", 0, 0);
    assert!(!paths(&doc, "protected").contains(&"build/child/.jj"));
}

#[test]
fn a_held_ignored_directory_moved_outside_loses_its_observations() {
    let (scratch, project) = sandbox("status-relocated-ancestor");
    fs::create_dir_all(project.join("build/child")).unwrap();
    fs::write(project.join("build/child/data"), b"inside initially").unwrap();
    let moved = scratch.0.join("moved");
    let doc = paused_status(&scratch.0, &project, IGNORED_CHILD_STATTED, || {
        fs::rename(project.join("build"), &moved).unwrap();
        fs::create_dir_all(project.join("build")).unwrap();
        fs::create_dir(moved.join("child/.jj")).unwrap();
        fs::write(moved.join("child/outside"), b"introduced outside").unwrap();
    });
    assert_uncertain(&doc, "build", "entry-changed");
    tally(&doc, "ignored", 0, 0);
    assert!(!paths(&doc, "protected").contains(&"build/child/.jj"));
}

#[test]
fn an_unreadable_ignored_directory_is_reported_by_status_and_list() {
    let (scratch, project) = sandbox("status-unreadable");
    let tree = scratch.0.join("agent");
    let inaccessible = tree.join("build/locked");
    fs::create_dir_all(&inaccessible).unwrap();
    fs::write(inaccessible.join("secret"), b"unreadable").unwrap();
    Registry::open(project.join(".checkpoints"))
        .adopt(AdoptRequest {
            tree: &tree,
            name: Some("agent"),
            project_id: Some("status-test"),
        })
        .unwrap();
    fs::set_permissions(&inaccessible, fs::Permissions::from_mode(0o000)).unwrap();
    let result = fs::read_dir(&inaccessible);
    let direct = ckpt(&tree, &["ws", "status", "--json"]);
    let listed = ckpt(&project, &["ws", "list", "--status", "--json"]);
    fs::set_permissions(&inaccessible, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        result.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let direct = json(direct, 3);
    assert_uncertain(&direct, "build/locked", "EACCES");
    let listed = json(listed, 3);
    let row = &field(&listed, "workspaces").as_array().unwrap()[0];
    assert_eq!(field(row, "status"), &direct);
}

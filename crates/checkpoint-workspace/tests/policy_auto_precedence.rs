//! Build output is detected only when it is KNOWN that no `.ckptignore`
//! applies. Any doubt about a `.ckptignore` (one that cannot be read, or a
//! project root that cannot be confirmed and so might hold one, an empty one
//! that opts out of detection included) gives no policy at all: everything
//! is saved, nothing is freed unsaved (docs/HAZARDS.md H202).

use std::path::Path;
use std::process::Command;

use checkpoint_capture::{legacy_root_identity, CaptureRequest};
use checkpoint_store::save::{
    captured_files_lane_with_notices, checkpoint_if_changed, CheckpointArgs,
};
use checkpoint_store::Publisher;
use checkpoint_workspace::policy::{resolve, PolicySource};

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";

fn now() -> u64 {
    1_700_000_000_000
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn save_project(store: &Path, project: &Path, root_id: Option<String>) {
    let publisher = Publisher::open(store).unwrap();
    let request = CaptureRequest {
        store_root: Some(store.to_path_buf()),
        root_id,
        ..CaptureRequest::default()
    };
    let (payload, _) = captured_files_lane_with_notices(&publisher, project, &request).unwrap();
    checkpoint_if_changed(
        &publisher,
        "demo",
        "demo",
        now,
        &CheckpointArgs {
            lanes: vec![("files".to_string(), payload)],
            producer_app: "test",
            producer_version: "0",
            ts: "2026-01-01T00:00:00.000Z",
            parent: None,
            head: None,
            promote: false,
            source_tree: None,
            message: None,
        },
    )
    .unwrap();
}

/// `<base>/project` with an initialised store and an EMPTY `.ckptignore`
/// (the opt-out), and `<base>/tree`, a repository whose git-ignored
/// `target/` carries Cargo's fingerprint: build output, were detection on.
fn layout(tag: &str) -> (checkpoint_testdir::TestDir, std::path::PathBuf) {
    let base =
        std::env::temp_dir().join(format!("ckpt-ws-precedence-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("project")).unwrap();
    let dir = checkpoint_testdir::TestDir::adopt(base.clone());
    write(&base, "project/.ckptignore", "");
    let tree = base.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    git(&tree, &["init", "-q", "-b", "main"]);
    write(&tree, ".gitignore", "target/\n");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    git(&tree, &["add", "-A"]);
    git(&tree, &["commit", "-q", "-m", "one"]);
    write(&tree, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&tree, "target/irreplaceable-notes.txt", "DO NOT DELETE\n");
    (dir, base)
}

/// The project was last saved under the legacy (case-folded) identity, so
/// its root is not confirmed and its empty `.ckptignore` not read. Before,
/// detection ran anyway and `target/` was freed unsaved.
#[test]
fn a_legacy_project_root_turns_detection_off() {
    let (_dir, base) = layout("legacy");
    let project = base.join("project");
    let store = project.join(".checkpoints");
    checkpoint_store::init_store(&store, "demo", "demo", now).unwrap();
    save_project(&store, &project, Some(legacy_root_identity(&project)));
    let policy = resolve(&base.join("tree"), &store).unwrap();
    assert_eq!(policy.source, PolicySource::None, "{policy:?}");
    assert!(policy.ignore.patterns().is_empty());
    let note = policy.note.unwrap();
    assert!(note.contains("not detected"), "{note}");

    // Confirmed again by a save, the project's empty file wins: still nothing.
    write(&project, "more.txt", "m\n");
    save_project(&store, &project, None);
    let policy = resolve(&base.join("tree"), &store).unwrap();
    assert_eq!(policy.source, PolicySource::Project);
    assert!(policy.ignore.patterns().is_empty());
}

/// A store with no saved project, and one outside the `ckpt init` layout,
/// cannot say where the project root is: nothing is detected.
#[test]
fn an_unknown_project_root_turns_detection_off() {
    let (_dir, base) = layout("unknown");
    let tree = base.join("tree");
    let store = base.join("project/.checkpoints");
    checkpoint_store::init_store(&store, "demo", "demo", now).unwrap();
    let policy = resolve(&tree, &store).unwrap();
    assert_eq!(
        policy.source,
        PolicySource::None,
        "no saved project: {policy:?}"
    );

    let elsewhere = base.join("some-store");
    checkpoint_store::init_store(&elsewhere, "demo", "demo", now).unwrap();
    let policy = resolve(&tree, &elsewhere).unwrap();
    assert_eq!(policy.source, PolicySource::None, "no layout: {policy:?}");
    assert!(policy.note.unwrap().contains("not detected"));

    // With the root confirmed and no file there, detection runs.
    std::fs::remove_file(base.join("project/.ckptignore")).unwrap();
    save_project(&store, &base.join("project"), None);
    let policy = resolve(&tree, &store).unwrap();
    assert_eq!(policy.source, PolicySource::Auto, "{policy:?}");
    assert_eq!(policy.ignore.patterns(), ["/target"]);
}

/// A tree `.ckptignore` that exists but cannot be read as a file (a
/// directory, a link) is never an absence: it is refused, not detected past.
#[test]
fn an_unreadable_tree_ckptignore_is_refused_never_detected_past() {
    let (_dir, base) = layout("unreadable");
    let tree = base.join("tree");
    let project = base.join("project");
    let store = project.join(".checkpoints");
    checkpoint_store::init_store(&store, "demo", "demo", now).unwrap();
    std::fs::remove_file(project.join(".ckptignore")).unwrap();
    save_project(&store, &project, None);
    assert_eq!(resolve(&tree, &store).unwrap().source, PolicySource::Auto);

    std::fs::create_dir(tree.join(".ckptignore")).unwrap();
    let err = resolve(&tree, &store).unwrap_err();
    assert_eq!(err.code, "ws/policy-unreadable", "{err:?}");
    std::fs::remove_dir(tree.join(".ckptignore")).unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("nowhere", tree.join(".ckptignore")).unwrap();
        let err = resolve(&tree, &store).unwrap_err();
        assert_eq!(err.code, "ws/policy-unreadable", "{err:?}");
        std::fs::remove_file(tree.join(".ckptignore")).unwrap();
        std::fs::write(base.join("real-ignore"), "").unwrap();
        std::os::unix::fs::symlink(base.join("real-ignore"), tree.join(".ckptignore")).unwrap();
        let err = resolve(&tree, &store).unwrap_err();
        assert_eq!(err.code, "ws/policy-unreadable", "{err:?}");
    }
}

/// A project `.ckptignore` that cannot be read (no permission) is refused,
/// never taken as absent and detected past.
#[cfg(unix)]
#[test]
fn an_unreadable_project_ckptignore_is_refused_never_detected_past() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, base) = layout("chmod");
    let project = base.join("project");
    let store = project.join(".checkpoints");
    checkpoint_store::init_store(&store, "demo", "demo", now).unwrap();
    write(&project, ".ckptignore", "notes/\n");
    save_project(&store, &project, None);
    let file = project.join(".ckptignore");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&file).is_ok() {
        eprintln!("SKIPPED: running as a user that reads mode 000 files");
        return;
    }
    let got = resolve(&base.join("tree"), &store);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let err = got.unwrap_err();
    assert_eq!(err.code, "ws/policy-unreadable", "{err:?}");

    // The tree's own, the same.
    let tree_file = base.join("tree/.ckptignore");
    write(&base.join("tree"), ".ckptignore", "");
    std::fs::set_permissions(&tree_file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let got = resolve(&base.join("tree"), &store);
    std::fs::set_permissions(&tree_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(got.unwrap_err().code, "ws/policy-unreadable");
}

/// A `.ckptignore` whose bytes are not UTF-8 is still a `.ckptignore`: it
/// applies (read lossily), and nothing is detected.
#[test]
fn a_ckptignore_that_is_not_utf8_still_turns_detection_off() {
    let (_dir, base) = layout("non-utf8");
    let tree = base.join("tree");
    let project = base.join("project");
    let store = project.join(".checkpoints");
    checkpoint_store::init_store(&store, "demo", "demo", now).unwrap();
    std::fs::write(project.join(".ckptignore"), b"\xff\xfe notes-\x80/\n").unwrap();
    save_project(&store, &project, None);
    let policy = resolve(&tree, &store).unwrap();
    assert_eq!(policy.source, PolicySource::Project, "{policy:?}");
    assert!(policy.roots.is_empty());
    assert!(!policy
        .ignore
        .patterns()
        .iter()
        .any(|p| p.contains("target")));

    std::fs::write(tree.join(".ckptignore"), b"\xc3\x28\n").unwrap();
    let policy = resolve(&tree, &store).unwrap();
    assert_eq!(policy.source, PolicySource::Tree, "{policy:?}");
    assert!(policy.roots.is_empty());
}

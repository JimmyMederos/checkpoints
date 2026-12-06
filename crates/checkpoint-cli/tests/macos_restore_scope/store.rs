use super::{attach_exfat, crash, image_tests_enabled, Project};
use crate::macos_support::{ckpt, listing, ok, one_image_test_at_a_time, Scratch};
use checkpoint_format::{parse_json, JsonObject, JsonValue};
use checkpoint_workspace::registry::{AdoptRequest, Registry};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const REFUSAL: &str = "REFUSED [store/unsupported-filesystem] The store needs an APFS volume on \
                       macOS, but the store filesystem is \"exfat\". Nothing was changed. \
                       Support for stores on external exFAT drives is planned.";

fn assert_refusal(cwd: &Path, args: &[&str]) {
    let text = ckpt(cwd, args);
    assert_eq!(text.code, 1, "{args:?}: {}", text.stderr);
    assert_eq!(
        text.stderr.trim(),
        format!("{REFUSAL}\nhint: re-run with --json for the details")
    );
    assert!(text.stdout.is_empty(), "{}", text.stdout);

    let mut args = args.to_vec();
    args.push("--json");
    let json = ckpt(cwd, &args);
    assert_eq!(json.code, 1, "{args:?}: {}", json.stderr);
    let envelope = parse_json(&json.stdout).unwrap();
    let envelope = envelope.as_object().unwrap();
    assert_eq!(
        envelope.get("code").and_then(JsonValue::as_str),
        Some("store/unsupported-filesystem")
    );
    let details = envelope.get("details").unwrap().as_object().unwrap();
    assert_eq!(
        details.get("filesystem").and_then(JsonValue::as_str),
        Some("exfat")
    );
}

fn move_store(project: &Project, mount: &Path) -> PathBuf {
    let store = mount.join("store");
    let output = Command::new("cp")
        .arg("-RX")
        .arg(&project.store)
        .arg(&store)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(listing(&store), listing(&project.store));
    fs::remove_dir_all(&project.store).unwrap();
    store
}

#[test]
fn init_on_exfat_creates_nothing() {
    if !image_tests_enabled("init_on_exfat_creates_nothing") {
        return;
    }
    let _images = one_image_test_at_a_time();
    let scratch = Scratch::new("store-init-exfat");
    let mount = attach_exfat(&scratch);
    // The store root itself can be a mount, even with an APFS parent.
    assert_refusal(
        &scratch.0,
        &[
            "init",
            "--project",
            "demo",
            "--store",
            mount.0.to_str().unwrap(),
        ],
    );
    for entry in [
        "store.json",
        "objects",
        "records",
        "heads",
        "tmp",
        "lock.guard",
    ] {
        assert!(!mount.0.join(entry).exists(), "unexpected {entry}");
    }

    let base = mount.0.join("init-tests");
    let existing = base.join("existing");
    fs::create_dir_all(&existing).unwrap();
    for store in [
        existing,
        base.join("store"),
        base.join("missing/ancestors/store"),
    ] {
        let before = listing(&base);
        assert_refusal(
            &scratch.0,
            &[
                "init",
                "--project",
                "demo",
                "--store",
                store.to_str().unwrap(),
            ],
        );
        assert_eq!(listing(&base), before, "{}", store.display());
    }
}

#[test]
fn save_and_restore_leave_a_store_moved_to_exfat_untouched() {
    if !image_tests_enabled("save_and_restore_leave_a_store_moved_to_exfat_untouched") {
        return;
    }
    let _images = one_image_test_at_a_time();
    let project = Project::new("store-save-exfat");
    let workspace = project.scratch.0.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let record = Registry::open(&project.store)
        .adopt(AdoptRequest {
            tree: &workspace,
            name: Some("exfat-workspace"),
            project_id: Some("mac-restore"),
        })
        .unwrap()
        .record;
    let mount = attach_exfat(&project.scratch);
    let store = move_store(&project, &mount.0);
    fs::write(project.tree.join("src/file"), b"new, unsaved bytes").unwrap();
    let before = listing(&store);
    let tree_before = listing(&project.tree);
    let workspace_before = listing(&workspace);
    let store_text = store.to_str().unwrap();
    let root = project.tree.to_str().unwrap();
    assert_refusal(
        &project.tree,
        &["save", "--root", root, "--store", store_text],
    );
    for verb in ["load", "restore-files"] {
        let preview = ok(
            &project.tree,
            &[verb, "main", "--dry-run", "--store", store_text],
        );
        assert!(preview.stdout.contains("src/file"), "{}", preview.stdout);
        assert_eq!(listing(&store), before);
        assert_eq!(listing(&project.tree), tree_before);
        assert_refusal(
            &project.tree,
            &[verb, "main", "--yes", "--root", root, "--store", store_text],
        );
    }
    for args in [
        &["undo"][..],
        &["redo"],
        &["fork", "main", "side", "--load", "--yes"],
        &["delete", "main", "--force"],
        &["overwrite", "main", "main", "--yes"],
    ] {
        let mut args = args.to_vec();
        args.extend(["--store", store_text]);
        assert_refusal(&project.tree, &args);
        assert_eq!(listing(&store), before, "{args:?}");
        assert_eq!(listing(&project.tree), tree_before, "{args:?}");
    }
    let workspaces = ok(&project.tree, &["ws", "list", "--store", store_text]);
    assert!(
        workspaces.stdout.contains(&record.name),
        "{}",
        workspaces.stdout
    );
    let path = ok(
        &project.tree,
        &["ws", "path", &record.workspace_id, "--store", store_text],
    );
    assert_eq!(path.stdout, format!("{}\n", record.path));
    let mut release = vec!["ws", "release", &record.workspace_id, "--store", store_text];
    assert_refusal(&project.tree, &release);
    release.push("--undo");
    assert_refusal(&project.tree, &release);
    assert_eq!(listing(&store), before);
    assert_eq!(listing(&project.tree), tree_before);
    assert_eq!(listing(&workspace), workspace_before);
}

#[test]
fn recovery_previews_read_a_store_moved_to_exfat() {
    if !image_tests_enabled("recovery_previews_read_a_store_moved_to_exfat") {
        return;
    }
    let _images = one_image_test_at_a_time();
    for verb in ["load", "restore-files"] {
        let project = Project::new(verb);
        fs::write(project.tree.join("src/file"), b"new, unsaved bytes").unwrap();
        crash(&project, verb, "main", "restore:mid-write");
        let mount = attach_exfat(&project.scratch);
        let store = move_store(&project, &mount.0);
        let store_text = store.to_str().unwrap();
        let store_before = listing(&store);
        let tree_before = listing(&project.tree);
        for resolution in ["--continue", "--abort"] {
            ok(
                &project.tree,
                &[verb, resolution, "--dry-run", "--store", store_text],
            );
            assert_eq!(listing(&store), store_before);
            assert_eq!(listing(&project.tree), tree_before);
        }
    }
}

#[test]
fn read_only_commands_run_on_a_store_moved_to_exfat() {
    if !image_tests_enabled("read_only_commands_run_on_a_store_moved_to_exfat") {
        return;
    }
    let _images = one_image_test_at_a_time();
    let project = Project::new("store-read-exfat");
    let mount = attach_exfat(&project.scratch);
    let store = move_store(&project, &mount.0);
    let before = listing(&store);
    let store_text = store.to_str().unwrap();
    let log = ok(&project.tree, &["log", "--store", store_text]);
    assert!(log.stdout.contains("original"), "{}", log.stdout);
    for verb in [
        "heads",
        "journal",
        "show",
        "graph",
        "diff",
        "size-report",
        "verify",
        "ids",
        "reachability",
    ] {
        ok(&project.tree, &[verb, "--store", store_text]);
    }
    let preview = checkpoint_store::upgrade_store(&checkpoint_store::UpgradeRequest {
        root: store.clone(),
        dry_run: true,
        repack: true,
    })
    .unwrap();
    assert!(preview.dry_run);
    assert_eq!(listing(&store), before);
}

#[test]
fn a_project_on_exfat_saves_into_an_apfs_store() {
    if !image_tests_enabled("a_project_on_exfat_saves_into_an_apfs_store") {
        return;
    }
    let _images = one_image_test_at_a_time();
    let project = Project::new("store-apfs-source-exfat");
    let mount = attach_exfat(&project.scratch);
    let tree = mount.0.join("project");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("file"), b"captured from exFAT").unwrap();
    let before = listing(&tree);
    let store = project.store.to_str().unwrap();
    ok(
        &tree,
        &["save", "--root", tree.to_str().unwrap(), "--store", store],
    );
    assert_eq!(listing(&tree), before);
    ok(&project.tree, &["verify", "--store", store]);
    ok(
        &project.tree,
        &[
            "restore-files",
            "main",
            "--yes",
            "--confirm-unusual",
            "--accept-different-root",
        ],
    );
    assert_eq!(
        fs::read(project.tree.join("file")).unwrap(),
        b"captured from exFAT"
    );
}

#[test]
fn store_lock_and_journal_writes_refuse_exfat_before_creating_a_root() {
    if !image_tests_enabled("store_lock_and_journal_writes_refuse_exfat_before_creating_a_root") {
        return;
    }
    let _images = one_image_test_at_a_time();
    let scratch = Scratch::new("store-lock-journal-exfat");
    let mount = attach_exfat(&scratch);
    let base = mount.0.join("lock-journal-tests");
    fs::create_dir(&base).unwrap();
    let store = base.join("missing/store");
    let result = checkpoint_store::with_lock::<()>(&store, "test", |_| panic!("lock taken"));
    assert_eq!(result.unwrap_err().code, "store/unsupported-filesystem");
    let error = checkpoint_store::CommandJournal::new(&store)
        .append(&JsonObject::new())
        .unwrap_err();
    assert_eq!(error.code, "store/unsupported-filesystem");
    assert!(listing(&base).is_empty());
}

#[test]
fn restore_guard_checks_the_volume_before_creating_any_entries() {
    use checkpoint_verbs::restore_guard::RestoreGuard;

    if !image_tests_enabled("restore_guard_checks_the_volume_before_creating_any_entries") {
        return;
    }
    let _images = one_image_test_at_a_time();
    let scratch = Scratch::new("restore-guard-exfat");
    let mount = attach_exfat(&scratch);
    let store = mount.0.join("store");
    fs::create_dir(&store).unwrap();
    RestoreGuard::probe(&store).unwrap();
    for result in [
        RestoreGuard::acquire(&store).map(drop),
        RestoreGuard::acquire_shared(&store).map(drop),
    ] {
        assert_eq!(result.unwrap_err().code, "store/unsupported-filesystem");
        assert!(listing(&store).is_empty());
    }
}

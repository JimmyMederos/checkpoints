//! Real restore and store commands on the staged APFS and exFAT volumes.
#![cfg(target_os = "macos")]

mod macos_support;
#[path = "macos_restore_scope/store.rs"]
mod store;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use checkpoint_format::{JsonValue, RecordId};
use checkpoint_history::heads::{CurrentHead, HeadStoreReader};
use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_reconcile::{inspect_intent, RestoreInspection};
use checkpoint_store::heads::{CreateOptions, HeadStore};
use checkpoint_store::{checkpoint, CheckpointArgs, Publisher};
use macos_support::{ckpt, hdiutil, listing, ok, one_image_test_at_a_time, Attached, Scratch};

const VERBS: [&str; 2] = ["load", "restore-files"];

struct Project {
    scratch: Scratch,
    tree: PathBuf,
    store: PathBuf,
}

impl Project {
    fn new(tag: &str) -> Self {
        let scratch = Scratch::new(tag);
        let tree = scratch.0.join("project");
        fs::create_dir_all(tree.join("src")).unwrap();
        fs::write(tree.join("src/file"), b"saved bytes").unwrap();
        ok(&tree, &["init", "--project", "mac-restore"]);
        ok(&tree, &["save", "-m", "original"]);
        let store = tree.join(".checkpoints");
        Self {
            scratch,
            tree,
            store,
        }
    }

    fn tip(&self) -> RecordId {
        let paths = checkpoint_format::layout::layout(&self.store);
        let reader = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
        let head = reader.read("main").unwrap();
        RecordId::from_json_field(head.as_object().unwrap().get("checkpoint_id")).unwrap()
    }

    fn alias_head(&self, name: &str) {
        let publisher = Publisher::open(&self.store).unwrap();
        HeadStore::new(&publisher)
            .create(
                name,
                self.tip().as_str(),
                &CreateOptions {
                    promoted: false,
                    forked_from: None,
                    rescue: false,
                },
            )
            .unwrap();
    }

    fn assert_current(&self, name: &str) {
        let paths = checkpoint_format::layout::layout(&self.store);
        let reader = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
        assert!(
            matches!(reader.current().unwrap(), CurrentHead::Name(v) if v.as_str() == Some(name))
        );
    }

    fn intent(&self) -> RestoreInspection {
        inspect_intent(&self.store.join("restore")).unwrap()
    }
}

#[test]
fn load_and_restore_files_round_trip() {
    let project = Project::new("restore-round-trip");
    project.alias_head("target");
    project.assert_current("main");
    fs::write(project.tree.join("src/file"), b"pre-load bytes").unwrap();
    ok(
        &project.tree,
        &["load", "target", "--yes", "--confirm-unusual"],
    );
    assert_eq!(
        fs::read(project.tree.join("src/file")).unwrap(),
        b"saved bytes"
    );
    project.assert_current("target");

    fs::write(project.tree.join("src/file"), b"pre-restore bytes").unwrap();
    ok(
        &project.tree,
        &["restore-files", "main", "--yes", "--confirm-unusual"],
    );
    assert_eq!(
        fs::read(project.tree.join("src/file")).unwrap(),
        b"saved bytes"
    );
    project.assert_current("target");
    assert!(matches!(project.intent(), RestoreInspection::Complete(_)));
}

// Publish the files lane a normalization-sensitive source could have saved.
// APFS cannot hold both names to create this fixture with `ckpt save`.
fn add_colliding_checkpoint(project: &Project) {
    let publisher = Publisher::open(&project.store).unwrap();
    let record = RecordStoreReader::new(&publisher.paths().records_dir)
        .read(&project.tip())
        .unwrap();
    let mut files = read_manifest(
        publisher.blob_reader().unwrap(),
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .unwrap()
    .into_object()
    .unwrap();
    let saved = files.get("entries").unwrap().as_array().unwrap();
    let file = saved
        .iter()
        .find_map(|entry| {
            let entry = entry.as_object()?;
            (entry.get("path")?.as_str()? == "src/file").then_some(entry)
        })
        .unwrap();
    let aliases = ["Cafe\u{301}", "Café"]
        .into_iter()
        .map(|name| {
            let mut entry = file.clone();
            entry.set("path", JsonValue::from(name));
            JsonValue::Object(entry)
        })
        .collect();
    files.set("entries", JsonValue::Array(aliases));
    let mut args = CheckpointArgs::new(
        vec![(FILES_LANE.to_string(), JsonValue::Object(files))],
        "2026-10-23T00:00:00.000Z",
    );
    args.head = Some("collision");
    checkpoint(
        &publisher,
        record.project_id().unwrap(),
        record.root_id().unwrap(),
        || 1_792_713_600_000,
        &args,
    )
    .unwrap();
}

#[test]
fn dry_run_and_name_refusal_write_nothing() {
    let project = Project::new("restore-preview");
    add_colliding_checkpoint(&project);
    fs::write(project.tree.join("src/file"), b"working bytes").unwrap();
    let before = listing(&project.tree);
    for verb in VERBS {
        let preview = ok(&project.tree, &[verb, "main", "--dry-run"]);
        assert!(preview.stdout.contains("src/file"), "{}", preview.stdout);
        for flags in [&["--dry-run"][..], &["--yes", "--confirm-unusual"]] {
            let mut args = vec![verb, "collision"];
            args.extend_from_slice(flags);
            let result = ckpt(&project.tree, &args);
            assert_eq!(result.code, 1, "{args:?}: {}", result.stderr);
            assert!(
                result.stderr.contains("files/apfs-name-collision"),
                "{}",
                result.stderr
            );
            assert_eq!(
                listing(&project.tree),
                before,
                "{args:?} changed the tree or store"
            );
        }
    }
    assert!(matches!(project.intent(), RestoreInspection::None));
}

fn crash(project: &Project, verb: &str, head: &str, seam: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args([verb, head, "--yes", "--confirm-unusual"])
        .current_dir(&project.tree)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", seam)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !output.status.success() && stdout.contains(&format!("CRASH-POINT {seam}")),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(matches!(project.intent(), RestoreInspection::Incomplete(_)));
}

fn run_printed_recovery(project: &Project, verb: &str, flag: &str) {
    let refusal = ckpt(&project.tree, &[verb, "main", "--dry-run", "--json"]);
    assert_eq!(refusal.code, 1, "{}{}", refusal.stdout, refusal.stderr);
    let envelope = checkpoint_format::parse_json(&refusal.stdout).unwrap();
    let advice = envelope
        .as_object()
        .unwrap()
        .get("details")
        .unwrap()
        .as_object()
        .unwrap()
        .get("recover")
        .unwrap()
        .as_str()
        .unwrap();
    let store = fs::canonicalize(&project.store).unwrap();
    let command = format!(
        "ckpt {verb} {flag} --store={}",
        checkpoint_format::shell_quote(store.to_str().unwrap())
    );
    let find = |option| {
        advice
            .split('`')
            .find(|part| *part == format!("{command} {option}"))
            .unwrap_or_else(|| panic!("missing {command} {option} in {advice}"))
    };
    let run = |command: &str| {
        let command = command.replacen(
            "ckpt",
            &checkpoint_format::shell_quote(env!("CARGO_BIN_EXE_ckpt")),
            1,
        );
        let output = Command::new("sh")
            .args(["-c", &command])
            .current_dir(&project.scratch.0)
            .env_remove("CHECKPOINT_ENV_KEY")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let before = listing(&project.tree);
    run(find("--dry-run"));
    assert_eq!(listing(&project.tree), before);

    run(&format!("{} --confirm-unusual", find("--yes")));
    assert!(matches!(project.intent(), RestoreInspection::Complete(_)));
}

#[test]
fn deletion_and_husk_resume_finish_before_receipt() {
    let project = Project::new("restore-husk");
    let husk = project.tree.join("stray");
    fs::create_dir(&husk).unwrap();
    // Stop after exactly one delete. The other file keeps the directory in
    // the resumed plan's delete set so resume must also remove its husk.
    fs::write(husk.join("a"), b"delete me").unwrap();
    fs::write(husk.join("b"), b"delete me too").unwrap();
    crash(&project, "restore-files", "main", "restore:mid-delete");
    assert_eq!(fs::read_dir(&husk).unwrap().count(), 1);
    run_printed_recovery(&project, "restore-files", "--continue");
    assert!(!husk.exists());
    assert_eq!(
        fs::read(project.tree.join("src/file")).unwrap(),
        b"saved bytes"
    );
}

#[test]
fn an_interrupted_load_accepts_the_printed_continue_and_abort() {
    for (flag, bytes, current) in [
        ("--continue", &b"saved bytes"[..], "target"),
        ("--abort", &b"working bytes"[..], "main"),
    ] {
        let project = Project::new(flag);
        project.alias_head("target");
        fs::write(project.tree.join("src/file"), b"working bytes").unwrap();
        crash(&project, "load", "target", "restore:mid-write");
        assert_eq!(
            fs::read(project.tree.join("src/file")).unwrap(),
            b"saved bytes"
        );
        project.assert_current("main");

        run_printed_recovery(&project, "load", flag);
        assert_eq!(fs::read(project.tree.join("src/file")).unwrap(), bytes);
        project.assert_current(current);
    }
}

#[test]
fn an_interrupted_take_has_manual_recovery_on_macos() {
    let project = Project::new("transferred-take");
    fs::write(project.tree.join("src/file"), b"working bytes").unwrap();
    crash(&project, "load", "main", "restore:mid-write");
    let RestoreInspection::Incomplete(mut intent) = project.intent() else {
        panic!("the interrupted restore must have an intent");
    };
    // Simulate the lineage of a take brought over from Linux.
    let target = &mut intent.lineage.as_mut().unwrap().target;
    target.verb = "take".into();
    target.scope = Some(vec!["src/file".into()]);
    checkpoint_reconcile::record_intent(&project.store.join("restore"), &intent).unwrap();
    let original_rescue = intent.rescue_head.clone().unwrap();
    for had_rescue in [true, false] {
        if !had_rescue {
            intent.rescue_head = None;
            intent.rescue_ref = checkpoint_reconcile::NOTHING_TO_RESCUE.into();
            intent.lineage.as_mut().unwrap().rescue_id = None;
            checkpoint_reconcile::record_intent(&project.store.join("restore"), &intent).unwrap();
        }
        let before = listing(&project.tree);
        let history = ckpt(&project.tree, &["undo", "--json"]);
        assert_eq!(history.code, 1, "{}", history.stderr);
        assert!(history.stderr.contains("head/interrupted-restore-present"));
        assert!(history
            .stdout
            .contains("On Linux, use the take verb with --continue"));
        assert!(!history.stdout.contains("ckpt take"), "{}", history.stdout);
        assert_eq!(listing(&project.tree), before);
        for args in [
            &["restore-files", "main", "--dry-run", "--json"][..],
            &["load", "--continue", "--json"],
        ] {
            let outcome = ckpt(&project.tree, args);
            assert_eq!(outcome.code, 1, "{}{}", outcome.stdout, outcome.stderr);
            let envelope = checkpoint_format::parse_json(&outcome.stdout).unwrap();
            let details = envelope
                .as_object()
                .unwrap()
                .get("details")
                .unwrap()
                .as_object()
                .unwrap();
            let advice = details.get("recover").and_then(JsonValue::as_str).unwrap();
            assert!(
                advice.contains(
                    "On Linux, you can finish the interrupted take with:\n  `ckpt take --continue --store="
                ),
                "{advice}"
            );
            assert!(
                advice.contains("restore-intent.json.kept")
                    && advice.contains("move it aside and keep it"),
                "{advice}"
            );
            assert!(!advice.contains("ckpt restore-files"), "{advice}");
            if had_rescue {
                assert!(advice.contains(&original_rescue), "{advice}");
            }
            assert_eq!(listing(&project.tree), before);
        }
    }
}

fn image_tests_enabled(test: &str) -> bool {
    if std::env::var_os("CKPT_TEST_HDIUTIL").is_some_and(|v| v == "1") {
        return true;
    }
    println!("SKIPPED {test}: set CKPT_TEST_HDIUTIL=1 to let it attach a disk image");
    false
}

fn attach(image: &str, mount: &Path) -> Attached {
    hdiutil(&[
        "attach",
        "-nobrowse",
        "-mountpoint",
        mount.to_str().unwrap(),
        image,
    ]);
    Attached(mount.to_path_buf())
}

fn attach_exfat(scratch: &Scratch) -> Attached {
    let image = scratch.0.join("exfat.dmg");
    let mount = scratch.0.join("volume");
    fs::create_dir(&mount).unwrap();
    let image = image.to_str().unwrap();
    hdiutil(&[
        "create", "-size", "64m", "-layout", "NONE", "-fs", "ExFAT", "-volname", "CKPTREST", image,
    ]);
    attach(image, &mount)
}

#[test]
fn a_late_mount_refuses_without_touching_the_mounted_tree() {
    if !image_tests_enabled("a_late_mount_refuses_without_touching_the_mounted_tree") {
        return;
    }
    let _images = one_image_test_at_a_time();
    let project = Project::new("restore-late-mount");
    let sub = project.tree.join("src");
    fs::write(sub.join("file"), b"working bytes").unwrap();
    let base = &project.scratch.0;
    let image = base.join("late");
    hdiutil(&[
        "create",
        "-type",
        "SPARSE",
        "-size",
        "32m",
        "-fs",
        "APFS",
        "-volname",
        "ckptlaters",
        image.to_str().unwrap(),
    ]);
    let image = image.with_extension("sparseimage");
    let image = image.to_str().unwrap();
    let staging = base.join("fill");
    fs::create_dir(&staging).unwrap();
    let filling = attach(image, &staging);
    fs::write(staging.join("file"), b"mounted bytes").unwrap();
    drop(filling);
    let heads = listing(&project.store.join("heads"));

    let signal = base.join("paused");
    let release = base.join("release");
    let seam = "restore:guard-held-before-admission";
    let mut child = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(["restore-files", "main", "--yes", "--confirm-unusual"])
        .current_dir(&project.tree)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", seam)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .env(
            "CHECKPOINT_PAUSE_TIMEOUT_MS",
            macos_support::IMAGE_PAUSE_TIMEOUT_MS,
        )
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + macos_support::seam_reach_deadline();
    while !signal.exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "restore exited before {seam}"
        );
        assert!(Instant::now() < deadline, "restore never reached {seam}");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mounted = attach(image, &sub);
    assert_eq!(fs::read(sub.join("file")).unwrap(), b"mounted bytes");
    let before = listing(&sub);
    fs::write(&release, b"").unwrap();
    let outcome = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&outcome.stderr);
    assert_eq!(outcome.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("mount-boundary") || stderr.contains("mount point"),
        "{stderr}"
    );
    assert_eq!(listing(&sub), before);
    drop(mounted);
    assert_eq!(fs::read(sub.join("file")).unwrap(), b"working bytes");
    assert_eq!(listing(&project.store.join("heads")), heads);
    assert!(matches!(project.intent(), RestoreInspection::None));
}

#[test]
fn a_non_apfs_destination_refuses_before_rescue() {
    if !image_tests_enabled("a_non_apfs_destination_refuses_before_rescue") {
        return;
    }
    let _images = one_image_test_at_a_time();
    let project = Project::new("restore-exfat");
    let mounted = attach_exfat(&project.scratch);
    let target = mounted.0.join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("sentinel"), b"keep this").unwrap();
    let dest_before = listing(&target);
    let store_before = listing(&project.store);

    for verb in VERBS {
        for flag in ["--dry-run", "--yes"] {
            let mut args = vec![
                verb,
                "main",
                "--root",
                target.to_str().unwrap(),
                "--accept-different-root",
                flag,
            ];
            let outcome = ckpt(&project.tree, &args);
            assert_eq!(outcome.code, 1, "{args:?}: {}", outcome.stderr);
            assert!(
                outcome.stderr.contains("restore/unsupported-filesystem"),
                "{}",
                outcome.stderr
            );
            assert!(
                outcome.stderr.contains("exfat") && outcome.stderr.contains("Nothing was changed"),
                "{}",
                outcome.stderr
            );
            args.push("--json");
            let json = ckpt(&project.tree, &args);
            assert_eq!(json.code, 1, "{args:?}: {}", json.stderr);
            let envelope = checkpoint_format::parse_json(&json.stdout).unwrap();
            let envelope = envelope.as_object().unwrap();
            assert_eq!(
                envelope.get("code").and_then(JsonValue::as_str),
                Some("restore/unsupported-filesystem"),
            );
            let details = envelope.get("details").unwrap().as_object().unwrap();
            assert_eq!(
                details.get("filesystem").and_then(JsonValue::as_str),
                Some("exfat")
            );
            assert_eq!(listing(&target), dest_before);
            assert_eq!(listing(&project.store), store_before);
            assert!(matches!(project.intent(), RestoreInspection::None));
        }
    }
}

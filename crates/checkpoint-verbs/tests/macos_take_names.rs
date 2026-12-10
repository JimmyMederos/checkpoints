//! Native APFS selector and store-backed rescue checks.
#![cfg(target_os = "macos")]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_capture::{CaptureRequest, IgnoreSet, MemorySink};
use checkpoint_cas::BlobReader;
use checkpoint_format::{sha256_hex, RecordId};
use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_reconcile::{
    plan_reconcile, Boundary, Conflict, LiveTreeAuthority, ManifestEntry, ReconcilePolicy,
    TreeManifest, TreeObservation,
};
use checkpoint_verbs::take::{take_files, TakeOutcome};
use common::{
    capture_files, capture_files_and_state, head_checkpoint_id, name_head, open_store, read_head,
    set_current, write_file, StoreFixture, TempDir,
};

fn take(
    store: &StoreFixture,
    root: &Path,
    selector: &str,
    dry_run: bool,
) -> Result<TakeOutcome, checkpoint_format::CheckpointError> {
    take_files(
        &store.publisher,
        "main",
        Some(root),
        &[selector],
        !dry_run,
        true,
        false,
        dry_run,
        DEFAULT_DELETE_THRESHOLDS,
    )
}

#[test]
fn the_store_rescue_captures_listed_paths_even_when_ignored() {
    let base = TempDir::new("mac-alias-rescue");
    let store = open_store(&base.0);
    let root = base.0.join("target");

    write_file(&root.join("probe"), b"case probe");
    let folds = root.join("PROBE").is_file();
    fs::remove_file(root.join("probe")).unwrap();
    let (saved, live) = if folds {
        ("src", "SRC")
    } else {
        ("Café", "Cafe\u{301}")
    };
    let entry = format!("{saved}/a");
    let live_entry = format!("{live}/a");
    write_file(&root.join(&entry), b"from checkpoint");
    write_file(
        &root.join(".ckptignore"),
        format!("/{live}/*\n/{live}\n/private\n").as_bytes(),
    );
    write_file(&root.join("another-file"), b"another rescue entry");
    let record = capture_files(&store, &root);
    name_head(&store, "main", &record);
    set_current(&store, "main");

    fs::rename(root.join(saved), root.join("temporary")).unwrap();
    fs::rename(root.join("temporary"), root.join(live)).unwrap();
    assert!(fs::read_dir(&root)
        .unwrap()
        .any(|item| item.unwrap().file_name() == live));
    write_file(&root.join(&live_entry), b"old working bytes");
    write_file(&root.join("another-file"), b"unselected working bytes");
    write_file(
        &root.join(live).join("ignored-sibling"),
        b"leave out of rescue",
    );
    write_file(&root.join("PRIVATE/notes"), b"case-variant private notes");
    let preview = take(&store, &root, &entry, true).unwrap();
    assert_eq!(preview.taking, [entry.as_str()]);

    let outcome = take(&store, &root, &entry, false).unwrap();
    assert_eq!(
        fs::read(root.join(&live_entry)).unwrap(),
        b"from checkpoint"
    );
    let head = read_head(&store, &outcome.rescue_head.unwrap());
    let id = RecordId::new(head_checkpoint_id(&head)).unwrap();
    let record = RecordStoreReader::new(&store.publisher.paths().records_dir)
        .read(&id)
        .unwrap();
    let blobs = BlobReader::new(store.publisher.paths());
    let payload = read_manifest(
        &blobs,
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .unwrap();
    let manifest = checkpoint_reconcile::TreeManifest::from_payload(&payload).unwrap();
    assert_eq!(manifest.scope().unwrap(), [entry.as_str()]);
    let entries = manifest.entries();
    assert!(entries.iter().any(|entry| match entry {
        checkpoint_reconcile::ManifestEntry::File { path, hash, .. } => {
            path == &live_entry
                && hash.as_deref() == Some(sha256_hex(b"old working bytes").as_str())
        }
        _ => false,
    }));
    assert!(!manifest.contains("another-file"));
    assert_eq!(
        fs::read(root.join("another-file")).unwrap(),
        b"unselected working bytes"
    );
    assert!(!manifest.contains(&format!("{live}/ignored-sibling")));
    assert!(!manifest.contains("PRIVATE/notes"));
    assert_eq!(
        fs::read(root.join("PRIVATE/notes")).unwrap(),
        b"case-variant private notes"
    );
    assert_eq!(
        manifest.ignore_patterns(),
        [format!("/{live}/*"), format!("/{live}"), "/private".into()]
    );

    // Test the same ignore rules with PRIVATE/notes inside the selection.
    let rooted = checkpoint_fs::PlatformRootedDir::open(&root).unwrap();
    let authority = LiveTreeAuthority::from_rooted(rooted, &root).unwrap();
    let probe = authority
        .capture_rescue_files(
            CaptureRequest {
                scope_selectors: Some(vec!["PRIVATE/notes".into()]),
                ignore: Some(IgnoreSet::explicit(
                    None,
                    manifest.ignore_patterns().to_vec(),
                )),
                ..CaptureRequest::default()
            },
            &[],
            &mut MemorySink::default(),
        )
        .unwrap();
    let probe_manifest = TreeManifest::from_payload(&probe.payload).unwrap();
    assert_eq!(probe_manifest.contains("PRIVATE/notes"), !folds);
}

#[test]
fn absolute_selectors_accept_only_a_prefix_that_opens_the_held_root() {
    let base = TempDir::new("mac-absolute-selector");
    let store = open_store(&base.0);
    let root = base.0.join("Café");
    write_file(&root.join("selected"), b"from checkpoint");
    let record = capture_files(&store, &root);
    name_head(&store, "main", &record);
    set_current(&store, "main");
    fs::remove_file(root.join("selected")).unwrap();

    let canonical_alias = base.0.join("Cafe\u{301}/selected");
    let preview = take(&store, &root, canonical_alias.to_str().unwrap(), true).unwrap();
    assert_eq!(preview.taking, ["selected"]);

    std::os::unix::fs::symlink(".", root.join("again")).unwrap();
    let recursive_alias = base.0.join("Cafe\u{301}/again");
    let missing = take(&store, &root, recursive_alias.to_str().unwrap(), true).unwrap_err();
    assert_eq!(missing.code, "take/path-not-in-checkpoint");
    let selectors = missing.detail.get("missing").unwrap().as_array().unwrap();
    assert_eq!(
        selectors[0]
            .as_object()
            .unwrap()
            .get("selector")
            .unwrap()
            .as_str(),
        Some("again")
    );

    let outer = base.0.join("outer");
    fs::create_dir(&outer).unwrap();
    let alias = outer.join("alternate-ancestor");
    std::os::unix::fs::symlink(&base.0, &alias).unwrap();
    let selector = alias.join("Café/selected");
    let preview = take(&store, &root, selector.to_str().unwrap(), true).unwrap();
    assert_eq!(preview.taking, ["selected"]);

    let upper = base.0.join("CAFÉ");
    let selector = upper.join("selected");
    if upper.is_dir() {
        let preview = take(&store, &root, selector.to_str().unwrap(), true).unwrap();
        assert_eq!(preview.taking, ["selected"]);
    } else {
        fs::create_dir(&upper).unwrap();
        let refused = take(&store, &root, selector.to_str().unwrap(), true).unwrap_err();
        assert_eq!(refused.code, "take/path-outside-root");
    }
    assert!(!root.join("selected").exists());
    assert!(common::rescue_heads(&store, "take").is_empty());
}

#[test]
fn exfat_selectors_and_planning_protect_the_same_unicode_floor() {
    const FLOOR: &str = "a\u{0345}\u{0300}";
    const SELECTOR: &str = "a\u{03B9}\u{0300}/file";

    struct Mount(PathBuf);
    impl Drop for Mount {
        fn drop(&mut self) {
            let _ = Command::new("hdiutil")
                .args(["detach", "-force"])
                .arg(&self.0)
                .output();
        }
    }
    fn image(args: &[&str]) {
        let output = Command::new("hdiutil").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "hdiutil {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let base = TempDir::new("mac-exfat-floor");
    let store = open_store(&base.0);
    let disk = base.0.join("floor.dmg");
    let mount = base.0.join("volume");
    fs::create_dir(&mount).unwrap();
    image(&[
        "create",
        "-size",
        "64m",
        "-layout",
        "NONE",
        "-fs",
        "ExFAT",
        "-volname",
        "CKPTFLOOR",
        disk.to_str().unwrap(),
    ]);
    image(&[
        "attach",
        "-nobrowse",
        "-mountpoint",
        mount.to_str().unwrap(),
        disk.to_str().unwrap(),
    ]);
    let mount = Mount(mount);
    let root = mount.0.join("target");
    fs::create_dir(&root).unwrap();
    let rooted = checkpoint_fs::PlatformRootedDir::open(&root).unwrap();
    assert!(rooted.apfs_name_policy().is_none());
    let authority = LiveTreeAuthority::from_rooted(rooted, &root).unwrap();
    assert!(!authority.apfs_names().unwrap().contains(FLOOR, SELECTOR));
    assert!(checkpoint_fs::ntfs::prefix_contains_any_case(
        FLOOR, SELECTOR
    ));
    write_file(&root.join(SELECTOR), b"protected floor content");
    write_file(&root.join("visible"), b"outside the floor");
    let boundary = checkpoint_capture::walk::Boundary::new(authority.root_real())
        .with_floor_paths(vec![authority.root_real().join(FLOOR)]);
    let observed = authority
        .walk_observed(&boundary, &checkpoint_capture::ignore::IgnoreSet::none())
        .unwrap();
    assert_eq!(
        observed
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        ["visible"]
    );

    let source = base.0.join("source");
    write_file(&source.join(SELECTOR), b"from checkpoint");
    let record = capture_files_and_state(&store, &source, &root.join(FLOOR));
    name_head(&store, "main", &record);
    set_current(&store, "main");
    let refusal = take(&store, &root, SELECTOR, true).unwrap_err();
    assert_eq!(refusal.code, "take/path-in-boundary");
    assert_eq!(
        refusal.detail.get("boundary").and_then(|v| v.as_str()),
        Some("state-lane-floor")
    );

    let manifest = TreeManifest::new(
        None,
        Vec::new(),
        None,
        vec![ManifestEntry::File {
            path: SELECTOR.into(),
            hash: Some(sha256_hex(b"from checkpoint")),
            size: Some(b"from checkpoint".len() as u64),
            mode: None,
        }],
    )
    .unwrap();
    let policy = ReconcilePolicy {
        floor_prefixes: vec![FLOOR.into()],
        ..ReconcilePolicy::default()
    }
    .for_live_destination(&authority);
    let plan = plan_reconcile(&manifest, &TreeObservation::empty(), &policy).unwrap();
    assert!(plan.effects.is_empty());
    assert!(matches!(
        plan.conflicts.as_slice(),
        [Conflict::InertByBoundary { path, boundary: Boundary::StateFloor }] if path == SELECTOR
    ));
    assert_eq!(
        fs::read(root.join(SELECTOR)).unwrap(),
        b"protected floor content"
    );
}

#[test]
fn the_first_restore_syncs_the_store_root_before_using_its_guard() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::PlatformRootedDir;
    use std::io;
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    for fail_first_sync in [false, true] {
        let tick = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = TempDir::new(&format!("mac-first-restore-{tick}"));
        let store = open_store(&base.0);
        let root = base.0.join("target");
        let file = root.join("selected");
        write_file(&file, b"from checkpoint");
        let record = capture_files(&store, &root);
        name_head(&store, "main", &record);
        set_current(&store, "main");
        fs::remove_file(&file).unwrap();
        assert!(fs::read_dir(&root).unwrap().next().is_none());

        let control = store.store_root.join("restore");
        assert!(!control.exists(), "the store has never had a restore guard");
        let store_id = PlatformRootedDir::open(&store.store_root)
            .unwrap()
            .identity();
        let observations = Arc::new(Mutex::new(Vec::new()));
        let _hook = observe({
            let observations = Arc::clone(&observations);
            let control = control.clone();
            let file = file.clone();
            move |id| {
                if id == store_id {
                    let mut seen = observations.lock().unwrap();
                    let first = seen.is_empty();
                    seen.push((
                        control.is_dir(),
                        control.join("restore-intent.json").exists(),
                        file.exists(),
                    ));
                    if first && fail_first_sync {
                        return Err(io::Error::from_raw_os_error(5)); // EIO
                    }
                }
                Ok(())
            }
        });

        let first = take(&store, &root, "selected", false);
        if fail_first_sync {
            let error = first.unwrap_err();
            assert_eq!(error.code, "restore/guard-unusable", "{error}");
            assert!(error.message.contains("EIO"), "{error}");
            assert!(!control.join("restore-intent.json").exists());
            assert!(!file.exists());
            // The existing but unconfirmed control directory still needs
            // the parent barrier when the restore is retried.
            take(&store, &root, "selected", false).unwrap();
        } else {
            first.unwrap();
        }

        let pre_effect_syncs = 1 + usize::from(fail_first_sync);
        let seen = observations.lock().unwrap();
        assert!(seen.len() >= pre_effect_syncs, "{seen:?}");
        assert!(
            seen[..pre_effect_syncs]
                .iter()
                .all(|&state| state == (true, false, false)),
            "{seen:?}"
        );
        assert_eq!(fs::read(&file).unwrap(), b"from checkpoint");
        assert!(control.join("restore-intent.json").is_file());
    }
}

#[test]
fn an_unsynced_abort_completion_points_back_to_the_original_tree() {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    use checkpoint_format::late_warnings::{take_late_warnings, LateWarning};
    use checkpoint_fs::{directory_sync_test::observe, PlatformRootedDir};
    use checkpoint_reconcile::describe::{
        inspect_intent, record_intent, RestoreInspection, RestorePhase,
    };
    use checkpoint_verbs::interrupted::{abort_run, continue_run, open_restore, Resolution};
    use checkpoint_verbs::take::take_files_with;

    let tick = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = TempDir::new(&format!("mac-abort-completion-{tick}"));
    let store = open_store(&base.0);
    let root = base.0.join("target");
    let file = root.join("selected");
    write_file(&file, b"B from checkpoint");
    let record = capture_files(&store, &root);
    name_head(&store, "main", &record);
    set_current(&store, "main");
    write_file(&file, b"A before restore");

    let control = store.store_root.join("restore");
    fs::create_dir(&control).unwrap();
    let control_id = PlatformRootedDir::open(&control).unwrap().identity();
    let writing = Arc::new(Mutex::new(None));
    let fail_complete = Arc::new(AtomicBool::new(false));
    let hook = observe({
        let writing = Arc::clone(&writing);
        let fail_complete = Arc::clone(&fail_complete);
        let control = control.clone();
        move |id| {
            if id == control_id {
                match inspect_intent(&control).unwrap() {
                    RestoreInspection::Incomplete(intent)
                        if intent.phase == RestorePhase::Writing =>
                    {
                        *writing.lock().unwrap() = Some(*intent);
                    }
                    RestoreInspection::Complete(_) if fail_complete.load(Ordering::Relaxed) => {
                        return Err(io::Error::from_raw_os_error(5)); // EIO
                    }
                    _ => {}
                }
            }
            Ok(())
        }
    });
    let resolve = |resolution| {
        let open = open_restore(
            &store.store_root,
            checkpoint_reconcile::VERB_TAKE,
            resolution,
            &[],
        )
        .unwrap();
        let run = match resolution {
            Resolution::Abort => abort_run(&store.publisher, &open),
            Resolution::Continue => continue_run(&store.publisher, &open),
        }
        .unwrap();
        take_files_with(
            &store.publisher,
            "main",
            Some(&root),
            &[],
            true,
            true,
            false,
            false,
            DEFAULT_DELETE_THRESHOLDS,
            &run,
        )
        .unwrap();
    };

    take(&store, &root, "selected", false).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"B from checkpoint");
    let forward = writing.lock().unwrap().take().unwrap();
    record_intent(&control, &forward).unwrap();
    assert!(take_late_warnings().is_empty());
    fail_complete.store(true, Ordering::Relaxed);
    resolve(Resolution::Abort);
    assert_eq!(fs::read(&file).unwrap(), b"A before restore");
    assert!(matches!(
        inspect_intent(&control).unwrap(),
        RestoreInspection::Complete(_)
    ));
    let warnings = take_late_warnings();
    let [LateWarning::Typed(warning)] = warnings.as_slice() else {
        panic!("expected one typed warning, got {warnings:?}");
    };
    assert_eq!(warning.code, "restore/intent-not-durable");
    let expected_recovery = format!(
        "ckpt take --abort --store={} --yes",
        checkpoint_format::shell_quote(store.store_root.to_str().unwrap())
    );
    assert!(warning
        .message
        .contains(&format!("run `{expected_recovery}` to finish it")));
    assert!(!warning.message.contains("--continue"));
    let recovery = match warning
        .detail
        .get("recover")
        .and_then(|value| value.as_str())
    {
        Some(command) if command == expected_recovery => Resolution::Abort,
        command => panic!("unexpected recovery command {command:?}"),
    };
    let abort_writing = writing.lock().unwrap().take().unwrap();
    assert!(
        abort_writing
            .lineage
            .as_ref()
            .unwrap()
            .durability_unconfirmed
    );
    assert_eq!(abort_writing.lineage.as_ref().unwrap().attempt, 2);
    drop(hook);

    // Model loss of the Complete rename, then require the advertised command
    // to select the original rescue even if the live file has changed again.
    record_intent(&control, &abort_writing).unwrap();
    write_file(&file, b"B from checkpoint");
    resolve(recovery);
    assert_eq!(fs::read(&file).unwrap(), b"A before restore");
    assert!(matches!(
        inspect_intent(&control).unwrap(),
        RestoreInspection::Complete(_)
    ));
    assert!(take_late_warnings().is_empty());
}

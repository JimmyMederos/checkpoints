#![cfg(test)]

use std::path::Path;

fn test_authority(root: &Path) -> checkpoint_reconcile::LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    checkpoint_reconcile::LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

mod cases {
    use super::test_authority;
    use std::path::{Path, PathBuf};

    use crate::plan::{
        build_restore_plan, captured_paths, floors_inside_root, in_selection, near_misses,
    };
    use checkpoint_capture::payload::CaptureRequest;
    use checkpoint_format::{JsonObject, JsonValue, RecordId};
    use checkpoint_history::lanes::{read_manifest, FILES_LANE};
    use checkpoint_reconcile::announce::CapturedPaths;
    use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney};
    use checkpoint_store::Publisher;
    use std::sync::atomic::{AtomicU64, Ordering};

    // ---------------------------------------------------------------------
    // Disposable fixtures (mirrors crates/checkpoint-diff tests/tree_form.rs)
    // ---------------------------------------------------------------------

    fn unique_temp(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-verbs-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            TempDir {
                path: unique_temp(label),
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = checkpoint_testdir::remove_tree(&self.path);
        }
    }

    fn clock() -> String {
        "2026-04-05T06:07:08.000Z".to_string()
    }

    /// A disposable store + one saved snapshot of a seeded project root.
    struct Fixture {
        project: TempDir,
        store: TempDir,
        record_id: String,
    }

    fn fixture(label: &str, seed: impl FnOnce(&Path)) -> Fixture {
        let project = TempDir::new(&format!("{label}-proj"));
        seed(&project.path);
        let store = TempDir::new(&format!("{label}-store"));
        checkpoint_store::init_store(&store.path, "verbs-project", "verbs-root", || {
            1_767_225_600_000
        })
        .unwrap();
        let publisher = Publisher::open(&store.path).unwrap();
        let mut journey = SaveJourney {
            publisher: &publisher,
            project_id: "verbs-project",
            root_id: "verbs-root",
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            now: &clock,
            files: Some(FilesJourneySpec {
                root_path: project.path.clone(),
                request: CaptureRequest {
                    store_root: Some(store.path.clone()),
                    ..Default::default()
                },
            }),
            env: None,
            state: None,
            parent: None,
        };
        let receipt = save_journey(&mut journey).unwrap();
        // save_journey moves no head; the record id IS the ref.
        let record_id = receipt.save.record.id().as_str().to_string();
        Fixture {
            project,
            store,
            record_id,
        }
    }

    fn seed_small(base: &Path) {
        std::fs::write(base.join("a.txt"), b"alpha\n").unwrap();
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub/b.txt"), b"beta\n").unwrap();
    }

    /// The saved files-lane payload, read back through the store's own
    /// read model.
    fn files_payload(fixture: &Fixture) -> JsonValue {
        payload_of(&fixture.store.path, &fixture.record_id)
    }

    fn payload_of(store: &Path, record: &str) -> JsonValue {
        let reader = checkpoint_history::store::StoreReader::new(store);
        let from = reader.resolve(Some(record)).unwrap();
        let record_id = RecordId::new(from.id).unwrap();
        let record = reader.records.read(&record_id).unwrap();
        read_manifest(&reader.blobs, &reader.registry, &record, FILES_LANE).unwrap()
    }

    fn publisher_of(fixture: &Fixture) -> Publisher {
        Publisher::open(&fixture.store.path).unwrap()
    }

    // ---------------------------------------------------------------------
    // floors_inside_root
    // ---------------------------------------------------------------------

    #[test]
    fn floors_inside_root_keeps_inside_drops_equal_and_outside() {
        let root = unique_temp("floor-root");
        let _root = checkpoint_testdir::TestDir::adopt(root.clone());
        let inside = root.join("state/floor.json");
        let outside = checkpoint_testdir::TestDir::adopt(unique_temp("floor-outside"));
        let outside = outside.join("f.json");

        let mk = |p: &str| {
            JsonValue::Object(JsonObject::from([("path", JsonValue::from(p.to_string()))]))
        };
        let floors = vec![
            mk(&inside.display().to_string()),
            mk(&root.display().to_string()), // IS the root → excluded
            mk(&outside.display().to_string()),
            mk(""),          // non-empty string law
            JsonValue::Null, // no object → skipped
            mk(&root.join("./x/../rel-floor").display().to_string()),
        ];
        let got = floors_inside_root(&root, &floors);
        assert_eq!(got.len(), 2);
        assert!(got.contains(&inside));
        assert!(got.contains(&root.join("rel-floor")));
        assert!(!got.contains(&root));
    }

    // ---------------------------------------------------------------------
    // in_selection
    // ---------------------------------------------------------------------

    #[test]
    fn selection_is_exact_or_dir_prefix_never_substring() {
        let selectors = vec!["src/app".to_string()];
        assert!(in_selection(&selectors, "src/app"));
        assert!(in_selection(&selectors, "src/app/main.rs"));
        // NO SUBSTRING-SIBLING law: src/app does not reach src/apple.txt.
        assert!(!in_selection(&selectors, "src/apple.txt"));
        assert!(!in_selection(&selectors, "src"));
        // "" selects the whole root.
        assert!(in_selection(&[String::new()], "anything/at/all"));
    }

    #[test]
    fn near_misses_fold_case_cap_at_five() {
        let paths: Vec<String> = ["Sub/b.txt", "SUB/c.txt", "sub/deep/d.txt", "other.txt"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // Case-folded equality hits.
        assert_eq!(
            near_misses(&paths, "sub/b.TXT"),
            vec!["Sub/b.txt".to_string()]
        );
        // Direct children of the selector count too (case-sensitive prefix).
        let children = near_misses(&paths, "sub");
        assert!(children.contains(&"sub/deep/d.txt".to_string()));
        assert!(!children.contains(&"other.txt".to_string()));
        // Max 5.
        let many: Vec<String> = (0..8).map(|i| format!("sub/f{i}.txt")).collect();
        assert_eq!(near_misses(&many, "sub").len(), 5);
    }

    // ---------------------------------------------------------------------
    // captured_paths over a real disposable publisher
    // ---------------------------------------------------------------------

    #[test]
    fn captured_paths_enumerates_a_saved_snapshot_and_empty_store() {
        // An EMPTY store is a real enumerated-empty, not cannot-tell.
        let empty = TempDir::new("captured-empty");
        checkpoint_store::init_store(&empty.path, "p", "r", || 0).unwrap();
        let publisher = Publisher::open(&empty.path).unwrap();
        match captured_paths(&publisher).expect("records dir present") {
            CapturedPaths::Enumerated(set) => assert!(set.is_empty()),
            CapturedPaths::CannotTell { reason } => {
                panic!("an empty store enumerates fine, got: {reason}")
            }
        }

        let fx = fixture("captured", seed_small);
        let publisher = publisher_of(&fx);
        match captured_paths(&publisher).expect("records dir present") {
            CapturedPaths::Enumerated(set) => {
                assert!(set.contains("a.txt"), "{set:?}");
                assert!(set.contains("sub/b.txt"), "{set:?}");
            }
            CapturedPaths::CannotTell { reason } => {
                panic!("a healthy store enumerates, got: {reason}")
            }
        }
    }

    #[test]
    fn a_missing_records_dir_refuses_instead_of_enumerating_nothing() {
        // An absent records directory is not an empty store: answering with
        // an empty set would make every delete look "never captured".
        let fx = fixture("captured-absent", seed_small);
        let publisher = publisher_of(&fx);
        std::fs::remove_dir_all(&publisher.paths().records_dir).unwrap();
        let err = match captured_paths(&publisher) {
            Err(err) => err,
            Ok(_) => panic!("a missing records dir must refuse"),
        };
        assert_eq!(err.code, "restore/captured-paths-absent");
    }

    // ---------------------------------------------------------------------
    // build_restore_plan
    // ---------------------------------------------------------------------

    #[test]
    fn build_restore_plan_plans_the_whole_payload_onto_the_same_tree() {
        let fx = fixture("plan-happy", seed_small);
        let payload = files_payload(&fx);
        let publisher = publisher_of(&fx);

        let authority = test_authority(&fx.project.path);
        let planned = build_restore_plan(
            &publisher,
            &payload,
            &fx.project.path,
            &authority,
            None,
            Vec::new(),
            None,
            false,
        )
        .unwrap();

        // Every seeded row parsed strictly — including files whose bytes
        // already match (no effect row exists for them; the entry list MUST
        // still be complete so chmod repair survives).
        let mut names: Vec<&str> = planned.plan.entries.iter().map(|e| e.path()).collect();
        names.sort();
        assert_eq!(names, vec!["a.txt", "sub/b.txt"]);
        // Nothing changed since capture: nothing deleted, nothing left alone.
        assert!(planned.plan.delete_paths.is_empty());
        assert!(planned.left_alone.is_empty());
        assert!(planned.plan.root_override.is_none());
        // The payload's root identity echoes back.
        assert_eq!(
            planned.files_root_id.as_deref(),
            payload
                .as_object()
                .unwrap()
                .get("root_id")
                .and_then(JsonValue::as_str)
        );
        // source_tip stays caller-owned.
        assert!(planned.plan.source_tip.is_none());
    }

    #[test]
    fn build_restore_plan_scopes_entries_and_disarms_deletes() {
        let fx = fixture("plan-scoped", seed_small);
        let payload = files_payload(&fx);
        let publisher = publisher_of(&fx);

        // Strays inside the selection would be deleted by a whole-root
        // plan but are merely KEPT and NAMED here; strays OUTSIDE the
        // selection are not named at all.
        std::fs::write(fx.project.path.join("sub/stray.txt"), b"stray\n").unwrap();
        std::fs::write(fx.project.path.join("unselected.txt"), b"x\n").unwrap();

        let authority = test_authority(&fx.project.path);
        let planned = build_restore_plan(
            &publisher,
            &payload,
            &fx.project.path,
            &authority,
            None,
            Vec::new(),
            Some(vec!["sub".to_string()]),
            false,
        )
        .unwrap();

        let names: Vec<&str> = planned.plan.entries.iter().map(|e| e.path()).collect();
        assert_eq!(names, vec!["sub/b.txt"]);
        // Deletes disarmed under any effective scope; in-selection strays
        // NAMED, out-of-selection ones silent.
        assert!(planned.plan.delete_paths.is_empty());
        assert_eq!(planned.left_alone, vec!["sub/stray.txt".to_string()]);
    }

    /// A checkpoint can hold a path its own ignore rules cover (a rescue
    /// does). A restore writes there, so the plan sees what is there now and
    /// the rescue holds it before it is replaced.
    /// What lies beside it is not looked at, readable or not.
    #[cfg(unix)]
    #[test]
    fn a_held_path_under_an_ignored_directory_is_planned_and_never_lost() {
        use crate::restore_files::{restore_files, RestoreFilesRequest};
        use std::os::unix::fs::PermissionsExt;

        let fx = fixture("plan-held-ignored", |base| {
            seed_small(base);
            std::fs::create_dir_all(base.join("data")).unwrap();
            std::fs::write(base.join("data/held"), b"saved\n").unwrap();
        });
        let publisher = publisher_of(&fx);
        let mut payload = files_payload(&fx);
        let JsonValue::Object(object) = &mut payload else {
            panic!("a files payload")
        };
        object.set(
            "ignore",
            JsonValue::Object(JsonObject::from([
                ("source", JsonValue::from(".ckptignore")),
                ("patterns", JsonValue::Array(vec![JsonValue::from("/data")])),
            ])),
        );
        let record = checkpoint_store::save::checkpoint_with_source_reader(
            &publisher,
            "verbs-project",
            "verbs-root",
            || 1_767_225_600_000,
            &checkpoint_store::CheckpointArgs {
                lanes: vec![("files".to_string(), payload.clone())],
                producer_app: "test",
                producer_version: "0",
                ts: &clock(),
                parent: None,
                head: None,
                promote: false,
                source_tree: None,
                message: None,
            },
            &|_, _| Ok(None),
        )
        .unwrap()
        .record
        .id()
        .as_str()
        .to_string();

        let root = &fx.project.path;
        std::fs::write(root.join("data/held"), b"in no checkpoint\n").unwrap();
        std::fs::write(root.join("data/12:30"), b"x").unwrap();
        std::fs::create_dir_all(root.join("data/private")).unwrap();
        let private = root.join("data/private");
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o000)).unwrap();

        let planned = build_restore_plan(
            &publisher,
            &payload,
            root,
            &test_authority(root),
            None,
            Vec::new(),
            None,
            false,
        )
        .unwrap();
        let rows =
            |key: &str| checkpoint_format::stringify_json(planned.wire.get(key).unwrap()).unwrap();
        assert!(rows("update").contains("data/held"), "{}", rows("update"));
        for left in ["data/12:30", "data/private"] {
            assert!(rows("protected_by_ignore").contains(left), "{left}");
        }
        assert!(planned.plan.delete_paths.is_empty());

        let result = restore_files(&RestoreFilesRequest {
            publisher: &publisher,
            source_id: &record,
            source_head: None,
            reference: &record,
            root,
            accept_different_root: false,
            dry_run: false,
            yes: true,
            confirm_unusual: true,
            thresholds: checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
            run: &crate::interrupted::RestoreRun::default(),
        });
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        let held = std::fs::read(root.join("data/held")).unwrap();
        let executed = result.unwrap().executed.expect("a confirmed run");
        assert_eq!(held, b"saved\n");
        let rescue = executed.rescue_head.expect("a rescue head");
        let rescue = crate::rescue_core::resolve_head_record_id(&publisher.paths().root, &rescue);
        let rescued = payload_of(&publisher.paths().root, &rescue.unwrap());
        let hash = checkpoint_format::sha256_hex(b"in no checkpoint\n");
        let entries = checkpoint_reconcile::manifest::TreeManifest::from_payload(&rescued).unwrap();
        assert!(
            entries.entries().iter().any(|entry| matches!(
                entry,
                checkpoint_reconcile::ManifestEntry::File { path, hash: Some(held), .. }
                    if path == "data/held" && *held == hash
            )),
            "the rescue holds what was there"
        );
        assert!(!entries.contains("data/12:30"));
    }

    /// STORE ALIAS: the project and the store inside it are named
    /// through a symlinked ANCESTOR. Execution joins onto the authority's
    /// canonical root, so a lexical store boundary would never match and a
    /// restore could unlink inside the store. The plan must carry the
    /// boundary in the canonical namespace, and execution-time resolution
    /// must call the store file protected.
    #[cfg(unix)]
    #[test]
    fn build_restore_plan_realizes_a_store_reached_through_a_symlinked_ancestor() {
        let fx = fixture("plan-alias", seed_small);
        let payload = files_payload(&fx);
        let publisher = publisher_of(&fx);

        // A store-shaped directory INSIDE the project, with a file in it.
        let inner_store = fx.project.path.join("inner-store");
        std::fs::create_dir_all(&inner_store).unwrap();
        std::fs::write(inner_store.join("precious.bin"), b"store bytes").unwrap();

        // Alias: holder/via -> the project's real parent directory.
        let holder = TempDir::new("plan-alias-holder");
        let via = holder.path.join("via");
        std::os::unix::fs::symlink(fx.project.path.parent().unwrap(), &via).unwrap();
        let project_name = fx.project.path.file_name().unwrap();
        let aliased_project = via.join(project_name);
        let aliased_store = aliased_project.join("inner-store");

        let authority = test_authority(&aliased_project);
        let planned = build_restore_plan(
            &publisher,
            &payload,
            &aliased_project,
            &authority,
            Some(&aliased_store),
            vec![aliased_project.join("sub/b.txt")],
            None,
            // Root identity is path-derived, so the alias reads as another
            // root; consent to that, the boundary is what is under test.
            true,
        )
        .unwrap();

        let real_store = std::fs::canonicalize(&inner_store).unwrap();
        assert_eq!(
            planned.plan.store_root_real.as_deref(),
            Some(real_store.as_path())
        );
        assert_eq!(planned.plan.floor_paths.len(), 1);
        assert!(planned.plan.floor_paths[0].starts_with(authority.root_real()));

        // Execution-time resolution refuses to treat the store file as a
        // deletable tree file.
        let resolution = checkpoint_reconcile::resolve::resolve_for_unlink(
            &authority,
            "inner-store/precious.bin",
            planned.plan.store_root_real.as_deref(),
            &planned.plan.floor_paths,
        );
        match resolution {
            checkpoint_reconcile::resolve::UnlinkResolution::Protected { boundary, .. } => {
                assert_eq!(boundary, "checkpoint-store")
            }
            other => panic!("store file must be protected, got {other:?}"),
        }
    }

    #[test]
    fn build_restore_plan_refuses_a_different_root_without_consent() {
        let fx = fixture("plan-root", seed_small);
        let payload = files_payload(&fx);
        let publisher = publisher_of(&fx);

        // An unrelated fresh directory has a different root identity.
        let elsewhere = TempDir::new("plan-root-other");
        let authority = test_authority(&elsewhere.path);
        let err = build_restore_plan(
            &publisher,
            &payload,
            &elsewhere.path,
            &authority,
            None,
            Vec::new(),
            None,
            false,
        );
        assert!(err.is_err());
        assert_eq!(
            err.err().map(|e| e.code).unwrap_or_default(),
            "files/root-mismatch"
        );
    }

    #[cfg(unix)]
    #[test]
    fn frozen_plan_keeps_existing_links_out_of_create_update_and_chmod() {
        use std::os::unix::fs::symlink;

        let fx = fixture("plan-link", |root| {
            std::fs::write(root.join("target-a"), b"a").unwrap();
            symlink("target-a", root.join("link")).unwrap();
        });
        std::fs::remove_file(fx.project.path.join("link")).unwrap();
        symlink("target-b", fx.project.path.join("link")).unwrap();
        let payload = files_payload(&fx);
        let publisher = publisher_of(&fx);
        let authority = test_authority(&fx.project.path);
        let planned = build_restore_plan(
            &publisher,
            &payload,
            &fx.project.path,
            &authority,
            None,
            Vec::new(),
            None,
            false,
        )
        .unwrap();
        for key in ["create", "update", "chmod"] {
            assert!(!planned
                .wire
                .get(key)
                .and_then(JsonValue::as_array)
                .unwrap()
                .iter()
                .any(|value| value.as_str() == Some("link")));
        }
    }

    #[test]
    fn frozen_plan_names_legacy_manifest_boundary_rows_with_reason() {
        let fx = fixture("plan-legacy-boundary", seed_small);
        let mut payload = files_payload(&fx).into_object().unwrap();
        let mut entries = payload.get("entries").unwrap().as_array().unwrap().to_vec();
        let mut legacy = entries[0].as_object().unwrap().clone();
        legacy.set("path", JsonValue::from(".git/config"));
        entries.push(JsonValue::Object(legacy));
        payload.set("entries", JsonValue::Array(entries));
        let publisher = publisher_of(&fx);
        let authority = test_authority(&fx.project.path);
        let planned = build_restore_plan(
            &publisher,
            &JsonValue::Object(payload),
            &fx.project.path,
            &authority,
            None,
            Vec::new(),
            None,
            false,
        )
        .unwrap();
        let rows = planned
            .wire
            .get("inert_by_boundary")
            .and_then(JsonValue::as_array)
            .unwrap();
        assert_eq!(
            rows,
            &[JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(".git/config")),
                ("reason", JsonValue::from("protected boundary")),
            ]))]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unreadable_selected_directory_gives_the_same_observe_error_for_dir_and_child() {
        use std::os::unix::fs::PermissionsExt;

        let fx = fixture("plan-unreadable-child", seed_small);
        let payload = files_payload(&fx);
        let publisher = publisher_of(&fx);
        let sub = fx.project.path.join("sub");
        let original = std::fs::metadata(&sub).unwrap().permissions();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();

        let authority = test_authority(&fx.project.path);
        let dir_err = build_restore_plan(
            &publisher,
            &payload,
            &fx.project.path,
            &authority,
            None,
            Vec::new(),
            Some(vec!["sub".into()]),
            false,
        )
        .unwrap_err();
        let child_err = build_restore_plan(
            &publisher,
            &payload,
            &fx.project.path,
            &authority,
            None,
            Vec::new(),
            Some(vec!["sub/b.txt".into()]),
            false,
        )
        .unwrap_err();
        std::fs::set_permissions(&sub, original).unwrap();

        assert_eq!(dir_err.code, "verbs/observe-failed", "{dir_err}");
        assert!(
            dir_err.message.contains("files/unreadable-directory"),
            "{dir_err}"
        );
        assert_eq!(child_err.code, dir_err.code, "{child_err}");
        assert_eq!(child_err.message, dir_err.message);
    }
}

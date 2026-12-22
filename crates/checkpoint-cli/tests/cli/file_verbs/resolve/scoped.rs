use checkpoint_format::{JsonObject, JsonValue, RecordId};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_store::{checkpoint, CheckpointArgs, Publisher};

use super::super::load_edges::run_printed_command;
use super::super::support::assert_short_restore_advice;
use super::*;

fn scoped_checkpoint(temp: &TempDir, selector: &str) {
    let publisher = Publisher::open(&temp.0.join(".checkpoints")).unwrap();
    let paths = publisher.paths();
    let head = HeadStoreReader::new(&paths.heads_dir, &paths.current_file)
        .read("main")
        .unwrap();
    let id = RecordId::from_json_field(head.as_object().unwrap().get("checkpoint_id")).unwrap();
    let record = RecordStoreReader::new(&paths.records_dir)
        .read(&id)
        .unwrap();
    let mut payload = read_manifest(
        publisher.blob_reader().unwrap(),
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .unwrap()
    .into_object()
    .unwrap();
    let entries = payload
        .get("entries")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| {
            let path = row
                .as_object()
                .unwrap()
                .get("path")
                .unwrap()
                .as_str()
                .unwrap();
            checkpoint_capture::in_selection(&[selector.to_string()], path)
        })
        .cloned()
        .collect();
    payload.set("entries", JsonValue::Array(entries));
    payload.set(
        "scope",
        JsonValue::Object(JsonObject::from([(
            "selectors",
            JsonValue::Array(vec![JsonValue::from(selector)]),
        )])),
    );
    checkpoint(
        &publisher,
        record.project_id().unwrap(),
        record.root_id().unwrap(),
        || 1_767_225_600_000,
        &CheckpointArgs::new(
            vec![(FILES_LANE.to_string(), JsonValue::Object(payload))],
            "2026-08-25T12:00:00.000Z",
        ),
    )
    .unwrap();
}

fn interrupt(temp: &TempDir, verb: &str, selected_file: &str) {
    let crashed = run_crash(
        &temp.0,
        "restore:mid-write",
        &[
            verb,
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert!(
        crashed.stdout.contains("CRASH-POINT restore:mid-write"),
        "{}{}",
        crashed.stdout,
        crashed.stderr
    );
    assert_eq!(phase(temp), "writing");
    assert_eq!(
        files(temp)[selected_file],
        format!("saved {selected_file}\n")
    );
}

fn resolve_printed(temp: &TempDir, verb: &str, flag: &str) -> String {
    let blocked = run(&temp.0, &[verb, "main", "--root", "./work", "--dry-run"]);
    assert_eq!(blocked.code, 1, "{}", blocked.stderr);
    let command = assert_short_restore_advice(&blocked.stderr)
        .into_iter()
        .find(|line| line.starts_with(&format!("ckpt {verb} {flag}")) && line.ends_with(" --yes"))
        .unwrap_or_else(|| panic!("{}", blocked.stderr));
    let stdout = run_printed_command(&temp.0, &format!("{command} --confirm-unusual"));
    assert_eq!(phase(temp), "complete");
    stdout
}

#[test]
fn scoped_abort_with_an_empty_rescue_keeps_unselected_files() {
    for verb in ["load", "restore-files"] {
        let temp = project(&format!("{verb}-empty-scoped-rescue"));
        let selected = "dir/d.txt";
        scoped_checkpoint(&temp, selected);
        edit_all(&temp);
        std::fs::remove_file(temp.0.join("work").join(selected)).unwrap();
        interrupt(&temp, verb, selected);
        let intent = record(&temp);
        assert_eq!(
            field(&intent, &["rescue_ref"]).as_str(),
            Some("nothing-to-rescue")
        );
        assert_eq!(
            field(&intent, &["lineage", "scope"]).as_array().unwrap(),
            &[JsonValue::from(selected)]
        );
        write(&temp, "b.txt", "changed after the interruption\n");
        let mut before = files(&temp);
        before.remove(selected);
        let receipt = resolve_printed(&temp, verb, "--abort");
        assert!(
            receipt.contains("nothing to rescue in the selection"),
            "{receipt}"
        );
        assert_eq!(files(&temp), before, "{verb}");
        assert!(
            temp.0.join("work/dir").is_dir(),
            "{verb} pruned an unselected directory"
        );
    }
}

#[test]
fn abort_and_continue_of_a_directory_selection_preserve_unselected_bytes() {
    for verb in ["load", "restore-files"] {
        for flag in ["--abort", "--continue"] {
            let temp = project(&format!("{verb}-{flag}-directory-selection"));
            scoped_checkpoint(&temp, "dir");
            edit_all(&temp);
            interrupt(&temp, verb, "dir/d.txt");
            let intent = record(&temp);
            assert!(field(&intent, &["lineage", "rescue_id"]).as_str().is_some());
            assert_eq!(
                field(&intent, &["lineage", "scope"]).as_array().unwrap(),
                &[JsonValue::from("dir")]
            );
            write(&temp, "b.txt", "changed after the interruption\n");
            write(&temp, "new.txt", "created after the interruption\n");
            let mut expected = files(&temp);
            write(&temp, "dir/d.txt", "edited during the interruption\n");
            if flag == "--abort" {
                expected.insert("dir/d.txt".into(), "edited dir/d.txt\n".into());
            }
            let receipt = resolve_printed(&temp, verb, flag);
            if flag == "--abort" {
                assert!(
                    receipt.contains("within the recorded selection"),
                    "{receipt}"
                );
            }
            assert_eq!(files(&temp), expected, "{verb} {flag}");
        }
    }
}

#[test]
fn a_partial_rescue_remains_scoped_when_named_directly() {
    let temp = project("load-partial-rescue-directly");
    scoped_checkpoint(&temp, "dir/d.txt");
    edit_all(&temp);
    interrupt(&temp, "load", "dir/d.txt");
    let intent = record(&temp);
    let id = field(&intent, &["lineage", "rescue_id"]).as_str().unwrap();
    let head = field(&intent, &["rescue_head"]).as_str().unwrap();
    resolve_printed(&temp, "load", "--abort");
    let expected = files(&temp);
    let by_id = run(&temp.0, &["load", id, "--root", "./work", "--yes"]);
    assert_eq!(by_id.code, 1, "{}", by_id.stdout);
    assert_eq!(files(&temp), expected);

    for (verb, reference) in [("restore-files", id), ("load", head)] {
        write(&temp, "dir/d.txt", "later edit\n");
        let before = files(&temp);
        let consent = run(&temp.0, &[verb, reference, "--root", "./work"]);
        assert_eq!(consent.code, 1, "{}", consent.stderr);
        assert!(
            consent.stderr.contains("recorded selection"),
            "{}",
            consent.stderr
        );
        assert_eq!(files(&temp), before);
        let restored = run(&temp.0, &[verb, reference, "--root", "./work", "--yes"]);
        assert_eq!(restored.code, 0, "{}", restored.stderr);
        assert_eq!(files(&temp), expected);
    }
}

/// Mint a rescue head whose FILES manifest carries `scope.selectors`, optional
/// `scope.resolved_selectors`, and the exact `(path, text)` entries supplied.
fn mint_scoped_rescue_head(
    temp: &TempDir,
    head_name: &str,
    selectors: &[&str],
    resolved_selectors: Option<&[&str]>,
    entries: &[(&str, &str)],
) -> (String, String) {
    use checkpoint_store::{fork, ForkArgs};

    let publisher = Publisher::open(&temp.0.join(".checkpoints")).unwrap();
    let paths = publisher.paths();
    let main_head = HeadStoreReader::new(&paths.heads_dir, &paths.current_file)
        .read("main")
        .unwrap();
    let main_id =
        RecordId::from_json_field(main_head.as_object().unwrap().get("checkpoint_id")).unwrap();
    let main_record = RecordStoreReader::new(&paths.records_dir)
        .read(&main_id)
        .unwrap();
    fork(
        &publisher,
        || 1_767_225_600_000,
        &ForkArgs {
            at_record: main_id.as_str(),
            new_name: Some(head_name),
            set_current: false,
            confirm: true,
            rescue: true,
        },
    )
    .unwrap();

    let mut manifest_entries = Vec::new();
    for (path, text) in entries {
        let published = publisher.publish_bytes("files", text.as_bytes()).unwrap();
        manifest_entries.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(*path)),
            ("kind", JsonValue::from("file")),
            ("size", JsonValue::Int(text.len() as i64)),
            ("hash", JsonValue::from(published.hash.as_str())),
            ("mode", JsonValue::Int(0o644)),
        ])));
    }
    let mut scope = JsonObject::from([(
        "selectors",
        JsonValue::Array(selectors.iter().map(|s| JsonValue::from(*s)).collect()),
    )]);
    if let Some(resolved) = resolved_selectors {
        scope.set(
            "resolved_selectors",
            JsonValue::Array(resolved.iter().map(|s| JsonValue::from(*s)).collect()),
        );
    }
    let payload = JsonValue::Object(JsonObject::from([
        (
            "root_id",
            JsonValue::from(checkpoint_capture::root_identity(&temp.0.join("work")).as_str()),
        ),
        ("captured_at", JsonValue::from("2026-08-25T12:00:00.000Z")),
        (
            "ignore",
            JsonValue::Object(JsonObject::from([
                ("source", JsonValue::Null),
                ("patterns", JsonValue::Array(vec![])),
            ])),
        ),
        ("scope", JsonValue::Object(scope)),
        ("entries", JsonValue::Array(manifest_entries)),
        ("skipped", JsonValue::Array(vec![])),
    ]));
    let mut args = CheckpointArgs::new(
        vec![(FILES_LANE.to_string(), payload)],
        "2026-08-25T12:00:00.000Z",
    );
    args.head = Some(head_name);
    let receipt = checkpoint(
        &publisher,
        main_record.project_id().unwrap(),
        main_record.root_id().unwrap(),
        || 1_767_225_600_000,
        &args,
    )
    .unwrap();
    let id = receipt.record.id().as_str().to_string();
    let short = receipt.record.short_serial().unwrap_or_default();
    (id, format!("{head_name}@{short}"))
}

fn write_interrupted_intent(
    temp: &TempDir,
    verb: &str,
    scope: &[&str],
    rescue_head: &str,
    rescue_ref: &str,
    rescue_id: &str,
    planned_writes: &[&str],
) {
    use checkpoint_reconcile::{
        record_intent, AnnouncedTotals, Lineage, LiveTreeAuthority, RestoreIntent, RestorePhase,
        RestoreTarget,
    };

    let work = temp.0.join("work");
    let rooted = checkpoint_fs::PlatformRootedDir::open(&work).unwrap();
    let authority = LiveTreeAuthority::from_rooted(rooted, &work).unwrap();
    let publisher = Publisher::open(&temp.0.join(".checkpoints")).unwrap();
    let paths = publisher.paths();
    let main_head = HeadStoreReader::new(&paths.heads_dir, &paths.current_file)
        .read("main")
        .unwrap();
    let target_id = RecordId::from_json_field(main_head.as_object().unwrap().get("checkpoint_id"))
        .unwrap()
        .as_str()
        .to_string();
    let intent = RestoreIntent {
        phase: RestorePhase::Writing,
        root: authority.root_real().to_string_lossy().to_string(),
        root_id: authority.identity_summary(),
        rescue_ref: rescue_ref.to_string(),
        rescue_head: Some(rescue_head.to_string()),
        announced: AnnouncedTotals {
            count: 0,
            total_bytes: 0,
            overwrite_count: 1,
            overwrite_bytes: 8,
        },
        confirmed_unusual: true,
        unusual_reasons: vec![],
        planned_deletes: vec![],
        planned_writes: planned_writes.iter().map(|p| (*p).to_string()).collect(),
        plan_digest: None,
        started_at: "2026-08-25T12:00:00.000Z".to_string(),
        finished_at: None,
        lineage: Some(Lineage {
            target: RestoreTarget {
                verb: verb.to_string(),
                target_id,
                target_head: Some("main".to_string()),
                target_ref: "main".to_string(),
                scope: Some(scope.iter().map(|s| (*s).to_string()).collect()),
                resolved_scope: None,
            },
            rescue_id: Some(rescue_id.to_string()),
            later_rescues: vec![],
            attempt: 1,
            durability_unconfirmed: false,
            durability_dirs: None,
            resolved_planned_paths: false,
            current_ignore: Default::default(),
        }),
    };
    record_intent(&temp.0.join(".checkpoints/restore"), &intent).unwrap();
}

#[test]
fn take_abort_uses_rescued_spellings_and_refuses_unselectable_nonempty_rescue() {
    // 1. A take --abort whose rescue carries `resolved_selectors: ["dir"]` for
    // `scope: ["Dir"]` must put back `dir/a.txt` and `dir/b.txt`, not exit 0
    // having taken 0 files.
    let temp = project("bug2-take-abort-resolved");
    write(&temp, "dir/a.txt", "ckpt a\n");
    write(&temp, "dir/b.txt", "ckpt b\n");
    write(&temp, "other.txt", "local other\n");
    let (rescue_id, rescue_ref) = mint_scoped_rescue_head(
        &temp,
        "pre-take-1209",
        &["Dir"],
        Some(&["dir"]),
        &[("dir/a.txt", "local a\n"), ("dir/b.txt", "local b\n")],
    );
    write_interrupted_intent(
        &temp,
        "take",
        &["Dir"],
        "pre-take-1209",
        &rescue_ref,
        &rescue_id,
        &["dir/a.txt", "dir/b.txt"],
    );

    let out = run(&temp.0, &["take", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("took 2 file(s)"),
        "expected take --abort to restore both rescued files:\n{}",
        out.stdout
    );
    let now = files(&temp);
    assert_eq!(now["dir/a.txt"], "local a\n");
    assert_eq!(now["dir/b.txt"], "local b\n");
    assert_eq!(now["other.txt"], "local other\n");
    assert_eq!(phase(&temp), "complete");

    // 2. Across take, load, and restore-files, an abort whose non-empty rescue
    // cannot have any entries selected must refuse and leave the intent open.
    for verb in ["take", "load", "restore-files"] {
        let temp = project(&format!("bug2-unselectable-{verb}"));
        write(&temp, "dir/a.txt", "ckpt a\n");
        let (rescue_id, rescue_ref) = mint_scoped_rescue_head(
            &temp,
            "pre-take-1209",
            &["Dir"],
            None,
            &[("dir/a.txt", "local a\n")],
        );
        write_interrupted_intent(
            &temp,
            verb,
            &["Dir"],
            "pre-take-1209",
            &rescue_ref,
            &rescue_id,
            &["dir/a.txt"],
        );
        let refused = run(&temp.0, &[verb, "--abort", "--yes", "--confirm-unusual"]);
        assert_eq!(
            refused.code, 1,
            "{verb} --abort must refuse when rescue entries cannot be selected:\n{}{}",
            refused.stdout, refused.stderr
        );
        assert_eq!(
            code_of(&refused),
            "restore/record-scope-invalid",
            "{verb}: {}",
            refused.stderr
        );
        assert!(
            !refused.stderr.contains(".. Nothing was changed"),
            "{verb}: double period in refusal message:\n{}",
            refused.stderr
        );
        assert_eq!(
            phase(&temp),
            "writing",
            "{verb} must not mark intent complete"
        );
        assert_eq!(files(&temp)["dir/a.txt"], "ckpt a\n");
    }
}

#[test]
fn restoring_scoped_rescue_with_resolved_selectors_onto_cs_root_rescues_and_resolves() {
    use checkpoint_reconcile::TreeManifest;

    for verb in ["restore-files", "load"] {
        let temp = project(&format!("bug3-cs-restore-{verb}"));
        let (_rescue_id, _rescue_ref) = mint_scoped_rescue_head(
            &temp,
            "pre-take-1209",
            &["Dir"],
            Some(&["dir"]),
            &[("dir/a.txt", "rescue a\n"), ("dir/b.txt", "rescue b\n")],
        );

        let recovered = temp.0.join("recovered");
        std::fs::create_dir_all(recovered.join("dir")).unwrap();
        std::fs::write(recovered.join("dir/b.txt"), "existing target b\n").unwrap();
        std::fs::write(recovered.join("outside.txt"), "keep outside\n").unwrap();

        let out = run(
            &temp.0,
            &[
                verb,
                "pre-take-1209",
                "--root",
                "./recovered",
                "--accept-different-root",
                "--yes",
                "--confirm-unusual",
            ],
        );
        assert_eq!(out.code, 0, "{verb}: {}{}", out.stdout, out.stderr);
        assert_eq!(
            std::fs::read_to_string(recovered.join("dir/a.txt")).unwrap(),
            "rescue a\n"
        );
        assert_eq!(
            std::fs::read_to_string(recovered.join("dir/b.txt")).unwrap(),
            "rescue b\n"
        );
        assert_eq!(
            std::fs::read_to_string(recovered.join("outside.txt")).unwrap(),
            "keep outside\n"
        );
        assert_eq!(phase(&temp), "complete");

        // The new pre-restore rescue captured `dir/b.txt`, left `outside.txt`
        // out, and kept persisted `scope.selectors` equal to `["Dir"]`.
        let intent = record(&temp);
        let new_rescue_id = field(&intent, &["lineage", "rescue_id"])
            .as_str()
            .expect("pre-restore rescue should exist");
        let publisher = Publisher::open(&temp.0.join(".checkpoints")).unwrap();
        let record_id = RecordId::new(new_rescue_id).unwrap();
        let rec = RecordStoreReader::new(&publisher.paths().records_dir)
            .read(&record_id)
            .unwrap();
        let payload = read_manifest(
            publisher.blob_reader().unwrap(),
            &LaneRegistryReader::engine_lanes(),
            &rec,
            FILES_LANE,
        )
        .unwrap();
        let manifest = TreeManifest::from_payload(&payload).unwrap();
        assert_eq!(manifest.scope().unwrap(), ["Dir"], "{verb}");
        assert!(
            manifest
                .resolved_selectors()
                .is_some_and(|names| names.iter().any(|name| name == "dir")),
            "{verb}: {:?}",
            manifest.resolved_selectors()
        );
        assert!(manifest.contains("dir/b.txt"), "{verb}");
        assert!(!manifest.contains("outside.txt"), "{verb}");
    }

    // Crash mid-write on a case-sensitive root, then verify both --abort and --continue.
    for resolution in ["--abort", "--continue"] {
        let temp = project(&format!(
            "bug3-cs-resolve-{}",
            resolution.trim_start_matches('-')
        ));
        let (_rescue_id, _rescue_ref) = mint_scoped_rescue_head(
            &temp,
            "pre-take-1209",
            &["Dir"],
            Some(&["dir"]),
            &[("dir/a.txt", "rescue a\n"), ("dir/b.txt", "rescue b\n")],
        );

        let recovered = temp.0.join("recovered");
        std::fs::create_dir_all(recovered.join("dir")).unwrap();
        std::fs::write(recovered.join("dir/b.txt"), "existing target b\n").unwrap();
        std::fs::write(recovered.join("outside.txt"), "keep outside\n").unwrap();

        let crashed = run_crash(
            &temp.0,
            "restore:mid-write",
            &[
                "restore-files",
                "pre-take-1209",
                "--root",
                "./recovered",
                "--accept-different-root",
                "--yes",
                "--confirm-unusual",
            ],
        );
        assert!(
            crashed.stdout.contains("CRASH-POINT restore:mid-write"),
            "{resolution}: {}{}",
            crashed.stdout,
            crashed.stderr
        );
        assert_eq!(phase(&temp), "writing");
        assert!(recovered.join("dir/a.txt").exists());
        assert_eq!(
            field(&record(&temp), &["lineage", "scope"])
                .as_array()
                .unwrap(),
            &[JsonValue::from("Dir")]
        );

        let resolved = run(
            &temp.0,
            &[
                "restore-files",
                resolution,
                "--accept-different-root",
                "--yes",
                "--confirm-unusual",
            ],
        );
        assert_eq!(
            resolved.code, 0,
            "{resolution}: {}{}",
            resolved.stdout, resolved.stderr
        );
        assert_eq!(phase(&temp), "complete");
        assert_eq!(
            std::fs::read_to_string(recovered.join("outside.txt")).unwrap(),
            "keep outside\n"
        );
        if resolution == "--abort" {
            assert!(
                !recovered.join("dir/a.txt").exists(),
                "scoped --abort must remove recovered/dir/a.txt created before crash"
            );
            assert_eq!(
                std::fs::read_to_string(recovered.join("dir/b.txt")).unwrap(),
                "existing target b\n"
            );
        } else {
            assert_eq!(
                std::fs::read_to_string(recovered.join("dir/a.txt")).unwrap(),
                "rescue a\n"
            );
            assert_eq!(
                std::fs::read_to_string(recovered.join("dir/b.txt")).unwrap(),
                "rescue b\n"
            );
        }
    }
}

#[test]
fn take_abort_with_legacy_whole_tree_rescue_succeeds_on_cs_root_with_case_sibling() {
    // Repro X5: an older unscoped (whole-tree) rescue on a case-sensitive root
    // holds unrelated `dir/new.txt` and `other.txt` because `Dir/new.txt` did
    // not exist before `take -- Dir/new.txt`. `take --abort` must succeed and
    // leave `dir/new.txt` untouched instead of refusing `record-scope-invalid`.
    let temp = TempDir::new("x5-legacy-whole-tree-take-abort");
    write(&temp, "Dir/new.txt", "ckpt new\n");
    write(&temp, "dir/new.txt", "unrelated lower\n");
    write(&temp, "other.txt", "other\n");
    assert_eq!(run(&temp.0, &["init", "--project", "x5"]).code, 0);
    assert_eq!(
        run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"]
        )
        .code,
        0
    );

    // Build an unscoped (whole-tree) rescue without `Dir/new.txt`.
    std::fs::remove_dir_all(temp.0.join("work/Dir")).unwrap();
    assert_eq!(
        run(
            &temp.0,
            &[
                "fork",
                "main",
                "pre-take-legacy",
                "--load",
                "--store",
                ".checkpoints",
                "--yes",
            ]
        )
        .code,
        0
    );
    let _ = std::fs::remove_dir_all(temp.0.join("work/Dir"));
    assert_eq!(
        run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"]
        )
        .code,
        0
    );
    let legacy_head = checkpoint_format::parse_json(
        &std::fs::read_to_string(temp.0.join(".checkpoints/heads/pre-take-legacy.json")).unwrap(),
    )
    .unwrap();
    let legacy_id = legacy_head
        .as_object()
        .unwrap()
        .get("checkpoint_id")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let rescue_ref = format!("pre-take-legacy@{}", &legacy_id[..8]);

    // Simulate a crashed `take main -- Dir/new.txt` whose rescue is that
    // legacy whole-tree checkpoint (no `scope`).
    write(&temp, "Dir/new.txt", "ckpt new\n");
    write_interrupted_intent(
        &temp,
        "take",
        &["Dir/new.txt"],
        "pre-take-legacy",
        &rescue_ref,
        &legacy_id,
        &["Dir/new.txt"],
    );

    let out = run(&temp.0, &["take", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(phase(&temp), "complete");
    assert_eq!(files(&temp)["dir/new.txt"], "unrelated lower\n");
    assert_eq!(files(&temp)["other.txt"], "other\n");
}

#[test]
fn tampered_resolved_scope_cannot_widen_abort_or_continue_onto_case_sibling() {
    // Repro X6: on a case-sensitive root with `Dir/a.txt` and unrelated
    // `dir/secret.txt`, tampering `restore-intent.json` to add
    // `resolved_scope: ["Dir", "dir"]` and `planned_writes += ["dir/secret.txt"]`
    // must be refused before deleting `dir/secret.txt` (on both --abort and
    // --continue), and `take` must reject any non-null `resolved_scope`.
    let temp = TempDir::new("x6-tampered-resolved-scope");
    write(&temp, "Dir/a.txt", "v1 Dir a\n");
    write(&temp, "dir/secret.txt", "LOCAL PRECIOUS\n");
    assert_eq!(run(&temp.0, &["init", "--project", "x6"]).code, 0);
    assert_eq!(
        run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"]
        )
        .code,
        0
    );

    // Mint a scoped checkpoint covering ONLY `Dir` (no `resolved_selectors`).
    let (target_id, _target_ref) = mint_scoped_rescue_head(
        &temp,
        "scoped-dir",
        &["Dir"],
        None,
        &[("Dir/a.txt", "target Dir a\n")],
    );
    let _ = target_id;
    write(&temp, "Dir/a.txt", "newer Dir a\n");

    let crashed = run_crash(
        &temp.0,
        "restore:writes-done-husks-pending",
        &[
            "restore-files",
            "scoped-dir",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert!(
        crashed
            .stdout
            .contains("CRASH-POINT restore:writes-done-husks-pending"),
        "{}{}",
        crashed.stdout,
        crashed.stderr
    );

    // Tamper `restore-intent.json` to claim `resolved_scope: ["Dir", "dir"]`
    // and add `dir/secret.txt` to `planned_writes`.
    let intent_path = temp.0.join(".checkpoints/restore/restore-intent.json");
    let raw = std::fs::read_to_string(&intent_path).unwrap();
    let parsed = checkpoint_format::parse_json(&raw).unwrap();
    let mut obj = parsed.as_object().unwrap().clone();
    let mut lin = obj.get("lineage").unwrap().as_object().unwrap().clone();
    lin.set(
        "resolved_scope",
        JsonValue::Array(vec![JsonValue::from("Dir"), JsonValue::from("dir")]),
    );
    obj.set("lineage", JsonValue::Object(lin));
    let mut writes = obj
        .get("planned_writes")
        .unwrap()
        .as_array()
        .unwrap()
        .to_vec();
    writes.push(JsonValue::from("dir/secret.txt"));
    obj.set("planned_writes", JsonValue::Array(writes));
    std::fs::write(
        &intent_path,
        checkpoint_format::stringify_json(&JsonValue::Object(obj)).unwrap(),
    )
    .unwrap();

    for resolution in ["--abort", "--continue"] {
        let out = run(
            &temp.0,
            &["restore-files", resolution, "--yes", "--confirm-unusual"],
        );
        assert_eq!(
            out.code, 1,
            "{resolution} must refuse tampered resolved_scope:\n{}{}",
            out.stdout, out.stderr
        );
        assert_eq!(
            code_of(&out),
            "restore/record-scope-invalid",
            "{resolution}: {}",
            out.stderr
        );
        assert_eq!(
            std::fs::read_to_string(temp.0.join("work/dir/secret.txt")).unwrap(),
            "LOCAL PRECIOUS\n",
            "{resolution} must leave unrelated dir/secret.txt untouched"
        );
        assert_eq!(phase(&temp), "writing");
    }

    // A `take` intent tampered with `resolved_scope` must be unreadable/refused.
    let take_temp = project("x6-tampered-take-resolved-scope");
    let (rescue_id, rescue_ref) = mint_scoped_rescue_head(
        &take_temp,
        "pre-take-1209",
        &["Dir"],
        None,
        &[("Dir/a.txt", "local a\n")],
    );
    write_interrupted_intent(
        &take_temp,
        "take",
        &["Dir"],
        "pre-take-1209",
        &rescue_ref,
        &rescue_id,
        &["Dir/a.txt"],
    );
    let take_intent_path = take_temp.0.join(".checkpoints/restore/restore-intent.json");
    let parsed =
        checkpoint_format::parse_json(&std::fs::read_to_string(&take_intent_path).unwrap())
            .unwrap();
    let mut obj = parsed.as_object().unwrap().clone();
    let mut lin = obj.get("lineage").unwrap().as_object().unwrap().clone();
    lin.set(
        "resolved_scope",
        JsonValue::Array(vec![JsonValue::from("Dir"), JsonValue::from("dir")]),
    );
    obj.set("lineage", JsonValue::Object(lin));
    std::fs::write(
        &take_intent_path,
        checkpoint_format::stringify_json(&JsonValue::Object(obj)).unwrap(),
    )
    .unwrap();
    let take_out = run(
        &take_temp.0,
        &["take", "--abort", "--yes", "--confirm-unusual"],
    );
    assert_eq!(
        take_out.code, 1,
        "tampered take resolved_scope must refuse:\n{}{}",
        take_out.stdout, take_out.stderr
    );
}

#[test]
fn scoped_abort_succeeds_when_widened_target_is_pruned_and_maps_corrupt_rescue() {
    // Finding 2: a legitimate restore of a scoped checkpoint T (scope=["Dir"],
    // resolved_selectors=["dir"]) onto a folding tree where `Dir/` existed
    // records `resolved_scope: ["Dir", "dir"]` in the intent while the rescue
    // omits `resolved_selectors` (because `Dir` matched on disk). If T is
    // later pruned, `--abort` must still succeed using the intact rescue.
    let temp = project("r3-pruned-target-abort");
    write(&temp, "Dir/a.txt", "target overwritten\n");
    let (rescue_id, rescue_ref) = mint_scoped_rescue_head(
        &temp,
        "pre-restore-1209",
        &["Dir"],
        None,
        &[("Dir/a.txt", "local Dir a\n")],
    );
    write_interrupted_intent(
        &temp,
        "restore-files",
        &["Dir"],
        "pre-restore-1209",
        &rescue_ref,
        &rescue_id,
        &["Dir/a.txt"],
    );
    // Point the intent at a pruned (non-existent) target id and record the
    // widened `resolved_scope: ["Dir", "dir"]` that the target carried.
    let intent_path = temp.0.join(".checkpoints/restore/restore-intent.json");
    let parsed =
        checkpoint_format::parse_json(&std::fs::read_to_string(&intent_path).unwrap()).unwrap();
    let mut obj = parsed.as_object().unwrap().clone();
    let mut lin = obj.get("lineage").unwrap().as_object().unwrap().clone();
    lin.set("target_id", JsonValue::from("deadbeef".repeat(8)));
    lin.set(
        "resolved_scope",
        JsonValue::Array(vec![JsonValue::from("Dir"), JsonValue::from("dir")]),
    );
    obj.set("lineage", JsonValue::Object(lin));
    std::fs::write(
        &intent_path,
        checkpoint_format::stringify_json(&JsonValue::Object(obj)).unwrap(),
    )
    .unwrap();

    let out = run(
        &temp.0,
        &["restore-files", "--abort", "--yes", "--confirm-unusual"],
    );
    assert_eq!(
        out.code, 0,
        "scoped --abort must succeed when target is pruned and rescue is intact:\n{}{}",
        out.stdout, out.stderr
    );
    assert_eq!(phase(&temp), "complete");
    assert_eq!(
        std::fs::read_to_string(temp.0.join("work/Dir/a.txt")).unwrap(),
        "local Dir a\n"
    );

    // Also verify a malformed rescue manifest in abort_from_store is mapped
    // through `restore/rescue-damaged` (matching `continue_from_store`).
    let corrupt = project("r3-corrupt-rescue-abort");
    let publisher = Publisher::open(&corrupt.0.join(".checkpoints")).unwrap();
    let paths = publisher.paths();
    let main_head = HeadStoreReader::new(&paths.heads_dir, &paths.current_file)
        .read("main")
        .unwrap();
    let main_id =
        RecordId::from_json_field(main_head.as_object().unwrap().get("checkpoint_id")).unwrap();
    let main_record = RecordStoreReader::new(&paths.records_dir)
        .read(&main_id)
        .unwrap();
    // Publish a rescue whose files payload fails TreeManifest::from_payload
    // (missing required `entries` field), while `read_manifest` itself succeeds.
    let bad_payload = JsonValue::Object(JsonObject::from([
        ("root_id", JsonValue::from("r2-bad")),
        ("captured_at", JsonValue::from("2026-08-25T12:00:00.000Z")),
    ]));
    let mut args = CheckpointArgs::new(
        vec![(FILES_LANE.to_string(), bad_payload)],
        "2026-08-25T12:00:00.000Z",
    );
    args.head = Some("pre-restore-bad");
    let bad_receipt = checkpoint(
        &publisher,
        main_record.project_id().unwrap(),
        main_record.root_id().unwrap(),
        || 1_767_225_600_001,
        &args,
    )
    .unwrap();
    let bad_id = bad_receipt.record.id().as_str().to_string();
    let bad_ref = format!(
        "pre-restore-bad@{}",
        bad_receipt.record.short_serial().unwrap_or_default()
    );
    write_interrupted_intent(
        &corrupt,
        "restore-files",
        &["Dir"],
        "pre-restore-bad",
        &bad_ref,
        &bad_id,
        &["Dir/a.txt"],
    );
    let bad_intent_path = corrupt.0.join(".checkpoints/restore/restore-intent.json");
    let parsed =
        checkpoint_format::parse_json(&std::fs::read_to_string(&bad_intent_path).unwrap()).unwrap();
    let mut obj = parsed.as_object().unwrap().clone();
    let mut lin = obj.get("lineage").unwrap().as_object().unwrap().clone();
    lin.set(
        "resolved_scope",
        JsonValue::Array(vec![JsonValue::from("Dir"), JsonValue::from("dir")]),
    );
    obj.set("lineage", JsonValue::Object(lin));
    std::fs::write(
        &bad_intent_path,
        checkpoint_format::stringify_json(&JsonValue::Object(obj)).unwrap(),
    )
    .unwrap();

    let bad_out = run(
        &corrupt.0,
        &["restore-files", "--abort", "--yes", "--confirm-unusual"],
    );
    assert_eq!(bad_out.code, 1, "{}{}", bad_out.stdout, bad_out.stderr);
    assert_eq!(
        code_of(&bad_out),
        "restore/rescue-damaged",
        "corrupt rescue manifest must map through restore/rescue-damaged: {}",
        bad_out.stderr
    );
}

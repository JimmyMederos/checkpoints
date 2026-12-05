use checkpoint_format::JsonValue;

use super::support::{initialize, run, run_paused, tree_bytes, TempDir};

#[test]
fn load_keeps_the_root_it_planned_through_when_the_path_is_replaced_before_preview() {
    let temp = TempDir::new("load-initial-root-swap");
    initialize(&temp.0);
    let root = temp.0.join("work");
    let original = temp.0.join("original");
    std::fs::write(root.join("one.txt"), b"working bytes").unwrap();
    let before = tree_bytes(&temp.0.join(".checkpoints"));
    let out = run_paused(
        &temp.0,
        "load:files-planned-before-preview",
        &[
            "load",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
        || {
            std::fs::rename(&root, &original).unwrap();
            std::fs::create_dir(&root).unwrap();
            // A replacement with the same bytes can satisfy plan checks.
            std::fs::write(root.join("one.txt"), b"working bytes").unwrap();
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("restore/root-identity-changed"),
        "{}",
        out.stderr
    );
    for dir in [root, original] {
        assert_eq!(
            std::fs::read(dir.join("one.txt")).unwrap(),
            b"working bytes"
        );
    }
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before);
}

#[test]
fn restore_confirmation_hints_keep_the_spelled_root_and_its_override() {
    let temp = TempDir::new("restore-confirmation-root");
    initialize(&temp.0);
    let root = "./Work Disk/project";
    std::fs::create_dir_all(temp.0.join(root)).unwrap();
    std::fs::write(temp.0.join(root).join("one.txt"), b"working bytes").unwrap();
    let before = tree_bytes(&temp.0);

    for (verb, refusal) in [
        ("load", "ceremony/confirmation-required"),
        ("restore-files", "cli/no-confirmation"),
    ] {
        let out = run(
            &temp.0,
            &[
                verb,
                "main",
                "--root",
                root,
                "--accept-different-root",
                "--json",
            ],
        );
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        let envelope = checkpoint_format::parse_json(&out.stdout).unwrap();
        let envelope = envelope.as_object().unwrap();
        assert_eq!(
            envelope.get("code").and_then(JsonValue::as_str),
            Some(refusal)
        );
        let details = envelope.get("details").unwrap().as_object().unwrap();
        let hint = details.get("recover").and_then(JsonValue::as_str).unwrap();
        let command = hint.split('`').nth(1).unwrap();
        assert_eq!(
            command,
            format!("ckpt {verb} main --root '{root}' --accept-different-root --dry-run")
        );
        #[cfg(unix)]
        {
            let command = command.replacen(
                "ckpt",
                &checkpoint_format::shell_quote(super::support::BIN),
                1,
            );
            let output = std::process::Command::new("sh")
                .args(["-c", &command])
                .current_dir(&temp.0)
                .env_remove("CHECKPOINT_ENV_KEY")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{command}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(tree_bytes(&temp.0), before);
    }
}

#[test]
fn load_swapped_root_after_planning_refuses_without_store_or_tree_effects() {
    let temp = TempDir::new("load-root-swap");
    initialize(&temp.0);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    let before_store = tree_bytes(&temp.0.join(".checkpoints"));
    let original = temp.0.join("original");
    let replacement = temp.0.join("work");
    let out = run_paused(
        &temp.0,
        "load:planned-before-confirm",
        &["load", "main", "--root", "./work", "--yes"],
        || {
            std::fs::rename(&replacement, &original).unwrap();
            std::fs::create_dir(&replacement).unwrap();
            std::fs::write(replacement.join("replacement"), b"replacement\n").unwrap();
        },
    );
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("restore/root-identity-changed"));
    assert_eq!(
        std::fs::read(original.join("one.txt")).unwrap(),
        b"changed\n"
    );
    assert_eq!(
        std::fs::read(replacement.join("replacement")).unwrap(),
        b"replacement\n"
    );
    assert!(!temp
        .0
        .join(".checkpoints/restore/restore-intent.json")
        .exists());
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before_store);
}

#[test]
fn load_source_tip_moved_after_planning_refuses_without_load_effects() {
    let temp = TempDir::new("load-source-race");
    initialize(&temp.0);
    std::fs::write(temp.0.join("work/one.txt"), b"planned-live\n").unwrap();
    let mut after_intervening_store = Vec::new();
    let mut after_intervening_tree = Vec::new();
    let out = run_paused(
        &temp.0,
        "load:planned-before-confirm",
        &["load", "main", "--root", "./work", "--yes"],
        || {
            let save = run(
                &temp.0,
                &[
                    "save",
                    "--files",
                    "--root",
                    "./work",
                    "--store",
                    ".checkpoints",
                ],
            );
            assert_eq!(save.code, 0, "{}", save.stderr);
            after_intervening_store = tree_bytes(&temp.0.join(".checkpoints"));
            after_intervening_tree = tree_bytes(&temp.0.join("work"));
        },
    );
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("restore/source-tip-moved"));
    assert_eq!(
        tree_bytes(&temp.0.join(".checkpoints")),
        after_intervening_store
    );
    assert_eq!(tree_bytes(&temp.0.join("work")), after_intervening_tree);
}

/// Re-point `main` at a checkpoint that carries FILES + a STATE lane (one
/// floor inside `work/`), built through the library: the binary's own `save`
/// has no state-lane flag. Returns the state manifest's blob path.
fn main_with_state_lane(temp: &std::path::Path) -> std::path::PathBuf {
    use checkpoint_capture::payload::CaptureRequest;
    use checkpoint_format::JsonObject;
    use checkpoint_store::heads::{HeadStore, MoveOptions};
    use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney, StateJourneySpec};
    let store_root = temp.join(".checkpoints");
    let publisher = checkpoint_store::Publisher::open(&store_root).unwrap();
    let floor = temp.join("work/one.txt");
    let floors = JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
        ("name", JsonValue::from("floor")),
        ("path", JsonValue::from(floor.display().to_string())),
    ]))]);
    let clock = || "2026-08-25T12:00:00.000Z".to_string();
    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: "wave3",
        root_id: "wave3-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: temp.join("work"),
            request: CaptureRequest {
                store_root: Some(store_root.clone()),
                ..Default::default()
            },
        }),
        env: None,
        state: Some(StateJourneySpec {
            floors,
            transaction: None,
            read_cursor: None,
        }),
        parent: None,
    };
    let receipt = save_journey(&mut journey).unwrap();
    let id = receipt.save.record.id().as_str().to_string();
    let heads = HeadStore::new(&publisher).with_now_epoch_ms(|| 1_767_225_600_000);
    heads
        .move_head("main", &id, &MoveOptions::default())
        .unwrap();
    let hash = receipt
        .save
        .record
        .lanes()
        .and_then(|lanes| lanes.get("state"))
        .and_then(JsonValue::as_object)
        .and_then(|entry| entry.get("manifest_hash"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    store_root.join("objects").join(&hash[..2]).join(&hash)
}

#[test]
fn restore_files_refuses_when_the_state_manifest_is_corrupt_not_floorless() {
    let temp = TempDir::new("restore-corrupt-state");
    initialize(&temp.0);
    let blob = main_with_state_lane(&temp.0);
    std::fs::write(temp.0.join("work/extra.txt"), b"stray\n").unwrap();

    // Control: the healthy state lane plans (dry-run) fine.
    let ok = run(
        &temp.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--dry-run",
            "--accept-different-root",
            "--confirm-unusual",
        ],
    );
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);

    std::fs::write(&blob, b"{ not the manifest").unwrap();
    let before = tree_bytes(&temp.0.join("work"));
    let out = run(
        &temp.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--yes",
            "--accept-different-root",
            "--confirm-unusual",
        ],
    );
    assert_ne!(out.code, 0, "must refuse: {}{}", out.stdout, out.stderr);
    assert!(
        !out.stderr.contains("lane/absent"),
        "an unreadable lane is not an absent one: {}",
        out.stderr
    );
    assert_eq!(tree_bytes(&temp.0.join("work")), before, "tree untouched");
}

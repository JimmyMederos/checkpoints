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

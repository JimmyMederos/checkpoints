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

fn resolve_printed(temp: &TempDir, verb: &str, flag: &str) {
    let blocked = run(&temp.0, &[verb, "main", "--root", "./work", "--dry-run"]);
    assert_eq!(blocked.code, 1, "{}", blocked.stderr);
    let command = assert_short_restore_advice(&blocked.stderr)
        .into_iter()
        .find(|line| line.starts_with(&format!("ckpt {verb} {flag}")) && line.ends_with(" --yes"))
        .unwrap_or_else(|| panic!("{}", blocked.stderr));
    run_printed_command(&temp.0, &format!("{command} --confirm-unusual"));
    assert_eq!(phase(temp), "complete");
}

#[test]
fn scoped_abort_with_an_empty_rescue_keeps_unselected_files() {
    for verb in ["load", "restore-files"] {
        let temp = project(&format!("{verb}-empty-scoped-rescue"));
        scoped_checkpoint(&temp, "a.txt");
        edit_all(&temp);
        std::fs::remove_file(temp.0.join("work/a.txt")).unwrap();
        interrupt(&temp, verb, "a.txt");
        write(&temp, "b.txt", "changed after the interruption\n");
        let mut before = files(&temp);
        before.remove("a.txt");
        resolve_printed(&temp, verb, "--abort");
        let mut after = files(&temp);
        after.remove("a.txt");
        assert_eq!(after, before, "{verb}");
    }
}

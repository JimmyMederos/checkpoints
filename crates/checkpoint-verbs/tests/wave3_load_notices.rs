//! Pointer-only load notice composition: provenance precedes the files-state
//! explanation exactly as frozen `load-verb.mjs` spreads the two sources.

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_store::{checkpoint, CheckpointArgs};
use checkpoint_verbs::load::load_save_file;

use super::common::{epoch_ms, name_head, open_store, seed_tree, FileRow, StoreFixture, TempDir};

fn save_env(store: &StoreFixture, ts: &str) -> String {
    checkpoint(
        &store.publisher,
        "verbs-project",
        "verbs-root",
        epoch_ms,
        &CheckpointArgs::new(
            vec![(
                "env".to_string(),
                JsonValue::Object(JsonObject::from([
                    ("capture_id", JsonValue::from("same-capture")),
                    ("captured_at", JsonValue::from("2026-08-25T12:00:00.000Z")),
                    ("entries", JsonValue::Array(vec![])),
                ])),
            )],
            ts,
        ),
    )
    .unwrap()
    .record
    .id()
    .as_str()
    .to_string()
}

#[test]
fn pointer_only_load_orders_provenance_before_files_notice() {
    let base = TempDir::new("load-pointer-notices");
    let project = base.0.join("project");
    seed_tree(&project, &[FileRow::File("kept.txt", b"kept\n")]);
    let store = open_store(&base.0);
    save_env(&store, "2026-08-25T12:00:00.000Z");
    let target = save_env(&store, "2026-08-25T12:00:01.000Z");
    name_head(&store, "env-only", &target);

    let outcome = load_save_file(
        &store.publisher,
        epoch_ms,
        "env-only",
        Some(&project),
        None,
        true,
        false,
        false,
        false,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    let codes: Vec<_> = outcome.notices.iter().map(|notice| notice.code).collect();
    assert_eq!(
        codes,
        vec![
            "env/capture-unreadable",
            "env/capture-reused",
            "load/files-absent",
        ]
    );
    assert_eq!(std::fs::read(project.join("kept.txt")).unwrap(), b"kept\n");
}

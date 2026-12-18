//! A project last saved under the legacy (case-folded) root identity cannot
//! confirm its directory, so it lends no `.ckptignore` until it is saved
//! again under the current identity.

use std::path::Path;

use checkpoint_capture::{legacy_root_identity, CaptureRequest};
use checkpoint_store::save::{
    captured_files_lane_with_notices, checkpoint_if_changed, CheckpointArgs,
};
use checkpoint_store::Publisher;
use checkpoint_workspace::policy::{resolve, PolicySource};

fn now() -> u64 {
    1_700_000_000_000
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

#[test]
fn a_legacy_identity_is_cannot_confirm_until_the_next_save() {
    let base = std::env::temp_dir().join(format!("ckpt-ws-legacy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let _cleanup = checkpoint_testdir::TestDir::adopt(base.clone());
    let project = base.join("project");
    let tree = base.join("tree");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(project.join(".ckptignore"), "target/\n").unwrap();
    let store = project.join(".checkpoints");
    checkpoint_store::init_store(&store, "demo", "demo", now).unwrap();

    save_project(&store, &project, Some(legacy_root_identity(&project)));
    let policy = resolve(&tree, &store).unwrap();
    assert_eq!(policy.source, PolicySource::None);
    let note = policy.note.unwrap();
    assert!(
        note.contains("older version") && note.contains("save the project again"),
        "{note}"
    );

    // Saved again (a changed tree, so a new checkpoint records the current id).
    std::fs::write(project.join("more.txt"), "m\n").unwrap();
    save_project(&store, &project, None);
    let policy = resolve(&tree, &store).unwrap();
    assert_eq!(policy.source, PolicySource::Project);
    let _ = std::fs::remove_dir_all(&base);
}

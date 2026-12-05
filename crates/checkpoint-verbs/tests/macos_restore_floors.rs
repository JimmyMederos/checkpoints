//! Library restore verbs on both staged APFS volume types.
#![cfg(target_os = "macos")]

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
};

use checkpoint_reconcile::announce::{Announcement, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_verbs::interrupted::RestoreRun;
use checkpoint_verbs::load::load_save_file;
use checkpoint_verbs::restore_files::{restore_files, RestoreFilesRequest};

use common::{
    capture_files_and_state, epoch_ms, name_head, open_store, set_current, write_file,
    StoreFixture, TempDir,
};

struct Fixture {
    root: PathBuf,
    store: StoreFixture,
    record: String,
    _base: TempDir,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let base = TempDir::new(tag);
        let store = open_store(&base.0);
        let root = base.0.join("project");
        let source = base.0.join("source");
        write_file(&root.join("state/file"), b"live floor");
        write_file(&root.join("state/stray"), b"floor stray");
        write_file(&root.join("ordinary"), b"live ordinary");
        write_file(&source.join("state/file"), b"saved floor");
        write_file(&source.join("ordinary"), b"saved ordinary");
        let floor = base.0.join("Project/state");
        let record = capture_files_and_state(&store, &source, &floor);
        name_head(&store, "main", &record);
        set_current(&store, "main");
        Self {
            root,
            store,
            record,
            _base: base,
        }
    }
}

fn assert_restored_with_floor(root: &Path, announcement: &Announcement, written: &[String]) {
    assert!(announcement
        .inert_by_boundary
        .iter()
        .any(|(path, reason)| { path == "state/file" && reason == "state-lane-floor" }));
    assert_eq!(written, ["ordinary"]);
    assert_eq!(fs::read(root.join("ordinary")).unwrap(), b"saved ordinary");
    assert_eq!(fs::read(root.join("state/file")).unwrap(), b"live floor");
    assert_eq!(fs::read(root.join("state/stray")).unwrap(), b"floor stray");
}

#[test]
fn library_load_keeps_a_floor_under_an_alternate_root_spelling() {
    let fixture = Fixture::new("mac-load-floor");
    let outcome = load_save_file(
        &fixture.store.publisher,
        epoch_ms,
        "main",
        Some(&fixture.root),
        None,
        true,
        true,
        true,
        false,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    assert_restored_with_floor(
        &fixture.root,
        &outcome.announcement.unwrap(),
        &outcome.written,
    );
}

#[test]
fn library_restore_files_keeps_a_floor_under_an_alternate_root_spelling() {
    let fixture = Fixture::new("mac-restore-files-floor");
    let outcome = restore_files(&RestoreFilesRequest {
        publisher: &fixture.store.publisher,
        source_id: &fixture.record,
        source_head: Some("main"),
        reference: "main",
        root: &fixture.root,
        accept_different_root: true,
        dry_run: false,
        yes: true,
        confirm_unusual: true,
        thresholds: DEFAULT_DELETE_THRESHOLDS,
        run: &RestoreRun::default(),
    })
    .unwrap();
    assert_restored_with_floor(
        &fixture.root,
        &outcome.announcement,
        &outcome.executed.unwrap().written,
    );
}

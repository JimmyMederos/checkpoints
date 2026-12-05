//! Library restore boundaries on both staged APFS volume types.
#![cfg(target_os = "macos")]

mod common;

use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

use checkpoint_cas::BlobReader;
use checkpoint_format::{CheckpointError, RecordId};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_reconcile::announce::{Announcement, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_reconcile::LiveTreeAuthority;
use checkpoint_verbs::interrupted::RestoreRun;
use checkpoint_verbs::load::load_save_file;
use checkpoint_verbs::plan::build_restore_plan;
use checkpoint_verbs::restore_files::{restore_files, RestoreFilesOutcome, RestoreFilesRequest};

use common::{
    capture_files, capture_files_and_state, epoch_ms, name_head, open_store, set_current,
    write_file, StoreFixture, TempDir,
};

struct Fixture {
    root: PathBuf,
    store: StoreFixture,
    record: String,
    _base: TempDir,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        Self::with_floor(tag, |base, _| base.join("Project/state"))
    }

    fn with_floor(tag: &str, declare: impl FnOnce(&Path, &Path) -> PathBuf) -> Self {
        let base = TempDir::new(tag);
        let store = open_store(&base.0);
        let root = base.0.join("project");
        let source = base.0.join("source");
        write_file(&root.join("state/floor"), b"live floor");
        write_file(&root.join("state/stray"), b"floor stray");
        write_file(&root.join("ordinary"), b"live ordinary");
        write_file(&source.join("state/floor"), b"saved floor");
        write_file(&source.join("ordinary"), b"saved ordinary");
        let floor = declare(&base.0, &root);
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

    fn restore(&self) -> Result<RestoreFilesOutcome, CheckpointError> {
        restore(&self.store, &self.root, &self.record)
    }
}

fn assert_restored_with_floor(root: &Path, announcement: &Announcement, written: &[String]) {
    assert!(announcement
        .inert_by_boundary
        .iter()
        .any(|(path, reason)| { path == "state/floor" && reason == "state-lane-floor" }));
    assert_eq!(written, ["ordinary"]);
    assert_eq!(fs::read(root.join("ordinary")).unwrap(), b"saved ordinary");
    assert_eq!(fs::read(root.join("state/floor")).unwrap(), b"live floor");
    assert_eq!(fs::read(root.join("state/stray")).unwrap(), b"floor stray");
}

fn restore(
    store: &StoreFixture,
    root: &Path,
    source_id: &str,
) -> Result<RestoreFilesOutcome, CheckpointError> {
    restore_files(&RestoreFilesRequest {
        publisher: &store.publisher,
        source_id,
        source_head: None,
        reference: source_id,
        root,
        accept_different_root: true,
        dry_run: false,
        yes: true,
        confirm_unusual: true,
        thresholds: DEFAULT_DELETE_THRESHOLDS,
        run: &RestoreRun::default(),
    })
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
    let outcome = fixture.restore().unwrap();
    assert_restored_with_floor(
        &fixture.root,
        &outcome.announcement,
        &outcome.executed.unwrap().written,
    );
}

#[test]
fn library_restore_files_protects_the_real_floor_behind_a_root_spelled_symlink() {
    let fixture = Fixture::with_floor("mac-restore-symlink-floor", |base, root| {
        // The insensitive volume cannot hold both `project` and `Project`.
        // Exercise symlink resolution there with a distinct spelling.
        let mut link = base.join("Project");
        if link.exists() {
            link = base.join("project-link");
        }
        symlink(root.join("state"), &link).unwrap();
        link.join("floor")
    });
    let outcome = fixture.restore().unwrap();
    assert!(outcome
        .announcement
        .inert_by_boundary
        .contains(&("state/floor".into(), "state-lane-floor".into())));
    assert_eq!(outcome.executed.unwrap().written, ["ordinary"]);
    assert_eq!(
        fs::read(fixture.root.join("state/floor")).unwrap(),
        b"live floor"
    );
}

#[test]
fn an_unresolvable_floor_refuses_before_ordinary_writes() {
    let fixture = Fixture::with_floor("mac-restore-dangling-floor", |base, root| {
        let link = base.join("state-link");
        symlink(root.join("uncreated"), &link).unwrap();
        link.join("floor")
    });
    let error = match fixture.restore() {
        Ok(_) => panic!("restore discarded a floor behind a dangling link"),
        Err(error) => error,
    };
    assert_eq!(error.code, "verbs/floor-unproven");
    assert_eq!(
        fs::read(fixture.root.join("ordinary")).unwrap(),
        b"live ordinary"
    );
    assert!(!fixture
        .store
        .store_root
        .join("restore/restore-intent.json")
        .exists());
}

#[test]
fn unrelated_floors_do_not_reach_the_per_target_executor_checks() {
    const FILES: usize = 200;
    let base = TempDir::new("mac-restore-unrelated-floors");
    let root = base.0.join("project");
    let store = open_store(&base.0);
    fs::create_dir(&root).unwrap();
    let mut source = base.0.join("Project");
    if source.exists() {
        source = base.0.join("source");
    }
    let mut floors = Vec::new();
    for index in 0..FILES {
        let file = source.join(format!("file-{index}"));
        write_file(&file, b"saved");
        floors.push(file);
    }
    let id = RecordId::new(capture_files(&store, &source)).unwrap();
    let paths = store.publisher.paths();
    let record = RecordStoreReader::new(&paths.records_dir)
        .read(&id)
        .unwrap();
    let payload = read_manifest(
        &BlobReader::new(paths),
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .unwrap();
    let authority =
        LiveTreeAuthority::from_rooted(PlatformRootedDir::open(&root).unwrap(), &root).unwrap();
    let absent_floor = authority.root_real().join("uncreated/state");
    floors.push(absent_floor.clone());
    let planned = build_restore_plan(
        &store.publisher,
        &payload,
        &root,
        &authority,
        Some(&store.store_root),
        floors,
        None,
        true,
    )
    .unwrap();
    assert_eq!(planned.plan.entries.len(), FILES);
    // One floor per target bounds the executor's floor comparisons by FILES.
    assert_eq!(planned.plan.floor_paths, [absent_floor]);
}

#[test]
fn ignored_subtree_keeps_files_with_unicode_line_separators() {
    let base = TempDir::new("mac-restore-ignore-separators");
    let root = base.0.join("project");
    let source = base.0.join("source");
    let store = open_store(&base.0);
    write_file(&source.join(".ckptignore"), b"/private\n");
    write_file(&source.join("ordinary"), b"saved");
    let id = capture_files(&store, &source);
    let paths = ['\u{2028}', '\u{2029}', '\u{0085}']
        .map(|separator| root.join(format!("PRIVATE/notes{separator}old")));
    for path in &paths {
        write_file(path, b"private");
    }
    let outcome = restore(&store, &root, &id).unwrap();
    assert!(outcome.announcement.deletes.is_empty());
    assert_eq!(fs::read(root.join("ordinary")).unwrap(), b"saved");
    for path in paths {
        assert_eq!(fs::read(path).unwrap(), b"private");
    }
}

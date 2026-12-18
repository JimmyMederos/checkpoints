//! Shared disposable fixtures for the composition-verb suites: a real
//! store (disposable temp dir) plus real project roots captured through
//! the publication path. Mirrors the fixtures the other crates'
//! suites build (checkpoint-store verbs_ops, checkpoint-diff tree_form).

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_format::JsonValue;
use checkpoint_reconcile::execute::ExecuteArgs;
use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney};
use checkpoint_store::{init_store, Publisher};

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn unique_temp(label: &str) -> PathBuf {
    use std::time::{SystemTime, UNIX_EPOCH};

    let path = std::env::temp_dir().join(format!(
        "ckpt-verbtest-{label}-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir(&path).unwrap();
    path
}

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        TempDir(unique_temp(label))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// A fixture's control path is one child of its store or scratch root.
pub struct FixtureControl {
    path: PathBuf,
    #[cfg(target_os = "macos")]
    parent: checkpoint_fs::PlatformRootedDir,
}

impl FixtureControl {
    pub fn new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        Self {
            path: path.to_path_buf(),
            #[cfg(target_os = "macos")]
            parent: checkpoint_fs::PlatformRootedDir::open(path.parent().unwrap()).unwrap(),
        }
    }

    pub fn args(&self, dry_run: bool) -> ExecuteArgs<'_> {
        #[cfg(target_os = "macos")]
        return ExecuteArgs::in_store(
            &self.parent,
            self.path.file_name().unwrap().to_str().unwrap(),
            self.path.clone(),
            dry_run,
        );
        #[cfg(not(target_os = "macos"))]
        ExecuteArgs {
            control_dir: self.path.clone(),
            control: None,
            dry_run,
        }
    }
}

pub fn clock() -> String {
    "2026-08-25T12:00:00.000Z".to_string()
}

pub fn epoch_ms() -> u64 {
    1_767_225_600_000
}

pub struct StoreFixture {
    pub store_root: PathBuf,
    pub publisher: Publisher,
}

/// A disposable store at `<base>/store`.
pub fn open_store(base: &Path) -> StoreFixture {
    let store_root = base.join("store");
    init_store(&store_root, "verbs-project", "verbs-root", epoch_ms).unwrap();
    let publisher = Publisher::open(&store_root).unwrap();
    StoreFixture {
        store_root,
        publisher,
    }
}

/// Capture `root_path` as a files lane into a record; returns the record id.
/// Moves NO head.
pub fn capture_files(fixture: &StoreFixture, root_path: &Path) -> String {
    let mut journey = SaveJourney {
        publisher: &fixture.publisher,
        project_id: "verbs-project",
        root_id: "verbs-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: root_path.to_path_buf(),
            request: CaptureRequest {
                store_root: Some(fixture.store_root.clone()),
                ..Default::default()
            },
        }),
        env: None,
        state: None,
        parent: None,
    };
    let receipt = save_journey(&mut journey).unwrap();
    receipt.save.record.id().as_str().to_string()
}

/// Capture with NO files lane (env-only shape is enough for the absent /
/// no-files-lane laws).
pub fn capture_without_files(fixture: &StoreFixture) -> String {
    let mut journey = SaveJourney {
        publisher: &fixture.publisher,
        project_id: "verbs-project",
        root_id: "verbs-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: None,
        env: None,
        state: None,
        parent: None,
    };
    let receipt = save_journey(&mut journey).unwrap();
    receipt.save.record.id().as_str().to_string()
}

/// Name a head at `record_id` (the `createHead` door the verbs use).
pub fn name_head(fixture: &StoreFixture, name: &str, record_id: &str) {
    use checkpoint_store::heads::{CreateOptions, HeadStore};
    let heads = HeadStore::new(&fixture.publisher).with_now_epoch_ms(epoch_ms);
    if !heads.exists(name).unwrap() {
        heads
            .create(
                name,
                record_id,
                &CreateOptions {
                    promoted: false,
                    forked_from: None,
                    rescue: false,
                },
            )
            .unwrap();
    } else {
        heads
            .move_head(name, record_id, &Default::default())
            .unwrap();
    }
}

pub fn set_current(fixture: &StoreFixture, name: &str) {
    use checkpoint_store::heads::HeadStore;
    let heads = HeadStore::new(&fixture.publisher).with_now_epoch_ms(epoch_ms);
    heads.set_current(name).unwrap();
}

pub fn current_name_of(paths: &checkpoint_format::layout::StorePaths) -> Option<String> {
    use checkpoint_history::heads::{CurrentHead, HeadStoreReader};
    let reader = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    match reader.current().unwrap() {
        CurrentHead::Name(v) => v.as_str().map(str::to_string),
        _ => None,
    }
}

pub fn current_name(fixture: &StoreFixture) -> Option<String> {
    use checkpoint_history::heads::HeadStoreReader;
    let reader = HeadStoreReader::new(
        &fixture.publisher.paths().heads_dir,
        &fixture.publisher.paths().current_file,
    );
    match reader.current().unwrap() {
        checkpoint_history::heads::CurrentHead::Name(v) => v.as_str().map(str::to_string),
        _ => None,
    }
}

/// The named head's full JSON (checkpoint_id lives here).
pub fn read_head(fixture: &StoreFixture, name: &str) -> JsonValue {
    use checkpoint_history::heads::HeadStoreReader;
    let reader = HeadStoreReader::new(
        &fixture.publisher.paths().heads_dir,
        &fixture.publisher.paths().current_file,
    );
    reader.read(name).unwrap()
}

pub fn head_checkpoint_id(head: &JsonValue) -> String {
    match head.as_object().and_then(|o| o.get("checkpoint_id")) {
        Some(JsonValue::Str(s)) => s.clone(),
        _ => panic!("head carries no checkpoint_id"),
    }
}

/// List rescue heads (basis prefix) currently in the store.
pub fn rescue_heads(fixture: &StoreFixture, basis: &str) -> Vec<String> {
    use checkpoint_history::heads::HeadStoreReader;
    let reader = HeadStoreReader::new(
        &fixture.publisher.paths().heads_dir,
        &fixture.publisher.paths().current_file,
    );
    reader
        .list()
        .unwrap()
        .into_iter()
        .filter_map(|h| match h.as_object().and_then(|o| o.get("name")) {
            Some(JsonValue::Str(n)) if n.starts_with(&format!("pre-{basis}-")) => Some(n.clone()),
            _ => None,
        })
        .collect()
}

pub fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

pub type TestResult = Result<(), String>;

/// Standard two-snapshot world used by take tests:
/// - head "main" captured from `project_a`: src/a.mjs = MAIN, src/b.mjs exists only here.
/// - head "side" captured from `project_b`: src/a.mjs = SIDE, src/c.mjs only there.
pub struct TwoLineWorld {
    pub base: TempDir,
    pub store: StoreFixture,
    pub project_main: PathBuf,
    pub project_side: PathBuf,
}

pub enum FileRow {
    /// (relpath, bytes)
    File(&'static str, &'static [u8]),
}

pub fn seed_tree(root: &Path, rows: &[FileRow]) {
    for row in rows {
        match row {
            FileRow::File(rel, bytes) => write_file(&root.join(rel), bytes),
        }
    }
}

/// The fixture shape: BOTH lines are captured from the SAME working
/// directory (same root identity), because two lines of one project share
/// one root. Line "side" is what the directory looked like when a.mjs had
/// its other content, c.mjs existed, and b.mjs did not.
pub fn two_line_world() -> TwoLineWorld {
    let base = TempDir::new("two-line");
    let main_root = base.0.join("project-main");
    seed_tree(
        &main_root,
        &[
            FileRow::File("src/a.mjs", b"MAIN-A\n"),
            FileRow::File("src/b.mjs", b"B-ONLY-IN-MAIN\n"),
            FileRow::File("readme.md", b"readme\n"),
        ],
    );
    let store = open_store(&base.0);
    let main_record = capture_files(&store, &main_root);
    // Evolve the SAME directory into the "side" state and capture again.
    std::fs::remove_file(main_root.join("src/b.mjs")).unwrap();
    seed_tree(
        &main_root,
        &[
            FileRow::File("src/a.mjs", b"SIDE-A\n"),
            FileRow::File("src/c.mjs", b"C-ONLY-IN-SIDE\n"),
        ],
    );
    let side_record = capture_files(&store, &main_root);
    name_head(&store, "main", &main_record);
    name_head(&store, "side", &side_record);
    set_current(&store, "main");
    // Put the working tree back on the MAIN state so take assertions read
    // honestly (a=MAIN, b present, c absent).
    std::fs::remove_file(main_root.join("src/c.mjs")).unwrap();
    seed_tree(
        &main_root,
        &[
            FileRow::File("src/a.mjs", b"MAIN-A\n"),
            FileRow::File("src/b.mjs", b"B-ONLY-IN-MAIN\n"),
        ],
    );
    let project_side = base.0.join("unused-side-root");
    TwoLineWorld {
        base,
        store,
        project_main: main_root,
        project_side,
    }
}

pub fn ok(result: Result<(), checkpoint_format::CheckpointError>) -> TestResult {
    result.map_err(|e| format!("refused {}: {}", e.code, e.message))
}

/// Capture `root_path` as FILES plus a STATE lane declaring `floor_path` as
/// its one floor. Moves NO head.
pub fn capture_files_and_state(
    fixture: &StoreFixture,
    root_path: &Path,
    floor_path: &Path,
) -> String {
    capture_files_and_state_floors(fixture, root_path, &[("messages", floor_path)])
}

/// Capture FILES plus a STATE lane with the floor declarations in order.
pub fn capture_files_and_state_floors(
    fixture: &StoreFixture,
    root_path: &Path,
    declared_floors: &[(&str, &Path)],
) -> String {
    use checkpoint_format::JsonObject;
    use checkpoint_store::save::StateJourneySpec;
    let floors = JsonValue::Array(
        declared_floors
            .iter()
            .map(|(name, path)| {
                JsonValue::Object(JsonObject::from([
                    ("name", JsonValue::from(*name)),
                    ("path", JsonValue::from(path.display().to_string())),
                ]))
            })
            .collect(),
    );
    let mut journey = SaveJourney {
        publisher: &fixture.publisher,
        project_id: "verbs-project",
        root_id: "verbs-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: root_path.to_path_buf(),
            request: CaptureRequest {
                store_root: Some(fixture.store_root.clone()),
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
    receipt.save.record.id().as_str().to_string()
}

/// Overwrite the STATE manifest blob of `record_id` with garbage: the lane
/// is still PRESENT in the record, but reading it now fails (hash
/// mismatch). The regression fixture for "unreadable is not absent".
pub fn corrupt_state_manifest(fixture: &StoreFixture, record_id: &str) {
    let paths = fixture.publisher.paths();
    let record_path = paths
        .records_dir
        .join(&record_id[..2])
        .join(format!("{record_id}.json"));
    let record =
        checkpoint_format::parse_json(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
    let hash = record
        .as_object()
        .and_then(|o| o.get("lanes"))
        .and_then(|l| l.as_object())
        .and_then(|l| l.get("state"))
        .and_then(|e| e.as_object())
        .and_then(|e| e.get("manifest_hash"))
        .and_then(JsonValue::as_str)
        .expect("record carries a state lane")
        .to_string();
    let blob = paths.objects_dir.join(&hash[..2]).join(&hash);
    assert!(blob.exists(), "state manifest blob at {}", blob.display());
    std::fs::write(&blob, b"{ this is not the manifest").unwrap();
}

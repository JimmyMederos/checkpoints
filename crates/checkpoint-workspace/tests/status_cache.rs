//! Actual saved-content comparisons with and without historical stat bookkeeping.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::{cache_file_for, root_identity, Boundary, CaptureRequest};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_store::save::{
    captured_files_lane_with_notices, checkpoint_if_changed, CheckpointArgs,
};
use checkpoint_store::Publisher;
use checkpoint_workspace::classify::Policy;
use checkpoint_workspace::status::workspace_status_under;
use checkpoint_workspace::{policy, saved, workspace_status, workspace_status_against, Saved};

struct Fixture {
    base: PathBuf,
    tree: PathBuf,
    store: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let tick = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let base = std::env::temp_dir().join(format!(
            "ckpt-status-cache-{}-{tick}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&base).unwrap();
        let tree = base.join("tree");
        let store = base.join("store");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join(".ckptignore"), b"ignored/\n").unwrap();
        fs::write(tree.join("a.txt"), b"original bytes\n").unwrap();
        fs::create_dir(tree.join("ignored")).unwrap();
        fs::write(tree.join("ignored/output"), b"ignored bytes\n").unwrap();
        let now = || 1_700_000_000_000;
        checkpoint_store::init_store(&store, "demo", "demo", now).unwrap();
        let publisher = Publisher::open(&store).unwrap();
        let request = CaptureRequest {
            store_root: Some(store.clone()),
            ..CaptureRequest::default()
        };
        let (payload, _) = captured_files_lane_with_notices(&publisher, &tree, &request).unwrap();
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
                source_tree: Some(&tree),
                message: None,
            },
        )
        .unwrap();
        Self { base, tree, store }
    }

    fn cache(&self) -> PathBuf {
        cache_file_for(&self.store, &root_identity(&self.tree))
    }

    fn clear_cache(&self) {
        match fs::remove_file(self.cache()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("remove this fixture's cache: {error}"),
        }
    }

    fn compatible_status(&self) -> checkpoint_workspace::WorkspaceStatus {
        workspace_status_against(&self.tree, &self.store, None).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

#[test]
fn ordinary_status_keeps_an_absent_cache_absent_with_identical_answers() {
    let fixture = Fixture::new();
    fixture.clear_cache();
    let reference = fixture.compatible_status();
    assert!(matches!(reference.saved, Saved::Saved { .. }));
    assert!(
        fixture.cache().is_file(),
        "positive control: the compatibility route creates a real cache"
    );
    fixture.clear_cache();
    let status = workspace_status(&fixture.tree, &fixture.store).unwrap();
    assert_eq!(status.to_json(), reference.to_json());
    assert!(
        !fixture.cache().exists(),
        "ordinary status does not warm it"
    );
}

#[test]
fn ordinary_status_leaves_valid_and_corrupt_caches_untouched_and_hashes_edits() {
    let fixture = Fixture::new();
    fixture.clear_cache();
    let reference = fixture.compatible_status();
    let valid = fs::read(fixture.cache()).unwrap();
    assert!(!valid.is_empty());
    for bytes in [valid.as_slice(), b"corrupt historical stat memo".as_slice()] {
        fs::write(fixture.cache(), bytes).unwrap();
        let modified = fs::metadata(fixture.cache()).unwrap().modified().unwrap();
        let status = workspace_status(&fixture.tree, &fixture.store).unwrap();
        assert_eq!(status.to_json(), reference.to_json());
        assert_eq!(fs::read(fixture.cache()).unwrap(), bytes);
        assert_eq!(
            fs::metadata(fixture.cache()).unwrap().modified().unwrap(),
            modified
        );
    }

    let file = fixture.tree.join("a.txt");
    let previous_mtime = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, b"different data\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(previous_mtime)
        .unwrap();
    assert_eq!(
        fs::metadata(&file).unwrap().len(),
        b"original bytes\n".len() as u64
    );
    assert_eq!(
        fs::metadata(&file).unwrap().modified().unwrap(),
        previous_mtime
    );
    let changed = workspace_status(&fixture.tree, &fixture.store).unwrap();
    let Saved::Unsaved(difference) = &changed.saved else {
        panic!(
            "completed same-size edit must be unsaved: {:?}",
            changed.saved
        );
    };
    assert_eq!(difference.modified, 1);
    assert_eq!(difference.added, 0);
    assert_eq!(difference.removed, 0);
    assert_eq!(difference.sample, ["a.txt"]);
    assert_eq!(
        fs::read(fixture.cache()).unwrap(),
        b"corrupt historical stat memo",
        "fresh byte comparison does not repair the historical file"
    );
    assert_eq!(changed.to_json(), fixture.compatible_status().to_json());
    assert_ne!(
        fs::read(fixture.cache()).unwrap(),
        b"corrupt historical stat memo"
    );
}

#[test]
fn named_policy_and_public_saved_comparisons_keep_cache_bookkeeping() {
    let fixture = Fixture::new();
    fixture.clear_cache();
    let named = workspace_status_against(&fixture.tree, &fixture.store, Some("main")).unwrap();
    assert!(matches!(named.saved, Saved::Saved { .. }));
    assert!(fixture.cache().is_file());

    fixture.clear_cache();
    let resolved = policy::resolve(&fixture.tree, &fixture.store).unwrap();
    let fixed =
        workspace_status_under(&fixture.tree, &fixture.store, Some("main"), Some(&resolved))
            .unwrap();
    assert_eq!(fixed.to_json(), named.to_json());
    assert!(fixture.cache().is_file());

    fixture.clear_cache();
    let rooted = PlatformRootedDir::open(&fixture.tree).unwrap();
    let policy = Policy {
        ignore: resolved.ignore,
        boundary: Boundary::new(&fixture.tree).with_store_root(&fixture.store),
    };
    let walked = checkpoint_workspace::observe::observe_files(&rooted, &policy).unwrap();
    assert!(walked.cannot_tell.is_empty());
    let (answer, unreadable) = saved::check(
        saved::load_head_named(&fixture.store, Some("main")),
        &fixture.store,
        &fixture.tree,
        &rooted,
        &walked.entries,
        &policy,
        0,
    );
    assert!(matches!(answer, Saved::Saved { .. }));
    assert!(unreadable.is_empty());
    assert!(
        fixture.cache().is_file(),
        "public saved comparison stays cached"
    );
}

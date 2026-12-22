//! Status compares current bytes with the saved ones and writes nothing to the
//! store. Older versions kept a stat table in `cache/`; one that is still there
//! is neither read nor touched.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::CaptureRequest;
use checkpoint_store::save::{
    captured_files_lane_with_notices, checkpoint_if_changed, CheckpointArgs,
};
use checkpoint_store::Publisher;
use checkpoint_workspace::{workspace_status, workspace_status_against, Saved};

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
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

#[test]
fn status_reads_current_bytes_and_leaves_the_store_alone() {
    let fixture = Fixture::new();
    let cache = fixture.store.join("cache");
    assert!(!cache.exists(), "a save writes no stat table");
    fs::create_dir(&cache).unwrap();
    let table = cache.join(format!("stat-r2-{}.bin", "0".repeat(32)));
    fs::write(&table, b"a table of an older version").unwrap();
    let modified = fs::metadata(&table).unwrap().modified().unwrap();

    for head in [None, Some("main")] {
        let status = workspace_status_against(&fixture.tree, &fixture.store, head).unwrap();
        assert!(matches!(status.saved, Saved::Saved { .. }), "{head:?}");
    }

    let file = fixture.tree.join("a.txt");
    let previous = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, b"different data\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(previous)
        .unwrap();
    assert_eq!(fs::metadata(&file).unwrap().len(), 15, "the same size");
    let changed = workspace_status(&fixture.tree, &fixture.store).unwrap();
    let Saved::Unsaved(difference) = &changed.saved else {
        panic!("a same-size edit must be unsaved: {:?}", changed.saved);
    };
    assert_eq!(
        (difference.added, difference.modified, difference.removed),
        (0, 1, 0)
    );
    assert_eq!(difference.sample, ["a.txt"]);

    assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
    assert_eq!(fs::read(&table).unwrap(), b"a table of an older version");
    assert_eq!(fs::metadata(&table).unwrap().modified().unwrap(), modified);
}

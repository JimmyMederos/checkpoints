use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub static ENV: Mutex<()> = Mutex::new(());

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

pub fn fixture() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "checkpoint-gc-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../checkpoint-conformance/fixtures/full-lanes");
    copy_tree(&source, &root);
    root
}

pub fn add_orphans(root: &Path) -> (PathBuf, PathBuf) {
    let record_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let blob_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let record = root.join("records/aa").join(format!("{record_id}.json"));
    let blob = root.join("objects/bb").join(blob_id);
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
    std::fs::write(&record, b"orphan record\n").unwrap();
    std::fs::write(&blob, b"orphan blob\n").unwrap();
    (record, blob)
}

pub fn with_clock<T>(clock: &str, run: impl FnOnce() -> T) -> T {
    let _guard = ENV.lock().unwrap_or_else(|error| error.into_inner());
    std::env::set_var("CHECKPOINT_RS_NOW_MS", clock);
    let value = run();
    std::env::remove_var("CHECKPOINT_RS_NOW_MS");
    value
}

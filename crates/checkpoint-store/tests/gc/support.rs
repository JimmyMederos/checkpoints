use std::path::{Path, PathBuf};
use std::sync::Mutex;

use checkpoint_testdir::TestDir;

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

pub fn fixture() -> TestDir {
    // The counter makes the name unique: the clock alone is not (a coarse
    // Windows timer gave two tests one fixture directory, and they trampled it).
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "checkpoint-gc-{}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    let root = TestDir::adopt(root);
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

/// A record id present in the full-lanes fixture (the head `main` tip).
pub const TIP: &str = "98415d06c14e0ee2492f8dfb17c09761fbac2a82542db4609cabba0c30b84d5d";

/// Write a head file with exactly the keys a verb would, plus the optional
/// rescue stamp / promotion. Canonical bytes, like the store writes.
pub fn write_head(
    root: &Path,
    name: &str,
    checkpoint_id: &str,
    created_at: &str,
    rescue: bool,
    promoted: bool,
) -> PathBuf {
    use checkpoint_format::{JsonObject, JsonValue};
    let mut head = JsonObject::from([
        ("name", JsonValue::from(name)),
        ("checkpoint_id", JsonValue::from(checkpoint_id)),
        ("promoted", JsonValue::Bool(promoted)),
        ("forked_from", JsonValue::from("main")),
        ("created_at", JsonValue::from(created_at)),
        ("updated_at", JsonValue::from(created_at)),
    ]);
    if rescue {
        head.set("rescue", JsonValue::Bool(true));
    }
    let path = root
        .join("heads")
        .join(checkpoint_format::heads::head_filename(name).unwrap());
    std::fs::write(
        &path,
        checkpoint_format::canonicalize(&JsonValue::Object(head)).unwrap(),
    )
    .unwrap();
    path
}

/// Add a record reachable from nothing but whatever head is later pointed
/// at it (same shape the crash suite uses for orphans). Returns its id.
pub fn add_record(root: &Path, nonce: i64) -> String {
    use checkpoint_format::JsonValue;
    let source = std::fs::read_dir(root.join("records"))
        .unwrap()
        .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
        .next()
        .unwrap()
        .unwrap()
        .path();
    let JsonValue::Object(mut record) =
        checkpoint_format::parse_json(&std::fs::read_to_string(source).unwrap()).unwrap()
    else {
        unreachable!()
    };
    record.remove("id");
    record.remove("integrity");
    record.set("parents", JsonValue::Array(Vec::new()));
    record.set(
        "short_serial",
        JsonValue::from(format!("rescue-only-{nonce}")),
    );
    record.set("gc_orphan_nonce", JsonValue::Int(nonce));
    let id = checkpoint_format::records::compute_id(&record).unwrap();
    record.set("id", JsonValue::from(id.clone()));
    let integrity = checkpoint_format::records::compute_integrity(&record).unwrap();
    record.set("integrity", JsonValue::from(integrity));
    let path = root
        .join("records")
        .join(id.shard())
        .join(format!("{id}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        checkpoint_format::canonicalize(&JsonValue::Object(record)).unwrap(),
    )
    .unwrap();
    id.to_string()
}

/// Re-stamp `store.json` with (or without) a `retention` block.
pub fn set_retention(root: &Path, retention: Option<checkpoint_format::JsonValue>) {
    use checkpoint_format::JsonValue;
    let path = root.join("store.json");
    let JsonValue::Object(mut config) =
        checkpoint_format::parse_json(&std::fs::read_to_string(&path).unwrap()).unwrap()
    else {
        unreachable!()
    };
    config.remove("integrity");
    match retention {
        Some(value) => config.set("retention", value),
        None => {
            config.remove("retention");
        }
    }
    let stamped = checkpoint_format::stamp_config(&config).unwrap();
    std::fs::write(
        path,
        checkpoint_format::canonicalize(&JsonValue::Object(stamped)).unwrap(),
    )
    .unwrap();
}

/// `n` stamped rescue heads `pre-main-<i>` created one second apart from
/// `2026-02-01T00:00:00Z`, all at the fixture tip.
pub fn add_rescue_heads(root: &Path, n: usize) -> Vec<String> {
    (0..n)
        .map(|index| {
            let name = format!("pre-main-{index:02}");
            let created = format!("2026-02-01T00:00:{index:02}.000Z");
            write_head(root, &name, TIP, &created, true, false);
            name
        })
        .collect()
}

pub fn gc(root: &Path, consented: bool, clock: &str) -> checkpoint_store::GcOutcome {
    with_clock(clock, || {
        checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
            root: root.to_path_buf(),
            consented,
            project_id: None,
        })
        .unwrap()
    })
}

pub fn names(rows: &checkpoint_format::JsonValue, key: &str) -> Vec<String> {
    rows.as_object()
        .unwrap()
        .get(key)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            row.as_object()
                .unwrap()
                .get("name")
                .and_then(checkpoint_format::JsonValue::as_str)
                .unwrap()
                .to_string()
        })
        .collect()
}

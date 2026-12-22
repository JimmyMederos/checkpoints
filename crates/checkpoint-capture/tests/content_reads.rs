//! Every selected file is read and hashed on every capture and comparison;
//! metadata never stands in for content (docs/HAZARDS.md H99).

#![cfg(target_os = "linux")]

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::SystemTime;

use checkpoint_capture::{capture_files, hash_files, CaptureRequest, MemorySink, RaceProbe};
use checkpoint_format::{sha256_hex, JsonValue};
use checkpoint_fs::{ByteBudget, StdRootedDir};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-reads-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

#[derive(Default)]
struct CountReads(AtomicUsize);

impl RaceProbe for CountReads {
    fn on_hashed(&self, _rel: &str) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn capture(root: &Path, probe: &CountReads) -> Vec<(String, String)> {
    let rooted = StdRootedDir::open(root).unwrap();
    let payload = capture_files(
        root,
        &rooted,
        CaptureRequest::default(),
        &mut MemorySink::default(),
        probe,
    )
    .unwrap()
    .payload;
    let text = |entry: &JsonValue, key: &str| {
        let value = entry.as_object().unwrap().get(key).unwrap();
        value.as_str().unwrap().to_string()
    };
    let entries = payload.as_object().unwrap().get("entries").unwrap();
    entries
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| (text(entry, "path"), text(entry, "hash")))
        .collect()
}

/// `count` files in 17 directories, with their sorted (path, hash) rows.
fn tree(root: &Path, count: usize) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    for i in 0..count {
        let rel = format!("dir{:02}/f{i:03}", i % 17);
        let body = format!("file {i} {}", "z".repeat(i % 50));
        std::fs::create_dir_all(root.join(format!("dir{:02}", i % 17))).unwrap();
        std::fs::write(root.join(&rel), &body).unwrap();
        rows.push((rel, sha256_hex(body.as_bytes())));
    }
    rows.sort();
    rows
}

fn mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

/// Other bytes of the same length, with the old modification time put back.
fn rewrite_in_disguise(path: &Path) -> String {
    let when = mtime(path);
    let bytes = vec![b'#'; std::fs::read(path).unwrap().len()];
    std::fs::write(path, &bytes).unwrap();
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(when).unwrap();
    assert_eq!(mtime(path), when);
    sha256_hex(&bytes)
}

#[test]
fn parallel_capture_is_exact_and_rereads_an_unchanged_tree() {
    let base = TempDir::new("parallel");
    let expected = tree(&base.0, 400);
    for round in 0..3 {
        let reads = CountReads::default();
        assert_eq!(capture(&base.0, &reads), expected, "round {round}");
        assert_eq!(reads.0.load(Ordering::SeqCst), 400, "round {round}");
    }
}

#[test]
fn an_edit_that_keeps_size_and_mtime_is_captured() {
    let base = TempDir::new("disguise");
    let mut expected = tree(&base.0, 20);
    let reads = CountReads::default();
    assert_eq!(capture(&base.0, &reads), expected);
    expected[3].1 = rewrite_in_disguise(&base.0.join(&expected[3].0));
    assert_eq!(capture(&base.0, &reads), expected);
}

#[test]
fn hash_files_answers_in_order_from_current_bytes_under_the_budget() {
    let base = TempDir::new("hash");
    let mut rows = tree(&base.0, 40);
    let mut paths: Vec<String> = rows.iter().map(|(path, _)| path.clone()).collect();
    paths.insert(7, "gone.txt".to_string());
    let rooted = StdRootedDir::open(&base.0).unwrap();
    let run = || -> Vec<Option<String>> {
        hash_files(&rooted, &paths, ByteBudget::FILES_CONTENT)
            .into_iter()
            .map(|outcome| outcome.unwrap())
            .collect()
    };
    let truth = |rows: &[(String, String)]| {
        let mut hashes: Vec<_> = rows.iter().map(|(_, hash)| Some(hash.clone())).collect();
        hashes.insert(7, None);
        hashes
    };
    assert_eq!(run(), truth(&rows));
    rows[0].1 = rewrite_in_disguise(&base.0.join(&rows[0].0));
    assert_eq!(run(), truth(&rows));

    let small = hash_files(&rooted, &paths[..1], ByteBudget::custom("files-content", 1));
    assert_eq!(small[0].as_ref().unwrap_err().code, "fs/budget-exceeded");
}

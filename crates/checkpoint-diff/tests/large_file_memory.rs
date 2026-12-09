//! A file over the line-diff ceiling is answered `too-large` before its
//! body is read: a diff of two 256 MiB versions
//! must not hold half a gigabyte only to say it will not diff them. A
//! peak-tracking global allocator (this test binary only) measures what one
//! diff holds at once.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_diff::{diff_checkpoints, diff_tree, DiffOptions, MAX_DIFF_FILE_BYTES};
use checkpoint_format::sha256_hex;
use checkpoint_format::value::JsonValue;
use checkpoint_history::store::StoreReader;
use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney};

struct Peak;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    let now = LIVE.fetch_add(by, Ordering::SeqCst) + by;
    PEAK.fetch_max(now, Ordering::SeqCst);
}

// SAFETY: forwards every call unchanged to the system allocator.
unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() {
            grew(layout.size());
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = System.realloc(ptr, layout, new_size);
        if !new.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
            grew(new_size);
        }
        new
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc_zeroed(layout);
        if !ptr.is_null() {
            grew(layout.size());
        }
        ptr
    }
}

#[global_allocator]
static ALLOC: Peak = Peak;

/// The most `run` held at once beyond what was live when it began.
fn peak_during<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let base = LIVE.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    let out = run();
    (out, PEAK.load(Ordering::SeqCst).saturating_sub(base))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-diff-large-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn clock() -> String {
    "2026-04-05T06:07:08.000Z".to_string()
}

fn save(store: &Path, project: &Path) -> String {
    let publisher = checkpoint_store::Publisher::open(store).unwrap();
    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: "diff-project",
        root_id: "diff-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: project.to_path_buf(),
            request: CaptureRequest {
                store_root: Some(store.to_path_buf()),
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

/// Twice the ceiling, so reading even one side whole breaks the bound.
const BIG: usize = 2 * MAX_DIFF_FILE_BYTES + 4096;

fn big_text(line: &[u8]) -> Vec<u8> {
    line.iter().copied().cycle().take(BIG).collect()
}

fn row<'a>(answer: &'a JsonValue, path: &str) -> &'a JsonValue {
    answer
        .as_object()
        .and_then(|o| o.get("files"))
        .and_then(JsonValue::as_array)
        .and_then(|rows| {
            rows.iter().find(|r| {
                r.as_object()
                    .and_then(|o| o.get("path"))
                    .and_then(JsonValue::as_str)
                    == Some(path)
            })
        })
        .unwrap_or_else(|| panic!("no row for {path}: {answer:?}"))
}

fn get<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    value
        .as_object()
        .and_then(|o| o.get(key))
        .unwrap_or_else(|| panic!("no {key:?} in {value:?}"))
}

/// One test, run in order: the allocator's peak is process-wide, so the
/// scenarios must not overlap.
#[test]
fn a_file_over_the_line_diff_ceiling_is_refused_before_it_is_read() {
    let project = TempDir::new("proj");
    let store = TempDir::new("store");
    checkpoint_store::init_store_legacy_loose(&store.0, "diff-project", "diff-root", || {
        1_767_225_600_000
    })
    .unwrap();
    std::fs::write(project.0.join("small.txt"), b"one\n").unwrap();
    let from_bytes = big_text(b"a line from the first save\n");
    std::fs::write(project.0.join("big.txt"), &from_bytes).unwrap();
    let from = save(&store.0, &project.0);
    std::fs::write(project.0.join("small.txt"), b"two\n").unwrap();
    std::fs::write(
        project.0.join("big.txt"),
        big_text(b"a line from the second one\n"),
    )
    .unwrap();
    let to = save(&store.0, &project.0);
    let tree_bytes = big_text(b"a line only the tree holds\n");
    std::fs::write(project.0.join("big.txt"), &tree_bytes).unwrap();
    drop(from_bytes);

    let reader = StoreReader::new(&store.0);
    let options = DiffOptions::default();
    let too_large = format!("over the {MAX_DIFF_FILE_BYTES}-byte line-diff ceiling");

    // Checkpoint form: neither stored side is read.
    let (answer, held) = peak_during(|| diff_checkpoints(&reader, Some(&from), &to, &options));
    let answer = answer.unwrap();
    let hunks = row(&answer, "big.txt");
    assert_eq!(
        get(hunks, "hunks_state").as_str(),
        Some("too-large"),
        "{hunks:?}"
    );
    assert_eq!(
        get(hunks, "hunks_detail").as_str(),
        Some(too_large.as_str())
    );
    let small = row(&answer, "small.txt");
    assert_eq!(
        get(small, "hunks_state").as_str(),
        Some("complete"),
        "{small:?}"
    );
    assert!(
        held < MAX_DIFF_FILE_BYTES,
        "the checkpoint diff held {held} bytes at once for two {BIG}-byte sides"
    );

    // Tree form: the stored side is not read, and the tree side is hashed
    // as it streams (its hash is still reported) but never held whole.
    let (answer, held) = peak_during(|| diff_tree(&reader, Some(&to), &project.0, &options));
    let answer = answer.unwrap();
    let big = row(&answer, "big.txt");
    let hunks = big;
    assert_eq!(
        get(hunks, "hunks_state").as_str(),
        Some("too-large"),
        "{hunks:?}"
    );
    assert_eq!(
        get(hunks, "hunks_detail").as_str(),
        Some(too_large.as_str())
    );
    assert_eq!(
        get(get(big, "to"), "hash").as_str(),
        Some(sha256_hex(&tree_bytes).as_str()),
        "the tree side's hash is reported as before"
    );
    assert!(
        held < MAX_DIFF_FILE_BYTES,
        "the tree diff held {held} bytes at once for two {BIG}-byte sides"
    );

    // A small manifest size must not permit an oversized loose object to
    // bypass the hunk read limit.
    let small_hash = sha256_hex(b"one\n");
    let small_object = store
        .0
        .join("objects")
        .join(&small_hash[..2])
        .join(&small_hash);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&small_object)
        .unwrap()
        .set_len(BIG as u64)
        .unwrap();
    let (checkpoint_answer, held) =
        peak_during(|| diff_checkpoints(&reader, Some(&from), &to, &options));
    let checkpoint_answer = checkpoint_answer.unwrap();
    assert_eq!(
        get(row(&checkpoint_answer, "small.txt"), "hunks_state").as_str(),
        Some("too-large")
    );
    assert!(
        held < MAX_DIFF_FILE_BYTES,
        "the checkpoint diff held {held} bytes for an oversized object with a small manifest size"
    );
    std::fs::write(small_object, b"one\n").unwrap();

    // A large side whose object is gone still answers content-gone.
    let from_hash = get(get(row(&answer, "big.txt"), "from"), "hash")
        .as_str()
        .unwrap()
        .to_string();
    let object = store
        .0
        .join("objects")
        .join(&from_hash[..2])
        .join(&from_hash);
    std::fs::remove_file(&object).unwrap_or_else(|e| panic!("{}: {e}", object.display()));
    let reader = StoreReader::new(&store.0);
    let answer = diff_tree(&reader, Some(&to), &project.0, &options).unwrap();
    let hunks = row(&answer, "big.txt");
    assert_eq!(
        get(hunks, "hunks_state").as_str(),
        Some("content-gone"),
        "{hunks:?}"
    );
    let answer = diff_checkpoints(&reader, Some(&from), &to, &options).unwrap();
    let hunks = row(&answer, "big.txt");
    assert_eq!(
        get(hunks, "hunks_state").as_str(),
        Some("content-gone"),
        "{hunks:?}"
    );
}

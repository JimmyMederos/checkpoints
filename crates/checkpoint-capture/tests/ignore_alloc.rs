//! The ignore matcher must not allocate per entry: patterns are compiled once
//! when the `IgnoreSet` is built, and matching a path against them reuses
//! per-thread buffers. A counting global allocator (this test binary only)
//! proves it for a realistic 20-pattern file over ASCII and non-ASCII paths.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use checkpoint_capture::{is_ignored, IgnoreSet};

struct Counting;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

fn bump() {
    if COUNTING.with(Cell::get) {
        ALLOCS.with(|n| n.set(n.get() + 1));
    }
}

// SAFETY: forwards every call unchanged to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        System.realloc(ptr, layout, new_size)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        System.alloc_zeroed(layout)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const PATTERNS: [&str; 20] = [
    "target/",
    "node_modules/",
    "dist/",
    "build/",
    ".next/",
    ".cache/",
    "__pycache__/",
    "*.pyc",
    "*.log",
    "*.tmp",
    "*.swp",
    "*.o",
    "*.class",
    ".DS_Store",
    "Thumbs.db",
    "/coverage",
    ".venv/",
    "vendor/bundle/",
    "*.min.map",
    "**/generated/tmp",
];

#[test]
fn matching_a_path_against_twenty_patterns_allocates_nothing() {
    let set = IgnoreSet::explicit(None, PATTERNS.iter().map(|p| p.to_string()).collect());
    let paths = [
        "src/main.rs",
        "web/node_modules/left-pad/index.js",
        "crates/a/target/debug/deps/x.o",
        "docs/guide/intro.md",
        "a/very/deep/path/with/many/segments/and/a/file.log",
        "src/caf\u{e9}/m\u{fc}nchen/data.json",
        "src/caf\u{e9}/generated/tmp/out.bin",
        "src/caf\u{e9}/line\u{2028}break/x.pyc",
    ];
    // Warm up: a thread's reusable buffers may grow on first sight of the
    // longest path; the steady state is what the walk pays per entry.
    for path in paths {
        is_ignored(path, &set);
    }
    COUNTING.with(|c| c.set(true));
    let mut hits = 0;
    for _ in 0..50 {
        for path in paths {
            hits += usize::from(is_ignored(path, &set));
        }
    }
    COUNTING.with(|c| c.set(false));
    assert!(hits > 0, "the test paths must exercise real matches");
    assert_eq!(
        ALLOCS.with(Cell::get),
        0,
        "is_ignored allocated in the steady state"
    );
}

//! Resource measurement for the parser comparison, single-threaded so the
//! counting allocator sees exactly one parse at a time (the test target runs
//! tests on parallel threads, which cross-talks the counters — measured and
//! confirmed: 10k-key peak read 25MB there vs 1.4MB isolated).
//!
//! Run: cargo run -p checkpoint-format --example parser_resources
//! Output: target/parser-comparison-resources.csv (workspace target dir)

#[path = "../tests/parser_comparison/candidate_b.rs"]
mod candidate_b;
#[path = "../tests/parser_comparison/corpus.rs"]
mod corpus;

use std::sync::atomic::{AtomicUsize, Ordering};

use checkpoint_format::{parse_json_bytes, JsonValue};

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static CUMULATIVE: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

unsafe impl std::alloc::GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let ptr = unsafe { std::alloc::System.alloc(layout) };
        if !ptr.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
            CUMULATIVE.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { std::alloc::System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn main() {
    println!("case,parser,outcome,input_bytes,peak_live_bytes,cumulative_bytes,micros");
    let mut rows = Vec::new();
    for entry in corpus::hostile_corpus()
        .into_iter()
        .chain(corpus::lane_c_corpus())
    {
        for (pname, parser) in [
            (
                "A",
                parse_json_bytes
                    as fn(&[u8]) -> Result<JsonValue, checkpoint_format::CheckpointError>,
            ),
            (
                "B",
                candidate_b::parse_b
                    as fn(&[u8]) -> Result<JsonValue, checkpoint_format::CheckpointError>,
            ),
        ] {
            let start_current = CURRENT.load(Ordering::Relaxed);
            let start_cum = CUMULATIVE.load(Ordering::Relaxed);
            PEAK.store(start_current, Ordering::Relaxed);
            let start = std::time::Instant::now();
            let result: Result<JsonValue, _> = parser(&entry.bytes);
            let outcome = match &result {
                Ok(_) => "accept".to_string(),
                Err(e) => e.code.to_string(),
            };
            let micros = start.elapsed().as_micros();
            let peak = PEAK.load(Ordering::Relaxed) - start_current;
            let cum = CUMULATIVE.load(Ordering::Relaxed) - start_cum;
            drop(result);
            rows.push(format!(
                "{},{pname},{outcome},{},{peak},{cum},{micros}",
                entry.name,
                entry.bytes.len()
            ));
        }
    }
    // Workspace-level target/, not the crate dir (a crate-local target/
    // would look like build artifacts owned by this crate).
    let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/parser-comparison-resources.csv");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&out, rows.join("\n") + "\n").unwrap();
    eprintln!("wrote {} ({} rows)", out.display(), rows.len());
}

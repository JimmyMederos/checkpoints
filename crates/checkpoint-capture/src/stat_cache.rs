//! A historical memo of "this path, with this stat tuple, hashed to H".
//! Metadata is NOT evidence that current content still hashes to H. Dirty
//! shared mmap pages can change without another timestamp update; timestamp
//! restoration and platform-specific metadata limits provide other examples.
//!
//! # The law
//!
//! Capture and observation ALWAYS read and hash current source bytes. A
//! cached digest never supplies a manifest entry or a comparison result.
//! The table is retained for API/format compatibility; identical rows are
//! carried forward only AFTER a fresh read verifies their digest and stamp.
//!
//! - any parse error, checksum failure, version mismatch, foreign root,
//!   oversize file or unreadable file loads as an EMPTY cache (never a
//!   refusal, never partial trust);
//! - [`StatCache::lookup`] returns a historical candidate only when the
//!   stat tuple matches and its timestamps precede the original read by
//!   the configured margin. This heuristic NEVER proves current content;
//! - an entry is only RECORDED when before/after stat observations agree
//!   and the hashed byte count matches. Equality does not establish that
//!   bytes stayed unchanged during the read or afterward;
//! - missing fields affect only the recorded observations, never the
//!   returned content digest. No platform depends on timestamps for content
//!   correctness.
//!
//! Store location, format and bounds: one file per capture root under the
//! store's `cache/` directory, written atomically (temp + rename, no fsync:
//! a torn file fails its trailing SHA-256 and is ignored), versioned, and
//! bounded to [`MAX_CACHE_BYTES`] / [`MAX_CACHE_ENTRIES`].

mod observation;
mod stamp;
mod table;
mod threads;

pub use observation::{hash_files_cached, hash_files_cached_stamped, probe_stamp, HashOutcome};
pub use stamp::{now_ns, StatStamp};
pub(crate) use table::hex_to_bytes;
pub use table::{
    cache_file_for, Learned, StatCache, StatCacheOptions, DEFAULT_RACY_MARGIN, MAX_CACHE_BYTES,
    MAX_CACHE_ENTRIES,
};
pub use threads::{default_threads, run_ordered};

//! What one stat says about a file, and content hashing on several threads.
//!
//! Metadata is NOT evidence of content: dirty shared mmap pages can change
//! without another timestamp update, and timestamps can be put back. Capture
//! and comparison ALWAYS read and hash the current bytes (docs/HAZARDS.md
//! H99). A [`StatStamp`] only ever says "look again".

mod hash;
mod stamp;
mod threads;

pub use hash::{hash_files, HashOutcome};
pub use stamp::{now_ns, StatStamp, RACY_MARGIN};
pub use threads::{default_threads, run_ordered};

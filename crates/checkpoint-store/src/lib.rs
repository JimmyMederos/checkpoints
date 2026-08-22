//! checkpoint-store — the write-authority boundary.
//!
//! Everything that mints persisted entities lives here: immutable object
//! publication ([`publish`]), immutable record publication ([`record`]),
//! lane-manifest publication ([`manifest`]), disposable store initialization
//! ([`init`]), and the Gate-2 save prefix ([`save`]). Read-side crates
//! (`checkpoint-cas`, `checkpoint-history`) stay read-pure.
//!
//! Crash/pause seams ([`seam`]) mirror the JS env protocol so the existing
//! torture harness carries over. Randomness and staging names live in the
//! private [`rand`] module (std-only; see its docs for the dependency
//! ruling).
//!
//! Status: Gate 2. The save prefix ends at record publication; heads and
//! journal are Gate 3 (rust-campaign/GATE2-INTERFACES.md).

#![forbid(unsafe_code)]

pub mod init;
pub mod manifest;
pub mod publish;
pub mod record;
pub mod save;
pub mod seam;

mod rand;

pub use init::{init_store, iso_ms_utc, new_kdf_settings, InitOutcome, InitializedStore};
pub use manifest::{write_manifest, LaneSpec, ManifestPublication};
pub use publish::{PublishedReceipt, Publisher};
pub use record::{MintArgs, MintedRecord, RecordWriter};
pub use save::{save_prefix, SaveArgs, SaveReceipt};

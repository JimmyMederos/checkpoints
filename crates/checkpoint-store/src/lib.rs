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
//! private [`rand`] module: OS entropy via the workspace's `getrandom`
//! dependency exclusively through the injectable [`EntropySource`] seam,
//! failing closed as the typed `random/entropy-unavailable` refusal
//! (wave-1 hardening removed both the deterministic fallback and the
//! panicking staging-name shim; see DEPENDENCY_POLICY.md's getrandom
//! record).
//!
//! Status: Gate 2. The save prefix ends at record publication; heads and
//! journal are Gate 3 (rust-campaign/GATE2-INTERFACES.md).

#![forbid(unsafe_code)]

pub mod init;
pub mod lane_env;
pub mod manifest;
pub mod publish;
pub mod record;
pub mod save;
pub mod seam;

mod rand;

pub use init::{
    init_store, init_store_with_probe, iso_ms_utc, new_kdf_settings, InitAuthorityProbe,
    InitOutcome, InitializedStore,
};
pub use manifest::{write_manifest, LaneSpec, ManifestPublication};
pub use publish::{PublishedReceipt, Publisher};
pub use rand::{fill_random_from, random_bytes_from, EntropySource, GetrandomSource};
pub use record::{MintArgs, MintedRecord, RecordWriter};
pub use save::{save_prefix, SaveArgs, SaveReceipt};

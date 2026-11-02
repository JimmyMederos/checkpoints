//! checkpoint-store — the write-authority boundary.
//!
//! Everything that mints persisted entities lives here: immutable object
//! publication ([`publish`]), immutable record publication ([`record`]),
//! lane-manifest publication ([`manifest`]), disposable store initialization
//! ([`init`]), and the save prefix ([`save`]). Read-side crates
//! (`checkpoint-cas`, `checkpoint-history`) stay read-pure.
//!
//! Crash/pause seams ([`seam`]) use an env protocol so the existing
//! torture harness carries over. Randomness and staging names live in the
//! private `rand` module: OS entropy via the workspace's `getrandom`
//! dependency exclusively through the injectable [`EntropySource`] seam,
//! failing closed as the typed `random/entropy-unavailable` refusal
//! (there is neither a deterministic fallback nor a panicking staging-name
//! shim; see DEPENDENCY_POLICY.md's getrandom
//! record).
//!
//! The crate now owns the complete store-side mutation path: initialization,
//! publication, save/checkpoint, heads, journal, mutation verbs, and
//! undo/redo travel. Higher-level restore composition remains in its owning
//! crates.

#![forbid(unsafe_code)]

#[cfg(all(feature = "broker-prototype", target_os = "linux"))]
pub mod broker;
pub mod broker_pins;

mod gc;
pub mod heads;
pub mod init;
pub mod journal;
pub mod lane_env;
pub mod lock;
pub mod manifest;
pub mod publish;
pub mod record;
pub mod save;
pub mod seam;
mod time;
pub mod travel;
pub mod upgrade;

mod rand;

pub use gc::{garbage_collect, GcOutcome, GcRequest, GC_CRASH_POINTS};
pub use heads::{CreateOptions, HeadStore, MoveOptions, DEFAULT_HEAD_NAME};
pub use init::{
    init_store, init_store_legacy_loose, init_store_with_probe, iso_ms_utc, new_kdf_settings,
    InitAuthorityProbe, InitOutcome, InitializedStore,
};
pub use journal::{
    assert_reversible, describe_entry, human_age, CommandJournal, JOURNAL_FILE,
    JOURNAL_HEAL_CRASH_POINT,
};
pub use lock::{
    lock_wait, set_lock_wait, take_late_warnings, with_lock, with_lock_waiting, LockNotice,
    LockStamp, LockWaitGuard, StoreLock, DEFAULT_LOCK_WAIT, UNREADABLE_LOCK_GRACE_MS,
};
pub use manifest::{write_manifest, LaneSpec, ManifestPublication};
pub use publish::{PublishedReceipt, Publisher, RepairedObject};
pub use rand::{fill_random_from, random_bytes_from, EntropySource, GetrandomSource};
pub use record::{MintArgs, MintedRecord, RecordWriter};
pub use save::{
    checkpoint, checkpoint_if_changed, checkpoint_onto_existing_head, save_prefix, CheckpointArgs,
    CheckpointReceipt, SaveArgs, SaveReceipt,
};
pub mod verbs;
pub use travel::{
    apply_head_state, assert_targets_survive, plan_head_state, redo, undo, ApplyReceipt,
    RedoReceipt, Step, StepAction, UndoReceipt,
};
pub use upgrade::{upgrade_store, UpgradeOutcome, UpgradeRequest, UPGRADE_CRASH_POINTS};
pub use verbs::{
    delete_head, fork, load_head, overwrite_head, rescue_head_name, DeleteReceipt, ForkArgs,
    ForkReceipt, LoadArgs, LoadReceipt, OverwriteArgs, OverwriteReceipt, REWIND_CONFIRM_LIMIT,
    VERB_CRASH_POINTS,
};

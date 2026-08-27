//! checkpoint-restore — COMPATIBILITY FACADE.
//!
//! Since the round-8 structural correction, the ENTIRE Gate-4 materializer —
//! the one constructive effect engine, the scratch rehearsal half, and the
//! COMPLETE live destructive orchestration (`execute_restore`: consent,
//! rescue, durable intent, plan verification, effects) — lives in
//! `checkpoint-reconcile`, where `pub(crate)` actually seals it (Rust has
//! no friend crates; a cross-crate re-export leaks nothing because there is
//! no low-level door left to leak). This crate exists purely so every
//! existing import path keeps resolving; it owns NO logic and holds NO
//! authority of any kind.

#![forbid(unsafe_code)]

pub use checkpoint_reconcile::announce;
pub use checkpoint_reconcile::consequence_json;
pub use checkpoint_reconcile::describe;
pub use checkpoint_reconcile::execute;
// The RescueSink CONTRACT stays in reconcile; the store-backed impl
// (StoreRescue/witness_source) lives in checkpoint-verbs (round-8).
pub mod rescue {
    pub use checkpoint_reconcile::{RescueRef, RescueSink};
}
pub use checkpoint_reconcile::resolve;
pub use checkpoint_reconcile::write;
pub use checkpoint_reconcile::ExecuteArgs;

pub use checkpoint_reconcile::{execute_restore, is_inside_root, LiveTreeAuthority};

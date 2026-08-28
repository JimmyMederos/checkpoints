//! Composition verbs — the layer that lives ABOVE the store
//! (GATE4-INTERFACES pin 2; GATE4-WAVE3-PLAN.md §Crate layout).
//!
//! The store lock is not reentrant and `checkpoint-restore` already depends
//! on `checkpoint-store`, so neither of those crates can host a composition
//! that calls both. This crate owns that seam: every mutation goes through
//! the Wave-2 executor (`execute_restore`), every pointer move through the
//! store lock, and every plan through the shared reconciliation planner
//! (`checkpoint_reconcile::plan_reconcile`). No new tree-write mechanics are
//! introduced here.

pub mod consequence_wrap;
mod history_error;
pub mod load;
mod payload;
pub mod plan;
pub mod rescue_core;
mod restore_env;

/// StoreRescue + witness_source live HERE (they need checkpoint-store, which
/// the sealed reconcile crate must sit below).
pub use rescue_core::{witness_source, RescueRef, RescueSink, StoreRescue};
pub use restore_env::{
    restore_env, EnvApplyOutcome, EnvRestoreOutcome, EnvRestoreProvider, EnvRestoreRequest,
};
pub mod take;

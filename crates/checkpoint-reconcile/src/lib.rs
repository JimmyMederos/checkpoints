//! checkpoint-reconcile — one pure tree reconciliation planner shared by
//! diff, take, restore, prove, and future merge planning, plus the
//! scratch-only materializer that executes a plan under
//! `ScratchMaterializeAuthority`.
//!
//! Interface pin: `rust-campaign/INTERFACES.md` §"Reconciliation planner
//! and scratch materialization". No live-tree authority exists in Gate 1.
#![forbid(unsafe_code)]

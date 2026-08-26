//! checkpoint-reconcile — one pure tree reconciliation planner shared by
//! diff, take, restore, prove, and future merge planning, plus the
//! scratch-only materializer that executes a plan under
//! `ScratchMaterializeAuthority`.
//!
//! Interface pin: `rust-campaign/INTERFACES.md` §"Reconciliation planner
//! and scratch materialization". No live-tree authority exists in Gate 1.
//!
//! # Archaeology base
//!
//! The semantics are evidence-pinned from the frozen JavaScript engine
//! (`packages/checkpoint-engine/src/`, tree
//! `9005218a7c0f6a4964bfa07389c97477eaab1f42`):
//!
//! - [`plan::plan_reconcile`] ports the DECISION LOGIC of
//!   `planRestoreFiles` (`src/files-lane.mjs:706-955`) — the one planner
//!   `restore-files`, `load`, `take`, `diff` (tree form) and `prove` all
//!   share (`src/diff-verb.mjs:379-440`, `src/prove-verb.mjs:119-125`,
//!   `src/take-verb.mjs:104-112`, `src/load-verb.mjs:263`). The JS planner
//!   is impure (it walks and hashes the target tree); the Rust planner is
//!   PURE — the tree walk and hashing move to the caller, which hands the
//!   observations in as data ([`manifest::TreeObservation`]). Every
//!   semantic difference from the JS is classified in `PLAN-NOTES.md`.
//! - [`materialize::scratch_materialize`] is the scratch-only half of the
//!   shared materializer (GOVERNING-DIRECTION §"Shared reconciliation and
//!   materialization"). It executes through `checkpoint-fs` `RootedDir`
//!   durable writes only, re-hashes every blob against the plan's
//!   expectation before a byte lands, and returns per-entry outcome
//!   RECORDS — data the integrity lane maps onto prove's
//!   `matched | wrong-bytes | missing | cannot-tell` vocabulary. This
//!   crate never invents verdicts, never deletes, never follows a
//!   symlink, and never touches a live tree.
//!
//! # What is deliberately NOT here
//!
//! - No deletion of anything, anywhere. The plan can DESCRIBE a delete
//!   (restore semantics needs the plan to say it); the scratch
//!   materializer has no delete primitive and refuses a plan whose delete
//!   effect has a present target.
//! - Symlink creation and chmod DO execute in the scratch (through
//!   `checkpoint-fs` `create_symlink`/`chmod`, landed in commit ac2b5ef1),
//!   reported as [`materialize::EntryOutcome::Linked`] /
//!   `Chmodded` / `ChmodSkipped` — Gate-1 exit-audit correction 4
//!   (rust-campaign/GATE1.md): prove must rehearse the same effects real
//!   FILES recovery performs.
//! - No ignore-file parsing (`parseIgnore` is capture-side, Gate 2), no
//!   restore-intent records (Gate 4 live restore), no rescue (Gate 4).
#![forbid(unsafe_code)]

pub mod engine;
mod glob;
pub mod manifest;
pub mod materialize;
pub mod plan;
pub mod policy;
mod text;

pub use checkpoint_fs::SymlinkOutcome;
// The conductor-owned seal re-exported at the crate root (see engine docs).
pub use engine::__conductor_seal;
pub use engine::{
    apply_site_effect, engine_effect_applications, BlobSource, CoreOptions, EffectSite,
    EngineFailure, EngineOutcome, MaterializeEffect, Origin as EffectOrigin,
    DEFAULT_MAX_BLOB_BYTES, MODE_OBSERVABLE,
};
pub use manifest::{
    ManifestEntry, ObservedEntry, SpecialEntry, SpecialKind, TreeManifest, TreeObservation,
    MODE_MASK,
};
pub use materialize::{
    scratch_materialize, scratch_materialize_with_options, EntryOutcome, MaterializeOptions,
    MaterializeReport, ScratchMaterializeAuthority,
};
pub use plan::{
    plan_reconcile, Boundary, Conflict, Effect, ObservedKind, PlanSummary, ReconcilePlan,
    RootOverride,
};
pub use policy::ReconcilePolicy;

//! checkpoint-fs — rooted filesystem authority.
//!
//! Built against `rust-campaign/FS-THREAT-MODEL.md` (Gate 0d). Ordinary code
//! in this workspace is `#![forbid(unsafe_code)]`; any OS integration that
//! genuinely needs unsafe is isolated per the threat model's honesty rule
//! (§6 U1–U3). This crate contains no unsafe; the unsafe used INSIDE the
//! cap-std dependency is recorded in the dependency policy and SPIKE-REPORT.
//!
//! What this spike proves (see `SPIKE-REPORT.md` for the evidence):
//!
//! - [`RootedDir`]: one opened directory is the authority; all operations
//!   are component-by-component relative to opened handles (C2/R1), with
//!   no-follow on every component (C3), type checks on the handle (C4),
//!   path validation before any syscall (C5), absent-as-an-answer error
//!   normalization (C8), and atomic destination-local publication with
//!   file-fsync + rename + dir-fsync (C7/R5, mirroring
//!   `packages/checkpoint-engine/src/durable.mjs`).
//! - [`ByteBudget`]: role-specific streaming budgets (§8); reads stream and
//!   refuse oversized input from the handle's measured size before reading.
//! - The containment core exists twice behind [`backend::DirHandle`] —
//!   std-only via `/proc/self/fd` (Linux, zero new unsafe) and via cap-std —
//!   so the cap-std-vs-rustix decision (threat-model Q1) is evidence-based.
#![forbid(unsafe_code)]

pub mod backend;
pub mod budget;
pub mod error;
pub mod path;
pub mod rooted;

pub use backend::{DirEntryInfo, EntryKind, EntryMeta, HandleIdentity};
pub use budget::ByteBudget;
pub use path::{validate_rel_path, MAX_PATH_COMPONENTS};
pub use rooted::{PublishOptions, PublishOutcome, RootedDir, StreamOutcome};

/// The std-only `/proc/self/fd` backend — Linux, no unsafe, no libc.
#[cfg(target_os = "linux")]
pub type StdRootedDir = RootedDir<backend::std_impl::StdDir>;

/// The cap-std backend (under evaluation).
pub type CapRootedDir = RootedDir<backend::cap_impl::CapDir>;

//! checkpoint-recover — the independent recovery executable.
//!
//! Given a store root (possibly damaged), this tool answers from first
//! principles: what records/blobs/heads exist on disk, which are authentic
//! (ids, integrity hashes, and blob content addresses re-derived from
//! checkpoint-format primitives), what the heads and current-head point at,
//! what is reachable from those roots, and what a safe reconstruction of
//! the store contains. It writes NOTHING back to the source store.
//!
//! Independence is the point (`GOVERNING-DIRECTION.md`: "`checkpoint-recover`
//! remains independently executable and must not import the main engine
//! orchestration"): this crate depends on checkpoint-format (canonical
//! bytes, ids, hashes), checkpoint-fs (rooted containment reads and durable
//! writes), and sha2 — and NOT on checkpoint-cas, checkpoint-history,
//! checkpoint-integrity, or checkpoint-reconcile. The store semantics are
//! re-derived here from the frozen JavaScript (`packages/checkpoint-engine`
//! tree 9005218a): `cas.mjs`, `records.mjs`, `heads.mjs`, `journal.mjs`,
//! `reachability.mjs`, `store.mjs`. A disagreement between this crate's
//! derivation and the engine crates is a finding to report, not to paper
//! over; each deliberate divergence is documented at the module it lives in
//! and collected in the lane report.
//!
//! Modes:
//!
//! - **report** (default): read-only; a JSON document on stdout.
//! - **reconstruct** (`--dest <dir>`): additionally writes the recovered
//!   store into a NEW empty destination (freshly created or witnessed-empty,
//!   `recover/dest-not-empty` otherwise) through checkpoint-fs durable
//!   writes. The source is never written.
//!
//! Three-state honesty (`VALID-V1-STORE.md` §7): present / absent /
//! unreadable are distinct facts; a torn journal final line is tolerated and
//! reported while a torn interior is damage (`journal/torn-interior`);
//! unknown schema majors refuse. Exit codes: 0 intact (reconstruction
//! complete), 1 damaged (reconstruction partial), 3 cannot-tell, 2 usage
//! or destination refusal.
#![forbid(unsafe_code)]

pub mod journal;
pub mod reach;
pub mod reconstruct;
pub mod report;
pub mod scan;
pub mod verdict;

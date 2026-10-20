//! checkpoint-salvage — the store salvage/reconstruction executable.
//!
//! Named per the 2026-08-20 exit audit: this tool performs **store
//! salvage** (what exists, what is authentic, what a safe reconstruction
//! contains). It is NOT the recover.mjs parity tool — selected-checkpoint →
//! project FILES recovery is the separate `checkpoint-recover` binary
//! (audit item 1).
//!
//! Given a store root (possibly damaged), this tool answers from first
//! principles: what records/blobs/heads exist on disk, which are authentic
//! (ids, integrity hashes, and blob content addresses re-derived from
//! checkpoint-format primitives), what the heads and current-head point at,
//! what is reachable from those roots, and what a safe reconstruction of
//! the store contains. It writes NOTHING back to the source store.
//!
//! Independence, narrowed per audit item 7: this crate shares the low-level
//! primitives checkpoint-format (canonical bytes, ids, hashes — justified:
//! byte-exact identity is the one thing two implementations must NOT derive
//! differently) and checkpoint-fs (rooted containment — the containment law
//! is a mechanism, not an opinion), plus sha2. It does NOT depend on
//! checkpoint-cas, -history, -integrity, or -reconcile: store SEMANTICS
//! (record identity checks, reachability roots, journal law) are re-derived here from the frozen JavaScript (`packages/checkpoint-engine`
//! tree 9005218a): `cas.mjs`, `records.mjs`, `heads.mjs`, `journal.mjs`,
//! `reachability.mjs`, `store.mjs`. Cross-implementation drills against the
//! conformance corpus and the frozen JS oracle are retained as the evidence
//! this derivation holds. Full platform/fault independence (separate
//! platform backends, separate fault evidence) remains open until the
//! Windows/macOS containment legs land — claimed honestly, not assumed.
//! A disagreement between this crate's derivation and the engine crates is
//! a finding to report, not to paper over; each deliberate divergence is
//! documented at the module it lives in and collected in the lane report.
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
pub mod pack;
pub mod reach;
pub mod reconstruct;
pub mod report;
pub mod scan;
pub mod verdict;

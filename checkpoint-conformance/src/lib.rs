//! checkpoint-conformance — the executable conformance gate over the golden
//! store corpus.
//!
//! Provenance: the corpus (`fixtures/` + `expected/`) was minted by the
//! original JavaScript engine; how, and the answer conventions, are recorded
//! in `PROVENANCE.md`, and the comparison classifications in
//! `docs/STORE-FORMAT.md` §7–§9. This crate loads every fixture, brackets the
//! run in a fixture-hash check, and reproduces and compares every expected
//! answer. An answer nothing here reproduces fails the gate.
//!
//! ## Discipline
//!
//! - Read-only against the committed corpus. Nothing here writes under
//!   `fixtures/`, `expected/`, or `fixture-hashes.txt`.
//! - The fixture-hash manifest (`fixture-hashes.txt`) is verified before AND
//!   after the answer runs, so a code path that dirtied a fixture fails.
//! - A refusal IS an answer: a verb the engine refuses on a fixture is
//!   compared as `{thrown: {code, message, detail?}}`, matching on `code`
//!   (see [`compare`] for the raw-V8 vs engine-code rule, per
//!   STORE-FORMAT §7.2).

#![forbid(unsafe_code)]

pub mod answers;
pub mod compare;
pub mod expected;
pub mod g3norm;
pub mod hashgate;
pub mod inventory;
pub mod tempdir;

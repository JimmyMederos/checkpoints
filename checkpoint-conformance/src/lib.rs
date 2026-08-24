//! checkpoint-conformance — the executable conformance gate over the golden
//! store corpus (Lane C of the Rust rebuild).
//!
//! Provenance: the corpus (`fixtures/` + `expected/`) was minted by the frozen
//! JS engine (`packages/checkpoint-engine`, commit
//! `66f99a0caf12c893c25f5445eecf63865702c79d`, tree
//! `9005218a7c0f6a4964bfa07389c97477eaab1f42`) through
//! `gen/generate.mjs`; the answer conventions are recorded in
//! `PROVENANCE.md` and the comparison classifications in
//! `rust-campaign/VALID-V1-STORE.md` §7–§9. This crate is the Rust half of
//! `GOVERNING-DIRECTION.md` §"Executable conformance": it loads every fixture,
//! brackets every run in a fixture-hash check, reproduces every expected
//! answer the landed Rust crates can express, marks the rest `blocked` with
//! the dependency that unblocks them, and renders `CONFORMANCE.md`.
//!
//! ## Discipline
//!
//! - Read-only against the committed fixtures. Nothing here writes under
//!   `fixtures/`, `expected/`, or `fixture-hashes.txt`; the only file this
//!   crate writes is `CONFORMANCE.md`, from the test binary, and ONLY a
//!   green certification run publishes it — the committed file is the
//!   certification rendering; a green developer run leaves it untouched.
//! - The fixture-hash manifest (`fixture-hashes.txt`, regenerated ONLY by
//!   `node gen/fixture-hashes.mjs`) is verified before AND after the answer
//!   runs — a Rust or node code path that dirtied a fixture fails loudly.
//! - A refusal IS an answer: a verb the engine refuses on a fixture is
//!   compared as `{thrown: {code, message, detail?}}`, matching on `code`
//!   (see [`compare`] for the raw-V8 vs engine-code rule, per
//!   VALID-V1-STORE §7.2 D5 and §9 CL-3/CL-4).
//! - `blocked` never fails developer mode and never counts as green; the
//!   certification leg (`CKPT_CONFORMANCE=certify`, node recapture
//!   byte-compare) is a hard requirement in certification mode and is loudly
//!   `not-run` otherwise. An unavailable oracle is never green.

#![forbid(unsafe_code)]

pub mod answers;
pub mod compare;
pub mod expected;
pub mod g3norm;
pub mod hashgate;
pub mod inventory;
pub mod matrix;
pub mod tempdir;

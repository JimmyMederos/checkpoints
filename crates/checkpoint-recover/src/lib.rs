//! `checkpoint-recover` — the Rust parity port of the shipped standalone
//! `packages/checkpoint-engine/recover.mjs`: selected checkpoint → project
//! FILES recovery, importing nothing from the engine's store semantics beyond
//! the justified shared low-level crates (Gate 1 exit-audit correction 7:
//! `checkpoint-format` for identity bytes, `checkpoint-fs` for the
//! containment mechanism — these must not diverge).
//!
//! This is NOT `checkpoint-salvage`: salvage reconstructs an *authentic
//! store* from damaged input; this tool answers the user promise "get your
//! files back without this engine" — files, links, and modes into a project
//! directory, with the script's exact refusal and reporting contract
//! (exit 0/1/2, the 1-space-indent JSON receipt, ambiguous-reference refusal
//! naming candidates, per-entry failure isolation).
//!
//! Classified correction over the JS script (to be recorded in
//! `rust-campaign/RULINGS.md` compatibility notes): manifest entry paths are
//! contained under `--out` — the JS `path.join(out, entry.path)` lets `..`
//! segments escape the output root; this port refuses escaping paths typed
//! (C5), which is a contract-compatible correction, not a format change.

#![forbid(unsafe_code)]

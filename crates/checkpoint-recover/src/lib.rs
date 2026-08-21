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
//!
//! A second classified correction (Gate 1 fourth-audit P0;
//! **contract-compatible safety correction**, CL taxonomy — precedent CL-12,
//! the containment correction on manifest entry paths): store-side reads are
//! contained and bounded. The script reads the store with plain joins under
//! the operator-supplied `--store` and unbounded whole-file slurps (trust
//! posture "the store is mine"). This port acquires the store ONCE through
//! `checkpoint_fs::StdRootedDir::open` and carries that handle through
//! record discovery, record reads, manifest reads, and blob reads: every
//! intermediate and terminal component is no-follow and type-checked (a
//! symlink anywhere in `records/`, a shard, a record file, `objects/`, an
//! object shard, a manifest, or a blob fails typed, never followed), record
//! ids and blob hashes are validated as 64-lowercase-hex BEFORE any path is
//! constructed (a malformed address is a typed refusal, never a traversal
//! attempt), and records, manifests, and content blobs read under the
//! calibrated F-6 role budgets (`record`, `files-manifest`,
//! `files-content` — operator-raisable per named role via
//! `CHECKPOINT_RS_BUDGET_OVERRIDES` or `--budget role=bytes`, never
//! lowered, never disabled). Honest stores read byte-identically; the
//! node-gated parity harness proves it.
//!
//! # Layout
//!
//! - [`cli`] — the Map-based argument parser (value-less flags = `"true"`,
//!   unknown/extra args tolerated exactly as the script tolerates them),
//!   `path.resolve` semantics, and the [`cli::run`] entry point (exit codes
//!   0/1/2).
//! - [`store`] — record discovery (`--list` walk), ref resolution (exact,
//!   else unique prefix, else refusal), and content-addressed blob reads
//!   (`BLOB CORRUPT: <hash> hashes to <actual>`).
//! - [`recover`] — the recovery loop: manifest decode, per-entry file/link
//!   handling with per-entry failure isolation, size/mode discipline, and
//!   the classified containment correction.
//! - [`receipt`] — the `JSON.stringify(receipt, null, 1)` byte-exact
//!   renderer (one-space indent, fixed key order, `bad` sliced to 10).
//!
//! # Divergence classifications (campaign taxonomy)
//!
//! Every place this port can observably differ from `recover.mjs` carries a
//! classification comment at the code site:
//!
//! - **Contract-compatible correction** — the `..` containment refusal
//!   above; the store-side containment + bounded-read correction (rooted
//!   no-follow reads from a once-acquired handle, content-address shape
//!   validation before path construction, calibrated role budgets with an
//!   operator raise path); and the restricted-value-model parser
//!   (`checkpoint-format`) refusing what `JSON.parse` would accept on
//!   non-format-locked input (floats, lone surrogates, invalid UTF-8, depth
//!   > 1024).
//! - **Format-locked** — behaviors unreachable on engine-minted stores
//!   (non-string `path`/`hash`/`manifest_hash`, non-integer `mode`, …) get
//!   typed refusals; the JS would throw a raw `TypeError`. Same exit path
//!   (1, no receipt), different stderr spelling.
//! - **Non-contractual implementation detail** — `String(ts).localeCompare`
//!   ordering approximated by code-unit order (identical for the ISO-8601
//!   timestamps the engine mints), Node `uv_strerror` message bodies for
//!   exotic errnos (the common Linux table is byte-exact).

#![forbid(unsafe_code)]

pub mod cli;
pub mod receipt;
pub mod recover;
pub mod store;

use std::fmt;

/// The one error type of this crate: a message-addressed failure, mirroring
/// the script's `throw new Error(<message>)` — the contract is the message
/// text and the exit code, not a code vocabulary. Store/refusal-shaped
/// failures from the shared crates are flattened to their display text at
/// the boundary (see the classification comments at each site).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoverError {
    pub message: String,
}

impl RecoverError {
    pub fn new(message: impl Into<String>) -> Self {
        RecoverError {
            message: message.into(),
        }
    }
}

impl fmt::Display for RecoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RecoverError {}

impl From<String> for RecoverError {
    fn from(message: String) -> Self {
        RecoverError::new(message)
    }
}

impl From<&str> for RecoverError {
    fn from(message: &str) -> Self {
        RecoverError::new(message)
    }
}

/// `id.slice(0, 12)` — the script's short-id spelling. Ids are sha256 hex
/// (ASCII) on every minted record; `str::get` keeps a hand-crafted non-ASCII
/// id from panicking where JS would slice UTF-16 code units (non-contractual
/// edge, format-locked away in practice).
pub fn slice12(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

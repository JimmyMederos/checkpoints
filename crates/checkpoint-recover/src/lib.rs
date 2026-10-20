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
//! `checkpoint_fs::PlatformRootedDir::open` and carries that handle through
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
//! lowered, never disabled), and record discovery is itself bounded TWICE
//! (Gate 1 sixth-audit BLOCKER 2): each directory enumeration is
//! INCREMENTAL, stopping at the calibrated `dir-entries` entry-count limit
//! without materializing the rest of the listing (the memory bound is
//! real), and ONE operation-wide tracker bounds the whole walk —
//! directories visited, entries examined, accepted records, cumulative
//! retained record bytes — under the calibrated `walk-dirs` /
//! `walk-entries` / `walk-records` / `walk-record-bytes` roles, so a
//! hostile store cannot defeat a per-directory bound by sharding (same
//! override path, same raise-only discipline; an armed walk-role override
//! is recorded on the receipt, conditionally, CL-17 pattern). Honest stores
//! read byte-identically; the node-gated parity harness proves it.
//!
//! A third classified correction (Gate 1 fifth-audit P1; **CL-17**,
//! contract-compatible safety correction): manifest modes are stripped of
//! the setuid and setgid bits by default. The script applies `entry.mode`
//! verbatim under its trust posture; a recovered tree must not hand the
//! operator privileged executables minted by a store they did not write.
//! The sticky bit survives (it is not privilege escalation), the separately
//! armed `--allow-privileged-modes` flag restores the script's verbatim
//! application, and the receipt records both the strip count and the armed
//! flag — conditionally, so honest-run receipts stay byte-identical to the
//! script's rendering.
//!
//! A fourth (Gate 1 fifth-audit P0; **CL-18**, contract-compatible safety
//! correction): the `--out` authority is acquired continuously, not by
//! name. The script's `mkdir -p` + per-entry `path.join` writes resolve the
//! output path fresh at every syscall, so a symlink AT the final component
//! is followed, and replacing the out NAME mid-run redirects every later
//! write wherever the name then points. This port binds the final component
//! of `out` ONCE by no-follow, identity-witnessed open — the salvage
//! `ReconstructAuthority::acquire` pattern minus the emptiness witness
//! (recovery writes into existing directories) — creating missing
//! intermediates handle-relative (`mkdir -p` parity) and refusing a symlink
//! at ANY component on the way down, the final one included, typed. After
//! acquisition the name can be swapped, parked, or replaced without
//! redirecting a single write.
//!
//! A fifth (Gate 1 fifth-audit P1; **CL-19**, contract-compatible safety
//! correction): the source/output relationship is validated by acquired
//! handle identity (dev+inode), not path strings. An `out` that IS the
//! store or sits BENEATH it lets a recovery overwrite the very records and
//! blobs it reads; both are typed refusals raised BEFORE anything is
//! created (recover/out-is-store, recover/out-inside-store). The CLI adds
//! the cheap string-level refusal as usage class (exit 2); the
//! identity check inside `recover` (exit 1) is the authoritative layer and
//! sees through aliases and mid-run swaps the strings cannot. The normal
//! case — the store BENEATH `out`, recovering into the project root above
//! `.checkpoints` — is NOT refused: the store's identity is registered
//! FORBIDDEN on the output handle (Gate 1 sixth-audit BLOCKER 1:
//! enforcement moved from a name-derived cached prefix to
//! `RootedDir::forbid_identity`), and every effect's own component walk
//! re-witnesses each opened directory and refuses typed
//! (fs/forbidden-identity) the moment it ENTERS the store's inode — under
//! ANY name, so renaming the store beneath `out` mid-recovery cannot slip
//! the guard. The refusal keeps per-entry counted-failure discipline
//! (receipt `bad`, exit 1). Modes ride the same discipline: a
//! mode-carrying file entry is written by
//! `RootedDir::durable_write_with_mode`, which fchmod's the STAGING inode
//! BEFORE the publish rename (sixth-audit follow-up A-F1), so no
//! post-rename chmod window exists for a hardlink swap onto the published
//! name to land a chmod on a store blob's inode. The CLI's early usage refusal compares
//! canonicalized spellings (boundary-review F1) so aliased spellings cannot
//! slip THAT layer either; the identity layers remain authoritative. For
//! every spelling of the same two directories exactly one outcome holds:
//! out-is-store refused, out-inside-store refused, store-beneath-out with
//! the subtree protected by inode, or disjoint.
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
//!   operator raise path); the setuid/setgid strip with its armed override
//!   (CL-17); the continuously-acquired `--out` authority (CL-18); the
//!   identity-validated source/output relationship with store-subtree
//!   protection (CL-19); and the restricted-value-model parser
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
mod pack;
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

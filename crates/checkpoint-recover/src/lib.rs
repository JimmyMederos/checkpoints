//! `checkpoint-recover` — engine-independent recovery: selected checkpoint →
//! project FILES recovery, importing nothing from the engine's store
//! semantics beyond the shared low-level crates (`checkpoint-format` for
//! identity bytes, `checkpoint-fs` for the
//! containment mechanism — these must not diverge).
//!
//! It answers the user promise "get your files back without this engine":
//! files, links, and modes into a project
//! directory, with a fixed refusal and reporting contract
//! (exit 0/1/2, the 1-space-indent JSON receipt, ambiguous-reference refusal
//! naming candidates, per-entry failure isolation).
//!
//! The tool began as a port of a standalone JavaScript recovery script and
//! keeps that script's argument and receipt contract ([`cli`], [`receipt`]),
//! so receipts are byte-identical on honest stores. Beyond that contract it
//! adds the following safety properties. Fresh-output recovery
//! retains the receipt shape; existing output paths now refuse explicitly.
//!
//! # Safety properties
//!
//! 1. **Entry paths are contained under `--out`.** A manifest entry path
//!    with `..` segments is refused typed (C5) rather than written outside
//!    the output root.
//! 2. **Store-side reads are contained and bounded.** The store is acquired
//!    ONCE through `checkpoint_fs::PlatformRootedDir::open` and that handle
//!    is carried through record discovery, record reads, manifest reads, and
//!    blob reads: every intermediate and terminal component is no-follow and
//!    type-checked (a symlink anywhere in `records/`, a shard, a record
//!    file, `objects/`, an object shard, a manifest, or a blob fails typed,
//!    never followed), record ids and blob hashes are validated as
//!    64-lowercase-hex BEFORE any path is constructed (a malformed address
//!    is a typed refusal, never a traversal attempt), and records,
//!    manifests, and content blobs read under the calibrated role budgets
//!    (`record`, `files-manifest`, `files-content` — operator-raisable per
//!    named role via `CHECKPOINT_RS_BUDGET_OVERRIDES` or
//!    `--budget role=bytes`, never lowered, never disabled). Record
//!    discovery is itself bounded twice: each directory enumeration is
//!    INCREMENTAL, stopping at the calibrated `dir-entries` entry-count
//!    limit without materializing the rest of the listing, and ONE
//!    operation-wide tracker bounds the whole walk — directories visited,
//!    entries examined, accepted records, cumulative retained record bytes —
//!    under the calibrated `walk-dirs` / `walk-entries` / `walk-records` /
//!    `walk-record-bytes` roles, so a hostile store cannot defeat a
//!    per-directory bound by sharding (same override path, same raise-only
//!    discipline; an armed walk-role override is recorded on the receipt,
//!    conditionally). Full 64-hex `--ref` ids read
//!    `records/<id[..2]>/<id>.json` directly without scanning other records,
//!    falling back to other directories one level under `records/` and
//!    top-level `records/<id>.json` only after a miss, a damaged direct copy,
//!    or a plain non-directory at `records/<id[..2]>`, so a valid copy in any
//!    scanned location stays recoverable with a warning. Every record chosen
//!    by full or prefix `--ref`, or listed as healthy by `--list`, passes
//!    `assert_supported_schema`, `verify_record` (both `id` and `integrity`),
//!    and filename binding (`record/misfiled`). Prefix `--ref` scans candidate
//!    names across every real directory one level under `records/` plus
//!    top-level `<64-hex>.json` files (without reading unrelated records),
//!    refuses if any top-level directory cannot be read, is a symlink, or has
//!    a non-UTF-8 name, skips plain non-record entries and malformed `.json`
//!    names via the capped `skipped:` collector without failing, and refuses
//!    ambiguous prefixes; `--list` scans the same one-level directories and
//!    top-level `<64-hex>.json` files and isolates unreadable or damaged
//!    records so healthy checkpoints stay reachable.
//! 3. **setuid/setgid bits are stripped by default.** A recovered tree must
//!    not hand the operator privileged executables minted by a store they
//!    did not write. The sticky bit survives (it is not privilege
//!    escalation), the separately armed `--allow-privileged-modes` flag
//!    applies manifest modes verbatim, and the receipt records both the
//!    strip count and the armed flag — conditionally, so honest-run
//!    receipts keep the plain key set.
//! 4. **The `--out` authority is acquired continuously, not by name.** A
//!    plain `mkdir -p` + per-entry `path.join` would resolve the output path
//!    fresh at every syscall, following a symlink AT the final component
//!    and letting a replaced out NAME redirect every later write. Instead
//!    the final component is created exclusively and bound ONCE by a
//!    no-follow, identity-witnessed open. Existing outputs (including empty
//!    directories and symlinks) refuse with recover/out-exists, exit 1, and
//!    no receipt. Every parent is walked no-follow from the filesystem root;
//!    symlinked parents refuse, and missing parents are created handle-relative.
//!    Empty
//!    manifests also reserve a fresh output; verify-only creates nothing.
//!    Every file uses atomic no-replace publication, preserving occupied
//!    names even if a concurrent writer or duplicate manifest entry claims
//!    them after acquisition. Leaf collisions are counted per-entry. Failed
//!    recovery outputs are retained; the operator chooses a new path to retry.
//! 5. **The source/output relationship is validated by acquired handle
//!    identity (dev+inode), not path strings.** An output that IS the store
//!    or sits BENEATH it refuses before writes (recover/out-is-store,
//!    recover/out-inside-store). The CLI adds an early usage refusal, exit 2;
//!    the acquired identity check in recover is authoritative, exit 1.
//!    Existing roots above a store refuse under the fresh-output rule.
//!    The store identity is also registered FORBIDDEN on the output handle:
//!    every effect's own component walk re-witnesses each opened directory
//!    and refuses typed (fs/forbidden-identity) the moment it ENTERS the
//!    store's inode — under ANY name, so renaming the store beneath `out`
//!    mid-recovery cannot slip the guard. The refusal keeps per-entry
//!    counted-failure discipline (receipt `bad`, exit 1). Modes ride the
//!    same discipline: a mode-carrying file entry is written by
//!    `RootedDir::durable_write_noreplace`, which fchmod's the STAGING inode
//!    BEFORE the publish rename, so no post-rename chmod window exists for a
//!    hardlink swap onto the published name to land a chmod on a store
//!    blob's inode. The CLI's early usage refusal compares canonicalized
//!    spellings so aliased spellings cannot slip THAT layer either; the
//!    identity layers remain authoritative. For every spelling of the same
//!    two directories, the identity layers remain authoritative even if a
//!    source-store rename places it beneath the new output mid-recovery.
//!
//! # Layout
//!
//! - [`cli`] — the Map-based argument parser (value-less flags = `"true"`,
//!   unknown/extra args tolerated), `path.resolve` semantics, and the
//!   [`cli::run`] entry point (exit codes 0/1/2).
//! - [`store`] — resilient record discovery (`--list` walk), direct/prefix
//!   ref resolution with record verification (schema major, hashes, filename
//!   binding, wrong-shard warnings), and content-addressed blob reads
//!   (`BLOB CORRUPT: <hash> hashes to <actual>`).
//! - [`recover`] — the recovery loop: manifest decode, per-entry file/link
//!   handling with per-entry failure isolation, size/mode discipline, and
//!   the containment rules.
//! - [`receipt`] — the `JSON.stringify(receipt, null, 1)` byte-exact
//!   renderer (one-space indent, fixed key order, `bad` sliced to 10).
//!
//! # Where the behavior is not the script's
//!
//! - **Safety corrections** — the properties above, and the
//!   restricted-value-model parser (`checkpoint-format`) refusing what
//!   `JSON.parse` would accept on non-format-locked input (floats, lone
//!   surrogates, invalid UTF-8, depth > 1024).
//! - **Format-locked** — behaviors unreachable on engine-minted stores
//!   (non-string `path`/`hash`/`manifest_hash`, non-integer `mode`, …) get
//!   typed refusals; the original would throw a raw `TypeError`. Same exit
//!   path (1, no receipt), different stderr spelling.
//! - **Non-contractual implementation detail** — `String(ts).localeCompare`
//!   ordering approximated by code-unit order (identical for the ISO-8601
//!   timestamps the engine mints), Node `uv_strerror` message bodies for
//!   exotic errnos (the common Linux table is byte-exact).

#![forbid(unsafe_code)]

pub mod cli;
mod list;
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
    /// Non-fatal resolution warnings gathered before the failure (for example,
    /// which wrong-shard record copy was chosen before a later manifest or
    /// output error), so callers can still print them before reporting the
    /// failure.
    pub warnings: Vec<String>,
    /// Something is larger than a budget allows, which says nothing against it.
    pub(crate) over_budget: bool,
}

impl RecoverError {
    pub fn new(message: impl Into<String>) -> Self {
        RecoverError {
            message: message.into(),
            warnings: Vec::new(),
            over_budget: false,
        }
    }

    pub(crate) fn over_budget(message: impl Into<String>) -> Self {
        RecoverError {
            over_budget: true,
            ..RecoverError::new(message)
        }
    }

    pub fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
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

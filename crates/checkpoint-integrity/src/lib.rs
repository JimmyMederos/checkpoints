//! checkpoint-integrity — the trust verbs: three-state `verify` and the
//! `prove` rehearsal, which restores one checkpoint into a witnessed-empty
//! scratch through the real materializer (`checkpoint-reconcile`'s
//! planner + scratch materializer) and re-reads every byte off the disk.
//! Read-only: nothing in this crate writes to a store, moves an object, or
//! quarantines — `verify` hashes objects itself for exactly that
//! reason. (`prove` WRITES the scratch
//! directory the operator named or the temporary one it minted, never the
//! store.)
//!
//! The ENV surface is `src/envelope/mod.rs` (open and the wire-compatible seal
//! path); `receipts.rs` reads the sweep's receipts
//! (`explain_missing_object` / `why_it_is_gone`).
//! ENV crypto primitives are carried by the established crates admitted
//! under `docs/DEPENDENCY_POLICY.md`; the earlier hand-rolled
//! implementations survive only as test-only cross-check vectors
//! inside the private `crypto::legacy` module.
//!
//! ## The three-answers law
//!
//! Every object lands in `intact` | `damaged` | `cannot-tell`, plus the
//! non-damage fourth state `retired` (the sweep's own receipts account for
//! the absence — retention working, never reported as damage and never
//! degrading the store verdict). Uncertainty NEVER collapses into damaged
//! or intact; ENOENT (absent — an answer) and any other I/O error
//! (cannot-tell) are different facts everywhere. The cannot-tell OS code
//! set is pinned: EPERM EACCES EBUSY EMFILE ENFILE EAGAIN EIO ETIMEDOUT
//! EISDIR UNKNOWN ([`CANNOT_TELL_CODES`]).
//!
//! ## Classification notes
//!
//! - **A key that cannot open an entry is cannot-tell, never damage.**
//!   When every `openAll` failure row carries a code in
//!   {`env/key-missing`, `env/unknown-key`, `env/unknown-key-version`}, verify
//!   of a sealed store WITHOUT the key reports cannot-tell. Regression-pinned
//!   in `tests/verify/evidence.rs` (`keyless_sealed_values_are_cannot_tell_not_damaged`).
//! - **Raw JSON parser text is non-contractual** (STORE-FORMAT §7.2). A torn
//!   record reads `json/malformed:...`; verdicts, codes and counts are
//!   stable, message text is not compared by the corpus.
//! - **OS-error message wording** (`"EACCES: permission denied, open
//!   '…'"`) is not reproduced; the errno SPELLING (which drives
//!   classification) is exact via `checkpoint_format::os_code`.
//! - **Symlinked store objects**: reads go through `checkpoint_fs::RootedDir`,
//!   which never follows a terminal symlink: a symlinked object refuses
//!   `fs/type-mismatch` and classifies `damaged` rather than answering
//!   `intact` over out-of-store bytes (FS-THREAT-MODEL C3; reachable only on
//!   a hostile store).
//! - **A directory at an object path**: the read fails EISDIR →
//!   cannot-tell. `RootedDir` refuses `fs/type-mismatch` instead; this crate
//!   maps that one case onto the EISDIR cannot-tell verdict so the
//!   classification survives the handle-based reads.
//! - **The verdict classifier consults `detail.code`**: a typed wrapper
//!   carrying the errno (`cas/object-unreadable`) is classified on
//!   that errno, so an EACCES/EISDIR inside the wrapper is cannot-tell. A
//!   self-chosen budget or depth refusal (`fs/budget-exceeded`,
//!   `cas/object-too-large`, `json/too-deep`) is likewise cannot-tell —
//!   honesty about OUR limit on read, never a corruption verdict, and never
//!   a reason a store will not open (FS-THREAT-MODEL §8 B2/B3).
//! - **Receipt files obey the journal's tear law**: only a torn FINAL line
//!   (the crash artifact) is tolerated; a torn INTERIOR line refuses
//!   `receipts/torn-interior`, which verify reads as `receipts-unreadable` —
//!   a rewritten receipt file is not the sweep's word.
//! - **`receipts-unreadable` classifies CANNOT-TELL** — an I/O condition is
//!   not a corruption verdict (the three-state honesty rule).
//! - **Orphan byte accounting** uses lstat; a hostile symlink inside
//!   `objects/` can shift `orphans.bytes` (a report column, never a verdict
//!   input).
//! - **`env/authentication-failed` `detail.cause`** carries the GCM failure
//!   wording of the crypto crate; the code, entry, scope, key id/version are
//!   exact.
//! - `retired` is counted and announced but is skipped by `worst()` — a
//!   store whose only finding is retention doing its job reports `intact`.
//!
//! `prove` runs the rehearsal through the shared scratch materializer
//! (`checkpoint-reconcile`) — see `prove.rs` for the notes (link and chmod
//! effects, the read-only nucleus's `quarantined: null`, the read-back errno
//! mappings).

#![forbid(unsafe_code)]

pub mod b64;
pub mod crypto;
pub mod envelope;
mod jsval;
pub mod prove;
pub mod receipts;
pub mod verify;

pub use envelope::{key_from_passphrase, KeyProvider, StaticKeyProvider};
pub use prove::{prove_checkpoint, render_prove, NOT_PROVED, PROVED, PROVE_CANNOT_TELL};
pub use verify::{render_verify, verify_store, CANNOT_TELL_CODES, VERIFY_SCHEMA_VERSION};

//! checkpoint-integrity — the trust verbs: three-state `verify` and the
//! `prove` rehearsal, which restores one checkpoint into a witnessed-empty
//! scratch through the real Gate-1 machinery (`checkpoint-reconcile`'s
//! planner + scratch materializer) and re-reads every byte off the disk.
//! Read-only: nothing in this crate writes to a store, moves an object, or
//! quarantines — the JS `verifyStore` hashes objects itself for exactly that
//! reason, and this port keeps the property. (`prove` WRITES the scratch
//! directory the operator named or the temporary one it minted, never the
//! store.)
//!
//! Provenance: ported from the frozen `packages/checkpoint-engine` (tree
//! `9005218a7c0f6a4964bfa07389c97477eaab1f42`): `src/verify-verb.mjs`,
//! `src/envelope.mjs` (the full surface since Gate 2/R-4: open AND the
//! wire-compatible seal path), and the `explainMissingObject` /
//! `whyItIsGone` receipt reader out of `src/sweep.mjs`. Campaign authority:
//! `rust-campaign/GOVERNING-DIRECTION.md`, verdict vocabulary pinned by
//! `rust-campaign/INTERFACES.md` §"Verify / prove verdict vocabulary".
//! ENV crypto primitives are carried by the established crates admitted
//! under `rust-campaign/DEPENDENCY_POLICY.md` (ruling R-4): the Gate-1
//! hand-rolled implementations retired to test-only cross-check vectors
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
//! ## Compatibility notes (classified per GOVERNING-DIRECTION §"Defect
//! corrections" / §"Non-contractual JavaScript quirks")
//!
//! - **CL-1 (DOCTRINE-2026-08-20 item 1; VALID-V1-STORE §7.1/§9) — an
//!   intentional correction, not parity.** The frozen JS checks the DEAD
//!   codes `env/unknown-key[-version]` when deciding "sealed with a key this
//!   run was not given"; the envelope actually throws `env/key-missing`, so
//!   JS verify of a sealed store WITHOUT the key reports DAMAGED. Doctrine:
//!   a key that cannot open an entry is cannot-tell, never damage. This port
//!   treats failures whose every `openAll` failure row carries a code in
//!   {`env/key-missing`, `env/unknown-key`, `env/unknown-key-version`} as
//!   cannot-tell. The detail sentence keeps the JS dead branch's own
//!   wording. Regression-pinned in `tests/verify.rs`.
//! - **Raw V8 parser text is non-contractual** (VALID-V1-STORE §7.2 D5 /
//!   §9 CL-3,CL-4). A torn record reads `json/malformed: ...` here where JS
//!   carries the bare `SyntaxError` wording; verdicts, codes and counts are
//!   identical, message text is not compared by the corpus.
//! - **Node OS-error message wording** (`"EACCES: permission denied, open
//!   '…'"`) is not reproduced; the errno SPELLING (which drives
//!   classification) is exact via `checkpoint_format::os_code`.
//! - **Symlinked store objects**: the frozen JS follows a symlink at an
//!   object path and hashes the TARGET (possibly outside the store). This
//!   port goes through `checkpoint_fs::RootedDir`, which never follows a
//!   terminal symlink: a symlinked object refuses `fs/type-mismatch` and
//!   classifies `damaged` where the JS might answer `intact` over
//!   out-of-store bytes. Hardening per FS-THREAT-MODEL C3; reachable only
//!   on a hostile store.
//! - **A directory at an object path**: JS `open()+read()` fails EISDIR →
//!   cannot-tell. `RootedDir` refuses `fs/type-mismatch` instead; this port
//!   maps that one case onto the EISDIR cannot-tell verdict so the
//!   classification survives the handle-based swap.
//! - **The verdict classifier consults `detail.code`** (the R-7 fold,
//!   extended to verify): a typed wrapper carrying the errno the JS
//!   classifier would have seen (`cas/object-unreadable`) is classified on
//!   that errno, so an EACCES/EISDIR inside the wrapper is cannot-tell. A
//!   self-chosen budget or depth refusal (`fs/budget-exceeded`,
//!   `cas/object-too-large`, `json/too-deep`) is likewise cannot-tell —
//!   honesty about OUR limit on read, never a corruption verdict, and never
//!   a reason a store will not open (FS-THREAT-MODEL §8 B2/B3).
//! - **Receipt files obey the journal's tear law** (CL-2/V8, resolving
//!   ambiguity #54): the frozen JS `readRows` skipped an unparseable line
//!   ANYWHERE in the file. This port tolerates only a torn FINAL line (the
//!   crash artifact); a torn INTERIOR line refuses `receipts/torn-interior`,
//!   which verify reads as `receipts-unreadable` — a rewritten receipt file
//!   is not the sweep's word.
//! - **R-6, OWNER-RULED 2026-08-20** (rust-campaign/RULINGS.md §"R-6
//!   resolved on evidence"): `receipts-unreadable` classifies CANNOT-TELL —
//!   an I/O condition is not a corruption verdict. The frozen JS is
//!   internally split here (verify-verb.mjs:212 maps it to damaged where
//!   sweep.mjs:257's wording says cannot-tell); the owner ruled that the
//!   three-state honesty doctrine governs over JS parity, so this port takes
//!   the sweep.mjs reading and the JS's verify-side mapping is NOT ported.
//! - **Orphan byte accounting** uses lstat where the JS `stat` follows
//!   symlinks; a hostile symlink inside `objects/` can shift `orphans.bytes`
//!   (a report column, never a verdict input).
//! - **`env/authentication-failed` `detail.cause`** carries the Rust
//!   GCM failure wording where JS carries Node's crypto error text; the
//!   code, entry, scope, key id/version are exact.
//! - `retired` is counted and announced but is skipped by `worst()` — a
//!   store whose only finding is retention doing its job reports `intact`,
//!   exactly as the JS.
//!
//! `prove` runs the rehearsal through the shared scratch materializer
//! (`checkpoint-reconcile`, Gate 1) — see `prove.rs` for the classified
//! divergences (unsupported link/chmod effects in Gate 1, the read-only
//! nucleus's `quarantined: null`, the read-back errno mappings).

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

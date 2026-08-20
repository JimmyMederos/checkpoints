//! checkpoint-integrity — the trust verbs: three-state `verify` (and, once
//! the shared scratch materializer lands in `checkpoint-reconcile`, `prove`).
//! Read-only: nothing in this crate writes to a store, moves an object, or
//! quarantines — the JS `verifyStore` hashes objects itself for exactly that
//! reason, and this port keeps the property.
//!
//! Provenance: ported from the frozen `packages/checkpoint-engine` (tree
//! `9005218a7c0f6a4964bfa07389c97477eaab1f42`): `src/verify-verb.mjs`,
//! `src/envelope.mjs` (open half), and the `explainMissingObject` /
//! `whyItIsGone` receipt reader out of `src/sweep.mjs`. Campaign authority:
//! `rust-campaign/GOVERNING-DIRECTION.md`, verdict vocabulary pinned by
//! `rust-campaign/INTERFACES.md` §"Verify / prove verdict vocabulary".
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
//! `prove` is DEFERRED: per the governing direction it must exercise the
//! real shared scratch materializer (`checkpoint-reconcile`, Gate 1), which
//! is being built by another lane. No toy stand-in is shipped here.

#![forbid(unsafe_code)]

pub mod b64;
pub mod crypto;
pub mod envelope;
mod jsval;
pub mod receipts;
pub mod verify;

pub use envelope::{key_from_passphrase, KeyProvider, StaticKeyProvider};
pub use verify::{render_verify, verify_store, CANNOT_TELL_CODES, VERIFY_SCHEMA_VERSION};

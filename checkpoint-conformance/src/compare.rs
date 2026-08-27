//! The comparator: structural JSON equality with the corpus's normalization
//! and classification rules applied.
//!
//! Rules (each cites its basis):
//!
//! - **Object key order is never compared.** Expected docs are canonical
//!   (UTF-16-sorted keys); Rust-built answers are insertion-ordered. Both are
//!   the same JSON value. (Canonical substrate is format-locked, but it
//!   governs BYTES, not the in-memory comparison.)
//! - **`$STORE` token substitution.** Where a Rust-produced value could embed
//!   the fixture's absolute path (error details, verdict paths), the path is
//!   replaced by the `$STORE` token before comparison — exactly the
//!   generator's normalization (PROVENANCE.md §"Answer conventions").
//! - **Refusals (`{thrown}`)**: match on `code`. An engine-issued
//!   `area/subcode` code compares BYTE-EXACT, with `detail` compared
//!   structurally (VALID-V1-STORE §8.4: "codes are the contract"). A raw V8
//!   code (`SyntaxError`/`TypeError` — no slash) is a non-contractual detail
//!   (§7.2 D5, §9 CL-3/CL-4; `GOVERNING-DIRECTION.md` §"Non-contractual
//!   JavaScript quirks" names V8 parser error text): the classified Rust
//!   `json/*` code is ACCEPTED and both codes are recorded in the row
//!   evidence. Messages are human prose and are not compared in either case.
//! - **`records` rows**: `{id, error}` rows compare `id` exactly and the
//!   error per the refusal rule; full-record rows compare structurally.
//! - **Head list order is never asserted** (§9 CL-9: view-only, never
//!   persisted): `heads.list` and `list_heads.heads` compare as maps keyed
//!   by `name`; `current`/`against` compare exactly.
//! - **`{skipped}` expected answers** carry no engine answer; the
//!   reproducers mark those keys blocked, so a skipped expected value never
//!   reaches the comparator.

/// One row's verdict.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Reproduced and matching (evidence says under which rule).
    Green(String),
    /// Not reproducible in pure Rust; the dependency that unblocks it.
    Blocked {
        dependency: String,
        evidence: String,
    },
    /// Reproduced and NOT matching (evidence is the first mismatch).
    Failed(String),
    /// An oracle leg that did not run in this mode (never green, never
    /// silent).
    NotRun(String),
}

impl Verdict {
    /// The table cell word.
    pub fn word(&self) -> &'static str {
        match self {
            Verdict::Green(_) => "green",
            Verdict::Blocked { .. } => "blocked",
            Verdict::Failed(_) => "failed",
            Verdict::NotRun(_) => "not-run",
        }
    }

    /// The evidence column text.
    pub fn evidence(&self) -> &str {
        match self {
            Verdict::Green(evidence) => evidence,
            Verdict::Blocked { evidence, .. } => evidence,
            Verdict::Failed(evidence) => evidence,
            Verdict::NotRun(evidence) => evidence,
        }
    }
}

/// Replace the fixture's absolute path with the `$STORE` token anywhere it
/// was embedded in a produced value (the generator's `makeNormalizer`,
/// applied to the Rust side so both sides compare as tokens).
mod dispatch;
mod records;
mod special;
mod structural;

pub use dispatch::compare_answer;
pub use structural::first_mismatch;

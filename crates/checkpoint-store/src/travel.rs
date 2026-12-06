//! Travel — `undo`/`redo` and the inverse-snapshot machinery: [`undo`],
//! [`redo`], [`apply_head_state`],
//! [`plan_head_state`], [`assert_targets_survive`]
//! and the snapshot shape (reused from
//! the shared helper `crate::verbs::head_state` — one
//! implementation, never two).
//!
//! # Snapshots over operations
//!
//! Every journal entry carries `{heads: {name: full-head-json | null},
//! current}` inverse/forward rows and undo/redo apply STATE, never
//! hand-written ops. Three separate review rounds each found exactly one
//! forgotten effect in an operation vocabulary; recording state removes the
//! class of bug because nobody enumerates effects — only which head names a
//! command touched.
//!
//! # DECIDE → CHECK → WRITE
//!
//! [`apply_head_state`] reduces the whole snapshot to intended writes first
//! ([`plan_head_state`]), checks every target BEFORE any write
//! ([`assert_targets_survive`]), and only then writes. A guard inside the
//! write loop could refuse head two after head one was written — half a
//! reversal, no journal entry describing it. "Nothing was changed." is a
//! sentence the refusal can only say truthfully if it is structurally true.
//!
//! The plan decides from CURRENT on-disk state vs the snapshot:
//! existed-before-and-missing-now → recreate; missing-before-and-present-now
//! → delete; pointing-elsewhere → move (`reason: "undo"`); promotion flips
//! restored. Before those writes, validate the snapshot names and resolve
//! the current pointer against the planned heads. The pointer is restored
//! only when it differs and the named head will exist.
//!
//! # Crash seams: NONE INSIDE THE APPLICATION WINDOW
//!
//! There are NO pause/crash points between the first and last
//! write of [`apply_head_state`]. That means undo/redo carry a KNOWN,
//! UN-NAMED multi-write
//! window: a crash mid-application can leave some heads restored and others
//! not, with no journal entry (it appends last). This is accepted
//! because every step is idempotent-from-snapshot — re-running undo after
//! such a crash replays the same steps to the same fixed point.
//!
//! # Pinned decisions
//!
//! - **Snapshot fidelity on recreate**: planning acts ONLY on
//!   `checkpoint_id`/`promoted` for existing heads, while recreating an
//!   absent head restores the snapshot's raw head object (with `name` set to the
//!   target spelling) through
//!   [`crate::heads::HeadStore::restore_raw`] — preserving `workspace`,
//!   `reclaimed_at`, `created_at`, `updated_at`, `rescue`, move metadata,
//!   and any extra fields (docs/HAZARDS.md H174). Pinned in
//!   `tests/travel/restore_fields.rs`.
//! - **Resurrection provenance**: resurrection notices run the shared
//!   `capture_provenance` policy over every revived tip (created/moved) after
//!   application and before journal append. This delegates to history's one
//!   `capture_provenance` owner and adds only the affected `head` field.
//!   The compatibility `resurrection_tips` receipt slot remains available.
//! - **Sweep receipts for `whyItIsGone`**:
//!   [`assert_targets_survive`] reads the answer off the collector's own
//!   receipts through checkpoint-integrity's exported
//!   `explain_missing_object`/`why_it_is_gone`.
//!   Bytes missing with NO receipt behind them are reported unexplained,
//!   never as retention doing its job — the refusal must not lie.
//!
//! # Scope notes
//!
//! - `load` writes `inverse: null`, so it is deliberately not reversible by
//!   this state machine. The irreversible-entry path is also reachable via
//!   any journal row without an `inverse`, and tested that way.
//! - Deliberately NOT guarded by [`assert_targets_survive`]: the
//!   snapshot's `current` pointer — making a head current cannot
//!   CREATE a dangle, and refusing would make an ordinary undo of a load
//!   impossible. Corrupt-but-present records are also out of scope
//!   the guard asks EXISTENCE (`records.has`, which rethrows an
//!   unreadable record rather than reporting it absent), never integrity.
//!
//! # Composition with the lock
//!
//! Like every mutating verb, [`undo`] and [`redo`] wrap their WHOLE body in
//! [`crate::lock::with_lock`] under command names `"undo"`/`"redo"`. Reads
//! stay lock-free.

mod apply;
mod commands;
mod plan;

pub use apply::{apply_head_state, AppliedStep, ApplyReceipt};
pub use commands::{head_state_snapshot, redo, undo, RedoReceipt, UndoReceipt};
pub use plan::{assert_targets_survive, plan_head_state, Step, StepAction};

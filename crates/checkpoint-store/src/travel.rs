//! Travel — `undo`/`redo` and the inverse-snapshot machinery (G3-TRAVEL
//! lane, GATE3-INTERFACES.md §Gate 3 scope). Port of
//! `packages/checkpoint-engine/src/store.mjs`: [`undo`] (:758–792),
//! [`redo`] (:793–824), [`apply_head_state`] (#applyHeadState :854–884),
//! [`plan_head_state`] (:898–915), [`assert_targets_survive`]
//! (:917–985), and the snapshot shape (`#headState` :843–849, reused from
//! the shared G3-OPS helper [`crate::verbs::head_state`] — one
//! implementation, never two).
//!
//! # Snapshots over operations (store.mjs:826–842, BINDING rationale)
//!
//! Every journal entry carries `{heads: {name: full-head-json | null},
//! current}` inverse/forward rows and undo/redo apply STATE, never
//! hand-written ops. Three separate JS review rounds each found exactly one
//! forgotten effect in an operation vocabulary; recording state removes the
//! class of bug because nobody enumerates effects — only which head names a
//! command touched.
//!
//! # DECIDE → CHECK → WRITE (:854–884)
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
//! restored. The current pointer is restored only when it differs AND the
//! named head exists.
//!
//! # Crash seams: NONE INSIDE THE APPLICATION WINDOW (JS parity)
//!
//! The frozen engine has NO pause/crash points between the first and last
//! write of `#applyHeadState`. This port replicates that absence and adds
//! none either. That means undo/redo carry a KNOWN, UN-NAMED multi-write
//! window: a crash mid-application can leave some heads restored and others
//! not, with no journal entry (it appends last). The JS accepted this
//! because every step is idempotent-from-snapshot — re-running undo after
//! such a crash replays the same steps to the same fixed point. No seam was
//! invented here; if the conductor ever wants one, it is a ruling, not a
//! lane decision.
//!
//! # Conductor rulings pinned here
//!
//! - **Snapshot volatile metadata**: planning acts ONLY on
//!   `checkpoint_id`/`promoted`; a recreated head gets FRESH
//!   `created_at`/`updated_at` from the injected clock (JS parity —
//!   `create` stamps both fresh). The stored json's old timestamps are NOT
//!   resurrected. Pinned in tests/travel.rs
//!   (`fresh_timestamps_on_recreate`).
//! - **Resurrection notices are a DEPENDENCY GAP** (the OPS lane's D3
//!   shape): JS `#resurrectionNotices` runs `captureProvenance` over every
//!   revived tip (created/moved) and returns ENV-replay warnings in the
//!   receipt. Provenance capture is unwired in this rebuild, so the
//!   receipts carry the structured slot
//!   [`UndoReceipt::resurrection_tips`] / [`RedoReceipt::resurrection_tips`]
//!   — the names whose tips came back — and a later integration lane wires
//!   the provenance notices onto them.
//! - **Sweep receipts for `whyItIsGone`**:
//!   [`assert_targets_survive`] reads the answer off the collector's own
//!   receipts through checkpoint-integrity's exported
//!   `explain_missing_object`/`why_it_is_gone` (the DIFF lane's precedent).
//!   Bytes missing with NO receipt behind them are reported unexplained,
//!   never as retention doing its job — the refusal must not lie.
//!
//! # Scope notes
//!
//! - `load`'s `inverse: null` irreversibility is moot until Gate 4's load
//!   verb exists; `load` is deliberately NOT implemented here. The
//!   irreversible-entry path (`undo/irreversible`) is still reachable via
//!   any journal row without an `inverse`, and tested that way.
//! - Deliberately NOT guarded by [`assert_targets_survive`]: the
//!   snapshot's `current` pointer (:943–948) — making a head current cannot
//!   CREATE a dangle, and refusing would make an ordinary undo of a load
//!   impossible. Corrupt-but-present records are also out of scope
//!   (:953–960): the guard asks EXISTENCE (`records.has`, which rethrows an
//!   unreadable record rather than reporting it absent), never integrity.
//!
//! # Composition with the Gate-3 lock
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

//! Gate-3 verb orchestration — fork / delete-head / overwrite (G3-OPS lane,
//! GATE3-INTERFACES.md §Verbs pins). The full `checkpoint` verb lives in
//! [`crate::save`] and consumes this module's shared helpers.
//!
//! Ported law (`packages/checkpoint-engine/src/store.mjs`):
//!
//! - **fork** (:250–308): a new NAMED head at a chosen checkpoint; zero bytes
//!   copied, nothing moved, with the frozen heavy-verb ceremony and
//!   provenance notices.
//!   Refuses `head/bad-name`, `head/exists`, and the `record/missing`
//!   family for an unknown at-record.
//! - **deleteHead** (:317–346): guards IN ORDER `head/delete-current`,
//!   `head/delete-promoted`, `head/delete-last` BEFORE any removal; then a
//!   plain force-rm through `HeadStore::delete`; the verbs journal around
//!   it, never the head store.
//! - **overwriteHead** (:541–597): the §1a heavy verb. Ceremony FIRST — it
//!   refuses `ceremony/confirmation-required` carrying the consequence until
//!   confirmed; the sentence is machine-stable prose ported word-for-word.
//!   Two head effects (rescue mint, then the move), each with its own seam.
//!
//! Snapshots over operations: every journal entry carries
//! `head_state` inverse/forward rows (`{heads: {name: full-head-json |
//! null}, current}`) so undo/redo apply STATE, never hand-written ops
//! (store.mjs:826–849).
//!
//! # Compatibility spellings
//!
//! Composite head-first resolution and heavy-verb provenance are wired in
//! the transaction owner. Historical `at_record`/`target_record` argument
//! and `at_id`/`from_id` receipt spellings remain compatibility projections.
//! - **fork `loadAfter`**: spelled `set_current` here; only that flag's
//!   window (`fork:head-created-current-unmoved`) exists, per the pin.
//!
//! # Crash seams fired here
//!
//! The verb-scoped names are declared in [`VERB_CRASH_POINTS`], registered
//! in the shared [`crate::seam::CRASH_POINTS`] authority, and fired through
//! that one protocol:
//! - `rewound-save:rescue-created-head-unmoved` (checkpoint's rescue window)
//! - `save:head-moved-journal-unwritten`
//! - `fork:head-created-current-unmoved`
//! - `fork:head-created-journal-unwritten`
//! - `delete:head-removed-journal-unwritten`
//! - `overwrite:rescue-created-head-unmoved`
//! - `overwrite:head-moved-journal-unwritten`
//!
//! No seam fires inside undo/redo application windows (JS parity; TRAVEL
//! lane's concern): every seam here is verb-scoped.

mod delete;
mod fork;
mod load;
mod mutation;
mod overwrite;

pub use delete::{delete_head, DeleteReceipt};
pub use fork::{fork, ForkArgs, ForkReceipt};
pub use load::{load_head, LoadArgs, LoadReceipt};
pub use mutation::{rescue_head_name, VerbClock, REWIND_CONFIRM_LIMIT, VERB_CRASH_POINTS};
pub use overwrite::{overwrite_head, OverwriteArgs, OverwriteReceipt};

pub(crate) use mutation::{
    append_command, crash_point, displaced_tip, head_state, lock_notice_rows,
};

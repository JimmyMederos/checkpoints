//! Store save operations, from capture through durable record publication
//! and optional head movement.
//!
//! The private owners preserve the ordering boundaries: lane
//! publication and record minting ([`save_prefix`]), capture composition
//! ([`save_journey`]), and the head-moving [`checkpoint`] command.
//!
//! The ordering is a safety contract: manifests are published before the
//! record, the record before head movement, and a displaced line receives a
//! rescue head before an overwrite. Crash seams remain at those exact
//! durability boundaries.

mod checkpoint;
mod journey;
mod prefix;

#[doc(hidden)]
pub use checkpoint::checkpoint_if_changed_and_tag_workspace;
pub use checkpoint::{
    checkpoint, checkpoint_if_changed, checkpoint_onto_existing_head, CheckpointArgs,
    CheckpointReceipt,
};
pub use journey::{
    captured_files_lane, captured_files_lane_with_notices, save_journey, EnvJourneySpec,
    FilesJourneySpec, JourneyReceipt, Notice, SaveJourney, StateJourneySpec,
};
pub use prefix::{save_onto_internal_head, save_prefix, SaveArgs, SaveReceipt};

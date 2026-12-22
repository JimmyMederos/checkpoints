//! Store save operations, from capture through durable record publication
//! and optional head movement.
//!
//! The private owners preserve the ordering boundaries: lane
//! publication and record minting ([`save_prefix`]), the files capture
//! ([`captured_files_lane`]), and the head-moving [`checkpoint`] command.
//!
//! The ordering is a safety contract: manifests are published before the
//! record, the record before head movement, and a displaced line receives a
//! rescue head before an overwrite. Crash seams remain at those exact
//! durability boundaries.

mod checkpoint;
mod files_lane;
mod prefix;
mod unreadable_tip;

pub use checkpoint::{
    checkpoint, checkpoint_if_changed, checkpoint_onto_existing_head,
    checkpoint_with_source_reader, CheckpointArgs, CheckpointReceipt,
};
#[doc(hidden)]
pub use checkpoint::{checkpoint_if_changed_and_tag_workspace, WorkspaceSave};
pub use files_lane::{captured_files_lane, captured_files_lane_with_notices, Notice};
pub use prefix::{save_onto_internal_head, save_prefix, SaveArgs, SaveReceipt};
pub use unreadable_tip::unreadable_tip;

/// Read a captured file for lock-time object repair.
pub type CaptureSourceReader<'a> = dyn Fn(
        &str,
        checkpoint_fs::ByteBudget,
    ) -> Result<Option<Vec<u8>>, checkpoint_format::CheckpointError>
    + 'a;

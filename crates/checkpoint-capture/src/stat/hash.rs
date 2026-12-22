//! Hashing the current content of many files.

use super::{default_threads, run_ordered};

/// The per-path result of [`hash_files`]: the sha256 hex, or `None` for a
/// path with no file.
pub type HashOutcome = Result<Option<String>, checkpoint_format::CheckpointError>;

/// Hash many files for a comparison: every one is streamed under `budget`
/// through the rooted authority on a bounded pool of threads, and nothing is
/// retained. Results come back in `paths` order.
pub fn hash_files<D>(
    root: &checkpoint_fs::RootedDir<D>,
    paths: &[String],
    budget: checkpoint_fs::ByteBudget,
) -> Vec<HashOutcome>
where
    D: checkpoint_fs::backend::DirHandle + Sync,
{
    run_ordered(paths, default_threads(), |_, rel: &String| {
        Ok(root.hash_file_streaming(rel, budget)?.map(|(_, hex)| hex))
    })
}

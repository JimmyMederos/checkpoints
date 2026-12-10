//! The answer to "what are this directory's name rules?" for one directory.

use super::NameSemantics;

/// Outcome of probing one directory's [`NameSemantics`] without conflating
/// missing/non-directory paths with unreadable errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirSemanticsProbe {
    /// The directory exists and reported these semantics.
    Dir(NameSemantics),
    /// The path does not exist or is not a directory.
    NotDir,
    /// The directory could not be opened or inspected.
    Unreadable,
    /// The walk reached a mount point (`fs/mount-boundary`) on the way to
    /// the directory and did not enter it: nothing beyond it was opened or
    /// asked. Not a case rule; the operation that goes there meets the same
    /// boundary and reports it as a mount.
    MountBoundary,
}

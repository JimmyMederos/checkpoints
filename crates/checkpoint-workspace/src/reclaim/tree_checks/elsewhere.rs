//! Linux and macOS: an open file stops neither a rename nor an unlink, and a
//! removal meets nothing the engine's own checks do not cover.

use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject};
use checkpoint_fs::PlatformRootedDir;

use super::super::{Blocker, TRASH_DIR};
use super::{Checks, LastLook};

pub(in crate::reclaim) fn plan_checks(
    _tree: &Path,
    _disposable: &(dyn Fn(&str) -> bool + Sync),
) -> Checks {
    Checks::default()
}

pub(in crate::reclaim) fn still_free(_tree: &Path) -> Option<Blocker> {
    None
}

/// The processes are looked at by `activity::observe` here.
pub(in crate::reclaim) fn who_uses(_tree: &Path) -> Option<Blocker> {
    None
}

pub(in crate::reclaim) fn last_look(
    _tree: &Path,
    _disposable: &(dyn Fn(&str) -> bool + Sync),
) -> LastLook {
    LastLook::default()
}

pub(in crate::reclaim) fn rename(
    parent: &PlatformRootedDir,
    from: &str,
    to: &str,
) -> Result<(), CheckpointError> {
    parent.rename_noreplace(from, to)
}

pub(in crate::reclaim) fn who_stopped_the_rename(_tree: &Path) -> Option<Blocker> {
    None
}

pub(in crate::reclaim) fn who_stopped_the_delete(_tree: &Path) -> Option<Blocker> {
    None
}

pub(in crate::reclaim) fn patiently<T>(
    mut step: impl FnMut() -> Result<T, CheckpointError>,
) -> Result<T, CheckpointError> {
    step()
}

/// The trash directory in `parent`, made when it is not there and `create`.
pub(in crate::reclaim) fn open_trash(
    parent: &PlatformRootedDir,
    parent_path: &Path,
    create: bool,
) -> Result<PlatformRootedDir, CheckpointError> {
    if create {
        parent.ensure_dir_all(TRASH_DIR).map_err(|err| {
            refusal(
                "ws/trash-unavailable",
                format!(
                    "cannot create {TRASH_DIR} in {}: {}",
                    parent_path.display(),
                    err.message
                ),
                JsonObject::new(),
            )
        })?;
    }
    parent.open_child_root(TRASH_DIR)
}

/// Remove the trash directory, if it is empty.
pub(in crate::reclaim) fn remove_trash(parent: &PlatformRootedDir) -> Result<(), CheckpointError> {
    parent.remove_empty_dir(TRASH_DIR)
}

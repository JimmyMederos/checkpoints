//! A ready workspace whose own lock a stopped run left on its registration
//! (design step 10, review rounds 8 and 9): found, and removed by the verbs
//! that write, never by a read.

use std::path::Path;

use super::registrations::*;

/// `ckpt <nonce>` left on the registration of a READY workspace's tree (a
/// run stopped between its ready record and its unlock), found through the
/// recorded repository (`registration_of`: a regular `.git` file of bounded
/// size, never a symlink or a FIFO, its registration under `<common>`'s
/// `worktrees/`). When the tree no longer leads to it (deleted, moved, its
/// `.git` removed or replaced since), it is found by its exact reason: the
/// nonce is this workspace's alone, so no other registration carries it.
/// `None`: no such lock.
pub(crate) fn ready_lock(tree: &Path, common: &Path, nonce: &str) -> Option<std::path::PathBuf> {
    let reason = format!("ckpt {nonce}");
    if let Some(admin) = registration_of(&tree.join(".git"), common) {
        if locked_with(&admin, &reason) {
            return Some(admin);
        }
    }
    locked_by(common, &reason)
        .into_iter()
        .next()
        .map(|reg| reg.admin)
}

/// The repository a ckpt-made workspace's record names: `ws new`'s
/// `create.common_dir`, or the reclaim a restore undid.
pub(crate) fn recorded_common(record: &crate::registry::Record) -> Option<std::path::PathBuf> {
    if let Some(create) = &record.create {
        return Some(create.common_dir.clone().into());
    }
    let git = record
        .restore
        .as_ref()?
        .from_reclaim
        .as_ref()?
        .git
        .as_ref()?;
    git.common_dir.clone().map(Into::into)
}

/// The admin directory of a READY workspace's registration that still
/// carries the workspace's own `ckpt <nonce>` lock, if any. Reads only.
pub(crate) fn own_ready_lock(record: &crate::registry::Record) -> Option<std::path::PathBuf> {
    if record.state != crate::registry::STATE_READY {
        return None;
    }
    ready_lock(
        Path::new(&record.path),
        &recorded_common(record)?,
        &record.marker_nonce,
    )
}

/// Remove it, before a verb that writes acts on the workspace.
pub(crate) fn clear_own_ready_lock(record: &crate::registry::Record) -> Result<(), String> {
    match own_ready_lock(record) {
        Some(admin) => unlock_admin(&admin, &format!("ckpt {}", record.marker_nonce)).map(|_| ()),
        None => Ok(()),
    }
}

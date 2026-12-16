//! The staging containers beside a workspace (DESIGN B5): reopened only while
//! they are as private as ckpt made them, and removed, once emptied, as a
//! workspace removal removes (Windows: a read-only one too, never through the
//! legacy delete). On Linux and macOS a reopen checks nothing more than a
//! plain one, and the removal is the same `rmdir`.

use std::path::Path;

use checkpoint_format::{CheckpointError, JsonValue};
use checkpoint_fs::{ChildName, PlatformRootedDir};

use crate::restore::STAGING_PREFIX;

/// Reopen the private container `name` in `parent` (the directory at
/// `parent_path`). One whose owner or access list is not what ckpt gave it
/// is refused (`fs/private-dir-changed`) with its full path and what to do:
/// nothing in it is read, placed or removed.
pub(crate) fn reopen(
    parent: &PlatformRootedDir,
    parent_path: &Path,
    name: &str,
) -> Result<PlatformRootedDir, CheckpointError> {
    parent
        .open_private_child_root(name)
        .map_err(|err| explain(err, &parent_path.join(name)))
}

/// Say where the changed container is and how the run is finished. An older
/// ckpt's container (made before they were private) is met here too.
fn explain(mut err: CheckpointError, path: &Path) -> CheckpointError {
    if err.code != "fs/private-dir-changed" {
        return err;
    }
    let why = err
        .detail
        .get("reason")
        .and_then(JsonValue::as_str)
        .unwrap_or("its owner or access list changed")
        .to_string();
    // `--abandon` only: `--continue` cannot go on once the tree was about to
    // be placed and is gone, and `ws restore` has none.
    let restoring = path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(STAGING_PREFIX));
    let path = path.display().to_string();
    let finish = if cfg!(windows) && restoring {
        "What is in its folder `tree` can be your files"
    } else if cfg!(windows) {
        "Look at it, then remove it yourself. Windows cannot resume or undo the command yet \
         (`--continue` and `--abandon` run on Linux only), so the workspace name stays taken"
    } else {
        "Look at it, remove it yourself, then run the command again with `--abandon`"
    };
    err.message = format!(
        "the staging folder {path} is not as private as ckpt makes it ({why}), because someone \
         changed it or an older ckpt made it. Nothing in it was used or removed. {finish}"
    );
    err.detail.set("path", JsonValue::from(path));
    err
}

/// What to add to "could not rename the staged tree".
pub(crate) const HELD_OPEN: &str = if cfg!(windows) {
    " (a program that has a file in it open keeps Windows from moving it: close that program)"
} else {
    ""
};

/// Remove the EMPTIED directory `name` in `parent`: a staging container, or
/// the worktree administrative directory whose contents just went.
pub(crate) fn remove_emptied(
    parent: &PlatformRootedDir,
    name: &str,
) -> Result<(), CheckpointError> {
    parent
        .remove_empty_workspace_child_dir(ChildName::Checked(name))
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_format::error::refusal;
    use checkpoint_format::JsonObject;

    #[test]
    fn a_changed_container_is_named_in_full_with_how_to_finish() {
        let err = refusal(
            "fs/private-dir-changed",
            "check the private directory refused for \".ckpt-wsnew-1\": x",
            JsonObject::from([
                ("path", JsonValue::from(".ckpt-wsnew-1")),
                ("reason", JsonValue::from("it is owned by S-1-5-32-544")),
            ]),
        );
        let at = Path::new("some").join("parent").join(".ckpt-wsnew-1");
        let said = explain(err, &at);
        let full = at.display().to_string();
        assert_eq!(said.code, "fs/private-dir-changed");
        assert!(said.message.contains(&full), "{}", said.message);
        assert!(said.message.contains("S-1-5-32-544"), "{}", said.message);
        assert!(said.message.contains("--abandon"), "{}", said.message);
        assert_eq!(
            said.detail.get("path").and_then(JsonValue::as_str),
            Some(full.as_str())
        );
        // Any other error is passed on as it is.
        let other = refusal("fs/other", "as it was", JsonObject::new());
        assert_eq!(explain(other, &at).message, "as it was");
    }
}

#[cfg(all(test, windows))]
mod windows_tests;

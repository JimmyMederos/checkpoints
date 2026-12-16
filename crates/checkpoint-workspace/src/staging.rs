//! The staging containers beside a workspace (DESIGN B5): reopened only while
//! they are as private as ckpt made them, and removed, once emptied, as a
//! workspace removal removes (Windows: a read-only one too, never through the
//! legacy delete). On Linux and macOS a reopen checks nothing more than a
//! plain one, and the removal is the same `rmdir`.

use std::path::Path;

use checkpoint_format::{CheckpointError, JsonValue};
use checkpoint_fs::{ChildName, PlatformRootedDir};

use crate::register::evidence::SENTINEL;
use crate::restore::STAGING_PREFIX;

/// Reopen the private container `name` in `parent` (the directory at
/// `parent_path`). One whose owner or access list is not what ckpt gave it,
/// or whose folder `tree` is not as private, is refused
/// (`fs/private-dir-changed`) with its full path and what to do: nothing in
/// it is read, placed or removed.
pub(crate) fn reopen(
    parent: &PlatformRootedDir,
    parent_path: &Path,
    name: &str,
) -> Result<PlatformRootedDir, CheckpointError> {
    let at = parent_path.join(name);
    let container = parent
        .open_private_child_root(name)
        .map_err(|err| explain(err, &at))?;
    #[cfg(windows)]
    private_tree(&container, &at)?;
    Ok(container)
}

/// The folder `tree` in `container` (at `at`), held open, only while it is as
/// private as ckpt made it. `None`: there is none.
#[cfg(windows)]
pub(crate) fn private_tree(
    container: &PlatformRootedDir,
    at: &Path,
) -> Result<Option<PlatformRootedDir>, CheckpointError> {
    if container.metadata("tree")?.is_none() {
        return Ok(None);
    }
    let tree = container.open_private_child_root("tree");
    tree.map(Some).map_err(|err| explain(err, &at.join("tree")))
}

/// Why what is at `path`, where ckpt made a container, is not ckpt's to use or
/// remove: a link or a file took its place, or (on Windows) somebody changed
/// who may use it or its tree, or that cannot be read. `None` while it is
/// ckpt's, and when nothing is there.
pub(crate) fn lost(path: &Path) -> Option<String> {
    let shown = path.display();
    let kept = "so nothing in it was used, moved or removed";
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if is_gone(&err) => return None,
        Err(err) => return Some(format!("{shown} cannot be looked at ({err}), {kept}")),
    };
    if !meta.is_dir() {
        let what = if meta.is_symlink() { "link" } else { "file" };
        return Some(format!(
            "a {what} is in the place of the folder that ckpt made at {shown}: it was not \
             followed, changed or removed"
        ));
    }
    #[cfg(windows)]
    {
        let (parent_path, name) = (path.parent()?, path.file_name()?.to_str()?);
        let opened = PlatformRootedDir::open(parent_path)
            .and_then(|parent| reopen(&parent, parent_path, name));
        if let Err(err) = opened {
            let why = if err.code == CHANGED {
                "is not as private as ckpt made it".to_string()
            } else {
                format!("cannot be read ({})", err.message)
            };
            return Some(format!(
                "{shown} {why}, {kept}. What is in its folder `tree` can be your files: move \
                 what you need out of it"
            ));
        }
    }
    None
}

/// Nothing is there, or the folder above it is gone.
fn is_gone(err: &std::io::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    matches!(err.kind(), NotFound | NotADirectory)
}

/// What is left of a container when its run ended.
pub(crate) enum Left {
    Gone,
    /// ckpt's alone: the owner is told the command that removes it.
    Removable,
    /// Not shown to be ckpt's alone, or what is in it can be the owner's: why.
    /// No command is told.
    Kept(String),
}

/// Judge the container at `path`. Every text that names a container to its
/// owner asks this. `once_public`: the operation had begun to place its tree.
pub(crate) fn look(path: &Path, once_public: bool) -> Left {
    if std::fs::symlink_metadata(path).is_err_and(|err| is_gone(&err)) {
        return Left::Gone;
    }
    if let Some(why) = lost(path) {
        return Left::Kept(why);
    }
    let holds = |name: &str| std::fs::symlink_metadata(path.join(name)).is_ok();
    if holds("tree") && (once_public || holds(SENTINEL)) {
        return Left::Kept(format!(
            "{} may hold the tree this restore placed (or one that was public): ckpt does not \
             remove it; look before you do",
            path.join("tree").display()
        ));
    }
    Left::Removable
}

/// [`reopen`]: the container is not ckpt's alone any more.
#[cfg(windows)]
pub(crate) const CHANGED: &str = "fs/private-dir-changed";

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
    let restoring = path.components().rev().take(2).any(|name| {
        name.as_os_str()
            .to_string_lossy()
            .starts_with(STAGING_PREFIX)
    });
    let path = path.display().to_string();
    let finish = if cfg!(windows) && restoring {
        "What is in it can be your files"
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

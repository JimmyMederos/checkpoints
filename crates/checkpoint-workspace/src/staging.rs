//! The staging containers beside a workspace (DESIGN B5): reopened only while
//! they are as private as ckpt made them, and removed, once emptied, as a
//! workspace removal removes (Windows: a read-only one too, never through the
//! legacy delete). On Linux and macOS a reopen checks nothing more than a
//! plain one, and the removal is the same `rmdir`.

use std::path::Path;

use checkpoint_format::{CheckpointError, JsonValue};
use checkpoint_fs::{ChildName, PlatformRootedDir};

use crate::register::evidence::SENTINEL;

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
    private_tree(&container, &at, "tree")?;
    Ok(container)
}

/// [`reopen`] to remove what is in it: one that something was mounted on is
/// refused.
pub(crate) fn reopen_to_empty(
    parent: &PlatformRootedDir,
    parent_path: &Path,
    name: &str,
) -> Result<PlatformRootedDir, CheckpointError> {
    let at = parent_path.join(name);
    let container = parent
        .open_private_child_root_no_xdev(name)
        .map_err(|err| explain(err, &at))?;
    #[cfg(windows)]
    private_tree(&container, &at, "tree")?;
    Ok(container)
}

/// The private folder `name` in `parent`, to look at what is in it: a container,
/// or the tree in one. One that something was mounted on is refused, where the
/// system can say so.
pub(crate) fn reopen_to_look(
    parent: &PlatformRootedDir,
    parent_path: &Path,
    name: &str,
) -> Result<PlatformRootedDir, CheckpointError> {
    let opened = match parent.open_private_child_root_no_xdev(name) {
        Err(err) if err.code == "fs/mount-guard-unavailable" => {
            parent.open_private_child_root(name)
        }
        opened => opened,
    };
    opened.map_err(|err| explain(err, &parent_path.join(name)))
}

/// The folder `name`, with a tree in it, of `container` (at `at`), held open,
/// only while it is as private as ckpt made it. `None`: there is none.
#[cfg(windows)]
pub(crate) fn private_tree(
    container: &PlatformRootedDir,
    at: &Path,
    name: &str,
) -> Result<Option<PlatformRootedDir>, CheckpointError> {
    if container.metadata(name)?.is_none() {
        return Ok(None);
    }
    let tree = container.open_private_child_root(name);
    tree.map(Some).map_err(|err| explain(err, &at.join(name)))
}

/// Why what is at `path`, where ckpt made a container, is not ckpt's to use or
/// remove: a link or a file took its place, it cannot be read, or (on Windows)
/// somebody changed who may use it or its tree. `None` while it is ckpt's, and
/// when nothing is there.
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
            return Some(format!("{shown} {why}, {kept}. {MOVE_OUT}"));
        }
    }
    #[cfg(not(windows))]
    if let Err(err) = looked_into(path) {
        return Some(format!(
            "{shown} cannot be read ({err}), {kept}. {MOVE_OUT}"
        ));
    }
    None
}

const MOVE_OUT: &str =
    "What is in its folder `tree` can be your files: move what you need out of it";

/// The folder `path` can be listed, and what ckpt puts in it can be looked at.
#[cfg(not(windows))]
fn looked_into(path: &Path) -> std::io::Result<()> {
    std::fs::read_dir(path)?;
    for name in ["tree", SENTINEL] {
        there(&path.join(name))?;
    }
    Ok(())
}

/// Is anything at `path`? A look that fails is an error, never "no".
pub(crate) fn there(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if is_gone(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Nothing is at `path`. One that cannot be looked at is not gone.
pub(crate) fn gone(path: &Path) -> bool {
    matches!(there(path), Ok(false))
}

/// The names in the folder `path`. `None`: nothing is there.
///
/// Through a handle on Windows: `std::fs::read_dir` says of a folder that a
/// program has open, and shares with nobody, that it is empty.
pub(crate) fn listed(path: &Path) -> std::io::Result<Option<Vec<std::ffi::OsString>>> {
    #[cfg(windows)]
    {
        let cannot = |err: CheckpointError| std::io::Error::other(err.message);
        let dir = match PlatformRootedDir::open(path) {
            Ok(dir) => dir,
            Err(_) if gone(path) => return Ok(None),
            Err(err) => return Err(cannot(err)),
        };
        let entries = dir.root_entries().map_err(cannot)?;
        Ok(Some(entries.into_iter().map(|entry| entry.name).collect()))
    }
    #[cfg(not(windows))]
    match std::fs::read_dir(path) {
        Ok(entries) => {
            let names = entries.map(|entry| Ok(entry?.file_name()));
            names.collect::<std::io::Result<_>>().map(Some)
        }
        Err(err) if is_gone(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Nothing is there, or the folder above it is gone.
pub(crate) fn is_gone(err: &std::io::Error) -> bool {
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
/// owner asks this: only `Removable` is told with a command that deletes, so it
/// is what can be seen to be as ckpt made it, and to hold nothing else.
/// `once_public`: the operation had begun to place its tree.
pub(crate) fn look(path: &Path, once_public: bool) -> Left {
    if gone(path) {
        return Left::Gone;
    }
    if let Some(why) = lost(path) {
        return Left::Kept(why);
    }
    let shown = path.display();
    let holds = match inside(path) {
        Ok(holds) => holds,
        Err(err) => {
            return Left::Kept(format!(
                "{shown} cannot be read ({err}), so ckpt cannot say what is in it and does not \
                 remove it. {MOVE_OUT}"
            ))
        }
    };
    if let Some(name) = &holds.other {
        return Left::Kept(format!(
            "{shown} holds `{name}`, which is not what ckpt keeps there: ckpt does not remove it; \
             look before you do"
        ));
    }
    if holds.tree && (once_public || holds.sentinel) {
        return Left::Kept(format!(
            "{} may hold the tree this restore placed (or one that was public): ckpt does not \
             remove it; look before you do",
            path.join("tree").display()
        ));
    }
    #[cfg(unix)]
    if let Some(why) = not_as_made(path) {
        return Left::Kept(format!(
            "{shown} {why}, so ckpt does not remove it. {MOVE_OUT}"
        ));
    }
    Left::Removable
}

/// What a container holds.
#[derive(Default)]
struct Inside {
    /// The folder `tree`.
    tree: bool,
    sentinel: bool,
    /// Anything that ckpt does not put in a container.
    other: Option<String>,
}

fn inside(path: &Path) -> std::io::Result<Inside> {
    let mut holds = Inside::default();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let (name, kind) = (entry.file_name(), entry.file_type()?);
        if name == "tree" && kind.is_dir() {
            // That it can be listed is asked, too.
            std::fs::read_dir(entry.path())?;
            holds.tree = true;
        } else if name == SENTINEL && kind.is_file() {
            holds.sentinel = true;
        } else {
            holds.other = Some(name.to_string_lossy().into_owned());
        }
    }
    Ok(holds)
}

/// Why the folder at `path` is not as private as ckpt makes a container: it is
/// another account's, or its mode is not 0700.
#[cfg(unix)]
fn not_as_made(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) => return Some(format!("cannot be looked at ({err})")),
    };
    if Some(meta.uid()) != checkpoint_fs::account::effective_uid() {
        return Some("belongs to another account".to_string());
    }
    let mode = meta.mode() & 0o777;
    (mode != 0o700).then(|| format!("is not private to you (its mode is {mode:03o})"))
}

/// Why nothing is placed from the container at `path`: others can write in it,
/// or it is another account's, so what is in it need not be what ckpt put
/// there. (On Windows [`reopen`] refuses such a one.)
#[cfg(not(windows))]
pub(crate) fn shared(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_dir() {
        return None; // [`lost`] says what it is.
    }
    if Some(meta.uid()) != checkpoint_fs::account::effective_uid() {
        return Some("belongs to another account".to_string());
    }
    let mode = meta.mode() & 0o777;
    (mode & 0o022 != 0).then(|| format!("can be written in by others (its mode is {mode:03o})"))
}

#[cfg(windows)]
pub(crate) fn shared(_: &Path) -> Option<String> {
    None
}

/// [`shared`] of the container that is held open, and whether others can get
/// through it into its folder `name`, the tree, and write there. A tree alone can be such a one
/// from the beginning: a umask like 002 makes it so, in a container that lets
/// nobody in.
#[cfg(not(windows))]
pub(crate) fn open_to_others(container: &PlatformRootedDir, name: &str) -> Option<String> {
    let asked = |dir: &PlatformRootedDir| {
        let answer = dir.owner_and_mode();
        answer.map_err(|err| format!("cannot be asked whose it is ({})", err.message))
    };
    let me = checkpoint_fs::account::effective_uid();
    let (owner, mode) = match asked(container) {
        Ok(answer) => answer,
        Err(why) => return Some(why),
    };
    if Some(owner) != me {
        return Some("belongs to another account".to_string());
    }
    let mode = mode & 0o777;
    if mode & 0o022 != 0 {
        return Some(format!(
            "can be written in by others (its mode is {mode:03o})"
        ));
    }
    let tree = match container.look_into(name.as_ref()) {
        Ok(Some(tree)) => tree,
        Ok(None) => return None,
        Err(err) => {
            return Some(format!(
                "holds a `{name}` that cannot be read ({})",
                err.message
            ))
        }
    };
    match asked(&tree) {
        Err(why) => Some(format!("holds a `{name}` that {why}")),
        Ok((owner, _)) if Some(owner) != me => {
            Some(format!("holds a `{name}` that belongs to another account"))
        }
        Ok((_, tree)) if mode & 0o011 != 0 && tree & 0o022 != 0 => Some(format!(
            "lets others into its folder `{name}`, which they can write in (the modes are \
             {mode:03o} and {:03o})",
            tree & 0o777
        )),
        Ok(_) => None,
    }
}

#[cfg(windows)]
pub(crate) fn open_to_others(_: &PlatformRootedDir, _: &str) -> Option<String> {
    None
}

/// The refusal to place anything from the container at `path` ([`shared`]).
pub(crate) fn not_placed_from(path: &Path, why: &str) -> CheckpointError {
    checkpoint_format::error::refusal(
        CHANGED,
        format!(
            "the staging folder {} {why}, so nothing in it was placed or removed. {MOVE_OUT}",
            path.display()
        ),
        checkpoint_format::JsonObject::from([(
            "path",
            JsonValue::from(path.to_string_lossy().as_ref()),
        )]),
    )
}

/// What to do about a container that is ckpt's alone ([`Left::Removable`]),
/// with `command`, which removes it.
pub(crate) fn look_then(command: &str) -> String {
    format!(
        "look first, because changes made inside its folder `tree` are not looked for, then \
         {command}"
    )
}

/// [`reopen`]: the container is not ckpt's alone any more.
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
    // be placed and is gone, and `ws restore` has none. On Windows the verb
    // adds its own command.
    let path = path.display().to_string();
    let finish = if cfg!(windows) {
        "What is in it can be your files"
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

/// Does the container at `path`, which holds no tree any more, or its mark
/// carry what a removal would lose: a named stream that somebody wrote? One that
/// cannot be asked does, so that it stays. (Only Windows has them.)
#[cfg(windows)]
pub(crate) fn carries_streams(path: &Path) -> bool {
    let Ok(container) = PlatformRootedDir::open(path) else {
        return !gone(path);
    };
    let found = container.survey_for_removal(&|_| false, 1);
    !found.streams.sample.is_empty() || !found.unread.sample.is_empty()
}

#[cfg(not(windows))]
pub(crate) fn carries_streams(_: &Path) -> bool {
    false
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
        let way = if cfg!(windows) {
            "can be your files"
        } else {
            "--abandon"
        };
        assert!(said.message.contains(way), "{}", said.message);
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

//! Store selection from explicit flags, discovery, and workspace markers.

use super::{CliError, DEFAULT_STORE_DIR};
use crate::args::ParsedArgs;
use crate::discover::{self, NotFound, Origin, Search, StoreLocation};
use std::path::{Component, PathBuf};

/// `path.resolve(store ?? ".checkpoints")` — lexical only (no symlink
/// resolution), relative to the process cwd. This is the store a command
/// uses when nothing is searched for: `--store`, else `.checkpoints` in the
/// working directory. `ckpt init` is the one command that always takes this
/// answer, because it creates a store where it stands.
pub fn explicit_store_root(flags: &ParsedArgs) -> std::io::Result<PathBuf> {
    let raw = flags.flag("store").unwrap_or(DEFAULT_STORE_DIR);
    let path = PathBuf::from(raw);
    let joined = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Lexical `..`: pops the last normal component; at the root it
                // is kept by `components()` only as a leading `..`, which an
                // absolute path never has.
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// Which store a command works on, and how it was chosen.
///
/// `--store` is taken as written. Without it the store is the nearest
/// `.checkpoints` found by walking up from the working directory (see
/// [`crate::discover`] for where the walk stops), and when there is none the
/// answer is the old default, `.checkpoints` in the working directory, with
/// `not_found` saying what was searched.
pub(crate) fn locate_store(flags: &ParsedArgs) -> Result<StoreLocation, CliError> {
    if flags.flag("store").is_some() {
        return Ok(StoreLocation {
            path: explicit_store_root(flags)?,
            origin: Origin::Flag,
            not_found: None,
        });
    }
    let cwd = std::env::current_dir()?;
    let homes = discover::home_dirs();
    let search = discover::search(&cwd, &homes)?;
    if let Some(location) = marker_store(flags, &search)? {
        return Ok(location);
    }
    match search {
        Search::Found(found) => {
            if let Some(refusal) = discover::home_store_refusal(&found, &cwd, &homes) {
                // A workspace has its project's store, whatever home has.
                let tree = found.workspace_tree.as_deref();
                let tree = tree.filter(|tree| *tree != found.holder);
                return Err(crate::in_workspace::refusal_in(flags, tree).unwrap_or(refusal));
            }
            Ok(StoreLocation {
                path: found.store.clone(),
                origin: Origin::Found(found),
                not_found: None,
            })
        }
        Search::NotFound {
            start,
            stopped,
            workspace_tree,
        } => Ok(StoreLocation {
            path: explicit_store_root(flags)?,
            origin: Origin::Default,
            not_found: Some(NotFound {
                start,
                stopped,
                workspace_tree,
            }),
        }),
    }
}

/// A `ckpt ws` command run inside a workspace tree uses the store that tree's
/// marker names, as `ckpt ws status` does: a sibling worktree has no
/// `.checkpoints` above it, and one that does may sit inside some other
/// project. The marker counts only when the walk passed it before reaching a
/// store (a marker beside the store is the project directory's own), and only
/// for the `ws` verbs: `ckpt save` there is refused, not redirected. The walk
/// that met the marker kept its usual limits (filesystem boundary, home). A
/// marker that cannot be parsed refuses rather than being skipped.
fn marker_store(flags: &ParsedArgs, search: &Search) -> Result<Option<StoreLocation>, CliError> {
    if flags.command != "ws" {
        return Ok(None);
    }
    let tree = match search {
        Search::Found(found) => found
            .workspace_tree
            .as_ref()
            .filter(|tree| **tree != found.holder),
        Search::NotFound { workspace_tree, .. } => workspace_tree.as_ref(),
    };
    let Some(tree) = tree else {
        return Ok(None);
    };
    Ok(
        checkpoint_workspace::workspace_store(tree)?.map(|store| StoreLocation {
            path: store,
            origin: Origin::Marker(tree.clone()),
            not_found: None,
        }),
    )
}

/// The store path a command works on (see [`locate_store`]). Never fails for
/// a missing store; opening it does.
pub fn resolve_store_root(flags: &ParsedArgs) -> Result<PathBuf, CliError> {
    Ok(locate_store(flags)?.path)
}

/// The store a mutating verb acted on, when it was found by walking up from
/// somewhere other than where it sits, and so is not what the person typed or
/// is standing in. Those verbs name it in their receipt.
pub(crate) fn announced_store(flags: &ParsedArgs) -> Option<PathBuf> {
    let mutating = match flags.command.as_str() {
        "save" | "fork" | "delete" | "overwrite" | "undo" | "redo" | "load" | "take"
        | "restore-files" | "gc" | "upgrade" => true,
        "ws" => matches!(
            flags.positional.first().map(String::as_str),
            Some("adopt" | "save" | "release" | "reclaim" | "forget")
        ),
        _ => false,
    };
    if !mutating {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let location = locate_store(flags).ok()?;
    match location.origin {
        Origin::Found(found) if found.holder != cwd => Some(found.store),
        Origin::Marker(_) => Some(location.path),
        _ => None,
    }
}

/// The working tree a read-only comparison (`diff`, `prove`) defaults to when
/// `--root` is not given: the project directory when the store was found by
/// walking up, so that `ckpt diff` in `src/` compares the project and not
/// the fragment; otherwise the working directory. Inside a workspace tree it
/// is the working directory, which is the tree the person is in.
pub(crate) fn default_tree_root(flags: &ParsedArgs) -> Result<PathBuf, CliError> {
    if let Origin::Found(found) = locate_store(flags)?.origin {
        if found.workspace_tree.is_none() {
            return Ok(found.holder);
        }
    }
    Ok(std::env::current_dir()?)
}

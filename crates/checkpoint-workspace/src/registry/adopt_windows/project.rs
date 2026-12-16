//! The project whose store it is: not a workspace of itself, nor is a part of
//! it.

use checkpoint_capture::{
    is_legacy_root_identity, legacy_root_identity, root_identity, ROOT_ID_PREFIX,
};
use checkpoint_format::config::{decode_config, STORE_FILE};

use super::*;
use crate::saved::{self, Loaded};

pub(super) const STORE_DIR: &str = ".checkpoints";

/// The project whose store it is.
pub(super) struct Project {
    /// The folder the store is in, when that is the project.
    dir: Option<PathBuf>,
    /// What else the store knows its project's folder by, when that is not
    /// [`Self::dir`]: the identity in its last checkpoint, and the one in its
    /// configuration. (`ckpt init` puts the project's name there, which says
    /// nothing of a folder.)
    elsewhere: Vec<String>,
}

/// Is `id` the root identity of the folder at `path`?
fn identifies(id: &str, path: &Path) -> bool {
    if is_legacy_root_identity(id) {
        id == legacy_root_identity(path)
    } else {
        id == root_identity(path)
    }
}

/// What the store's configuration has as its root.
fn stamped_root(store: &Path) -> Result<Option<String>, CheckpointError> {
    let config = PlatformRootedDir::open(store)?
        .read_file_bounded(STORE_FILE, ByteBudget::STORE_CONFIG)?
        .unwrap_or_default();
    let config = decode_config(&String::from_utf8_lossy(&config), &store.to_string_lossy())?;
    Ok(config.root_id().map(str::to_string))
}

impl Project {
    pub(super) fn of(store: &Path, tree: &Path) -> Result<Project, CheckpointError> {
        let dir = store
            .parent()
            .filter(|_| {
                let name = store.file_name().and_then(|name| name.to_str());
                name.is_some_and(|name| same_name_any_case(name, STORE_DIR))
            })
            .map(Path::to_path_buf);
        let unknown = |why: String| {
            no(
                "ws/cannot-tell",
                tree,
                format!(
                    "which folder the store's project is in cannot be told ({why}), so {} cannot \
                     be shown not to be it",
                    tree.display()
                ),
            )
        };
        let mut known = Vec::new();
        match saved::load_head(store) {
            Loaded::Ready(head) => known.extend(head.root_id().map(str::to_string)),
            Loaded::Answer(saved::Saved::CannotTell { reason }) if dir.is_none() => {
                return Err(unknown(reason));
            }
            Loaded::Answer(_) => {}
        }
        match stamped_root(store) {
            Ok(stamped) => known.extend(
                stamped.filter(|id| id.starts_with(ROOT_ID_PREFIX) || is_legacy_root_identity(id)),
            ),
            Err(err) if dir.is_none() => return Err(unknown(err.message)),
            Err(_) => {}
        }
        if dir.is_none() && known.is_empty() {
            return Err(unknown(format!(
                "nothing was saved from it yet; save it first, {}",
                advice::first_project_save(store)
            )));
        }
        known.retain(|id| !dir.as_deref().is_some_and(|dir| identifies(id, dir)));
        Ok(Project {
            dir,
            elsewhere: known,
        })
    }

    fn is_at(&self, path: &Path) -> bool {
        self.dir.as_deref().is_some_and(|dir| same_path(dir, path))
            || self.elsewhere.iter().any(|id| identifies(id, path))
    }

    pub(super) fn is_not(&self, tree: &Path) -> Result<(), CheckpointError> {
        let shown = tree.display();
        if self.is_at(tree) {
            return Err(no(
                "ws/adopt-project-root",
                tree,
                format!(
                    "{shown} is the project directory itself, not a workspace of it. A workspace \
                     is another working tree: a Git worktree, or an agent's clone"
                ),
            ));
        }
        Ok(())
    }

    /// Neither a folder that holds the project, nor one of the project that is
    /// no repository of its own, which the project's checkpoints hold and its
    /// user works in.
    pub(super) fn holds_no_part(&self, tree: &Path) -> Result<(), CheckpointError> {
        self.is_not_in(tree)?;
        let own = [".git", ".jj", ".sl"]
            .iter()
            .any(|entry| std::fs::symlink_metadata(tree.join(entry)).is_ok());
        if own {
            return Ok(());
        }
        self.has_no_folder(tree)
    }

    /// `tree` does not hold the project.
    pub(super) fn is_not_in(&self, tree: &Path) -> Result<(), CheckpointError> {
        if self.holds(tree) {
            return Err(no(
                "ws/store-inside-tree",
                tree,
                format!(
                    "the project itself is inside {}: a reclaim would delete it too",
                    tree.display()
                ),
            ));
        }
        Ok(())
    }

    /// `tree`, which has no repository of its own, is no folder of the project.
    pub(super) fn has_no_folder(&self, tree: &Path) -> Result<(), CheckpointError> {
        match tree.ancestors().skip(1).find(|at| self.is_at(at)) {
            Some(project) => Err(no(
                "ws/adopt-project-folder",
                tree,
                format!(
                    "{} is a folder of the project {}, not a working tree of its own (it has \
                     no .git): a reclaim would take it out of the project",
                    tree.display(),
                    project.display()
                ),
            )),
            None => Ok(()),
        }
    }

    fn holds(&self, tree: &Path) -> bool {
        self.dir
            .as_deref()
            .is_some_and(|dir| path_within(dir, tree))
    }
}

/// Entries below the top that are somebody else's whatever the registry says:
/// a store, another workspace (of any store), the project.
pub(super) fn not_the_trees_own(project: &Project, tree: &Path, path: &str, folder: bool) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let called = |what: &str| same_name_any_case(name, what);
    (folder && called(STORE_DIR))
        || (path.contains('/') && called(MARKER_FILE))
        || (folder
            && !project.elsewhere.is_empty()
            && project.is_at(&tree.join(path.replace('/', "\\"))))
}

/// Git calls the folder a submodule of a working tree above it: it is a part
/// of that one, with its history in there, and a reclaim would take it out. A
/// clone or a worktree that only lies in another working tree is not.
pub(super) fn no_submodule(tree: &Path) -> Result<(), CheckpointError> {
    let has_git = |at: &Path| std::fs::symlink_metadata(at.join(".git")).is_ok();
    if !has_git(tree) || !tree.ancestors().skip(1).any(has_git) {
        return Ok(());
    }
    let shown = tree.display();
    let ask = ["rev-parse", "--show-superproject-working-tree"];
    let above = crate::git::run(tree, &ask).map_err(|err| {
        no(
            "ws/cannot-tell",
            tree,
            format!(
                "whether {shown} is a submodule cannot be told: {}",
                err.reason()
            ),
        )
    })?;
    let above = String::from_utf8_lossy(&above);
    match above.trim_end_matches(['\r', '\n']) {
        "" => Ok(()),
        above => Err(no(
            "ws/adopt-submodule",
            tree,
            format!(
                "{shown} is a submodule of {above}: a reclaim would take it out of that working \
                 tree. Adopt a clone or a worktree of it instead"
            ),
        )),
    }
}

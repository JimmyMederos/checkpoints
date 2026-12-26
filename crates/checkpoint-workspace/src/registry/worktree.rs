//! Which of Git's linked worktrees a workspace is (HAZARDS H213).
//!
//! A path does not say it: when a worktree was removed, another one can be made
//! in its place, and `git worktree move` takes one elsewhere. So the workspace's
//! id is written into Git's own folder of the worktree
//! (`<repository>/worktrees/<name>/ckpt-id`). Git does
//! not look at it, leaves it where it is when the worktree moves, and deletes it
//! with the worktree; `git clean -fdx` does not reach it, as it does the marker
//! in the tree.
//!
//! A worktree without an id is the workspace of its path only while its marker
//! says so too, and no id was ever written for that workspace: that is how one
//! that an older ckpt registered, or that `ws new` made, gets its id. Any other
//! is a new one.
//!
//! Anybody can have written the file, and a copy of a repository has it too. It
//! names no store: that is the one in the folder of the repository's main
//! worktree, and its registry decides ([`by_id`]).

use super::*;

use checkpoint_fs::ntfs::{real_path, same_path};

use crate::register::gitio::read_small;
use checkpoint_history::StoreReader;

/// The name of the file with the id, in Git's folder of the worktree.
pub(crate) const ID_FILE: &str = "ckpt-id";

/// What a record knows of the Git worktree that it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeInfo {
    /// Git's folder of it, which has the id.
    pub git_dir: Option<String>,
    /// When it was seen that Git no longer has it ([`STATE_REMOVED`]).
    pub removed_at: Option<String>,
    /// The branch that it was on when a run last saw it.
    pub branch: Option<String>,
}

impl WorktreeInfo {
    pub(super) fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("git_dir", records::opt(&self.git_dir)),
            ("removed_at", records::opt(&self.removed_at)),
            ("branch", records::opt(&self.branch)),
        ]))
    }

    pub(super) fn from_json(value: &JsonValue) -> Result<WorktreeInfo, String> {
        let o = value.as_object().ok_or("worktree is not a JSON object")?;
        let text = |key: &str| records::text_or_null(o, key);
        Ok(WorktreeInfo {
            git_dir: text("git_dir")?,
            removed_at: text("removed_at")?,
            branch: text("branch")?,
        })
    }
}

/// One of Git's linked worktrees, as its folder in the repository says.
#[derive(Debug, Clone)]
pub(crate) struct Linked {
    /// The file in the tree that leads to `git_dir`.
    dotgit: PathBuf,
    pub git_dir: PathBuf,
    /// The repository's own Git folder.
    pub common: PathBuf,
    pub id: Option<String>,
}

/// The linked worktree at `tree`. `None`: it is none, or Git would not find it
/// either. `Err`: its id cannot be read.
pub(crate) fn linked(tree: &Path) -> Result<Option<Linked>, CheckpointError> {
    // Not looked at on Windows yet, where a workspace is what its path says.
    if cfg!(windows) {
        return Ok(None);
    }
    let dotgit = tree.join(".git");
    let found = || {
        let text = read_small(&dotgit).ok()??;
        let named = tree.join(text.trim().strip_prefix("gitdir:")?.trim());
        let common = read_small(&named.join("commondir")).ok()??;
        let common = real_path(&named.join(common.trim())).ok()?;
        let git_dir = crate::restore::git::registration_of(&dotgit, &common)?;
        Some((git_dir, common))
    };
    let Some((git_dir, common)) = found() else {
        return Ok(None);
    };
    let id = read_id(&git_dir).map_err(|why| {
        refusal(
            "ws/cannot-tell",
            format!(
                "which workspace {} is cannot be told: {why}",
                tree.display()
            ),
            detail([("path", JsonValue::from(tree.to_string_lossy().as_ref()))]),
        )
    })?;
    Ok(Some(Linked {
        dotgit,
        git_dir,
        common,
        id,
    }))
}

/// The workspace that the worktree at `tree` is by its id, and the store that has
/// it. `None`, as if there were no id, unless the store of the repository has the
/// workspace with this very folder of Git's: then it is this worktree, also where
/// Git has moved it.
pub(crate) fn by_id(tree: &Path) -> Option<(PathBuf, Record)> {
    let git = linked(tree).ok()??;
    let store = git.store()?;
    let record = Registry::open(&store).read(git.id.as_deref()?)?;
    let is_it = !is_history(&record.state) && git.is_folder_of(&record);
    is_it.then_some((store, record))
}

/// The id of the workspace that the worktree at `tree` says it is, by Git's folder
/// of it or by its marker.
pub(crate) fn id_said_by(tree: &Path) -> Option<String> {
    let of_git = linked(tree).ok()??.id;
    let marker = || match read_marker(&PlatformRootedDir::open(tree).ok()?) {
        Ok(MarkerRead::Valid(marker)) => Some(marker.workspace_id),
        _ => None,
    };
    of_git.or_else(marker)
}

/// `path` as the registry has paths: Git can have written one with links in it.
pub(crate) fn resolved(path: &Path) -> PathBuf {
    let real = real_path(path).ok();
    let real = real.or_else(|| crate::restore::git::place_of(path));
    real.unwrap_or_else(|| path.to_path_buf())
}

/// Is `dir` the folder of one of Git's linked worktrees?
pub fn is_linked(dir: &Path) -> bool {
    !matches!(linked(dir), Ok(None))
}

/// The id that Git's folder `git_dir` of a worktree has. `Err`: there is something
/// else, which is not the same as nothing.
pub(super) fn read_id(git_dir: &Path) -> Result<Option<String>, String> {
    let file = git_dir.join(ID_FILE);
    let named = |text: String| {
        let id = text.lines().next()?;
        is_record_file(&format!("{id}.json")).map(str::to_owned)
    };
    match read_small(&file)? {
        None if crate::staging::gone(&file) => Ok(None),
        text => text.and_then(named).map(Some).ok_or_else(|| {
            format!(
                "{} has no id that ckpt wrote. Without that file the worktree would be a new \
                 workspace",
                file.display()
            )
        }),
    }
}

/// Where Git has the worktree of `record` now, by the id in Git's folder of it.
/// `None`: that folder is gone, or is another worktree's, or no id was ever
/// written for `record`.
pub(crate) fn place_of(record: &Record) -> Result<Option<PathBuf>, CheckpointError> {
    let git_dir = record.worktree.as_ref().and_then(|w| w.git_dir.as_deref());
    let Some(git_dir) = git_dir.map(Path::new) else {
        return Ok(None);
    };
    let found = || {
        if read_id(git_dir)?.is_none_or(|id| id != record.workspace_id) {
            return Ok(None);
        }
        let dotgit = crate::restore::git::gitdir_of(git_dir);
        let tree = dotgit.as_deref().and_then(Path::parent);
        tree.map(|tree| Some(resolved(tree)))
            .ok_or_else(|| format!("{} does not say it", git_dir.display()))
    };
    found().map_err(|why: String| {
        refusal(
            "ws/cannot-tell",
            format!(
                "where Git has the worktree of {} cannot be told: {why}",
                record.name
            ),
            detail([(
                "workspace_id",
                JsonValue::from(record.workspace_id.as_str()),
            )]),
        )
    })
}

impl Linked {
    /// The store of the repository's project: the one in the folder of its main
    /// worktree. `None`: a bare repository or a submodule, whose Git folder says
    /// nothing of one.
    pub(crate) fn store(&self) -> Option<PathBuf> {
        let main = self.common.parent()?;
        (self.common.file_name()? == ".git").then(|| main.join(".checkpoints"))
    }

    /// Is `record` known to be this worktree?
    pub(crate) fn is_known_as(&self, record: &Record) -> bool {
        self.id.as_deref() == Some(&record.workspace_id) && self.is_folder_of(record)
    }

    pub(super) fn is_folder_of(&self, record: &Record) -> bool {
        let known = record.worktree.as_ref().and_then(|w| w.git_dir.as_deref());
        known.is_some_and(|known| same_path(Path::new(known), &self.git_dir))
    }

    /// Has `record`, with the id that this worktree has, its own folder of Git's
    /// somewhere else? Then the id was copied. But a project that was moved takes
    /// Git's folders with it, by the names that they had.
    pub(super) fn is_copy_of(&self, record: &Record) -> Result<bool, CheckpointError> {
        let known = record.worktree.as_ref().and_then(|w| w.git_dir.as_deref());
        let same_name = |known| Path::new(known).file_name() == self.git_dir.file_name();
        Ok(!self.is_folder_of(record)
            && (!known.is_none_or(same_name) || place_of(record)?.is_some()))
    }

    /// Give the worktree the id of `record`, which says so from now on. The id
    /// first: a record that says there is one, where none is, reads as a
    /// worktree that is gone.
    pub(super) fn identify(&self, record: &mut Record) -> Result<(), CheckpointError> {
        if self.id.as_deref() != Some(&record.workspace_id) {
            let dir = PlatformRootedDir::open(&self.git_dir)?;
            // Git deletes this folder last, and would fail for a file that comes
            // while it does. Then the tree is gone by now.
            if crate::staging::gone(&self.dotgit) {
                return Err(refusal(
                    "ws/no-such-worktree",
                    format!("{} went away", self.dotgit.display()),
                    JsonObject::new(),
                ));
            }
            let text = format!("{}\n", record.workspace_id);
            dir.durable_write(ID_FILE, text.as_bytes(), PublishOptions::DURABLE)?;
        }
        record.worktree = Some(WorktreeInfo {
            git_dir: Some(self.git_dir.to_string_lossy().into_owned()),
            removed_at: None,
            branch: record.worktree.take().and_then(|w| w.branch),
        });
        Ok(())
    }
}

/// After a restore and before the first scan, the old Git id or the new
/// marker can be copied. Check the directory the restore placed
/// both when reporting and under the registry lock before assigning an id.
pub(crate) fn restored_here(record: &Record, tree: &Path) -> Result<bool, CheckpointError> {
    let Some(op) = record
        .restore
        .as_ref()
        .filter(|op| op.phase == RESTORE_DONE)
    else {
        return Ok(false);
    };
    if op.tree_identity.is_some() && crate::restore::dir_identity(tree) == op.tree_identity {
        return Ok(true);
    }
    Err(refusal(
        "protect/restored-tree-changed",
        "this worktree claims a restored workspace, but its directory identity could not be confirmed. Inspect the tree before using `ckpt ws adopt`",
        detail([("workspace_id", JsonValue::from(record.workspace_id.as_str()))]),
    ))
}

/// Was an id ever written for `record`?
pub(crate) fn had_id(record: &Record) -> bool {
    record
        .worktree
        .as_ref()
        .is_some_and(|w| w.git_dir.is_some())
}

impl Registry {
    /// Refuse the worktree `git` at `tree` for its id, which this store does not know,
    /// where the store of its own project does not say whether it does.
    pub(super) fn refuse_untold(&self, git: &Linked, tree: &str) -> Result<(), CheckpointError> {
        let asked = git.id.as_ref().zip(git.store());
        let Some((id, store)) = asked.filter(|(id, _)| self.read(id).is_none()) else {
            return Ok(());
        };
        let why = match self.ask(&store, id) {
            owner::Named::Unknown(why) => Some(why),
            owner::Named::Another => Registry::open(&store).try_read(id).err(),
            _ => None,
        };
        let Some(why) = why else {
            return Ok(());
        };
        let message = format!(
            "whether {tree} is the workspace {id} of its own project cannot be told: {why}. \
             Nothing was changed. Make that store readable and run this again"
        );
        let detail = detail([("path", JsonValue::from(tree))]);
        Err(refusal("ws/cannot-tell", message, detail))
    }

    /// `record` is [`STATE_REMOVED`] from now on: the caller has seen that Git no
    /// longer has its worktree, holds the store lock, and writes it.
    pub(crate) fn set_removed(&self, record: &mut Record) {
        let head = crate::reclaim::head_name(&record.workspace_id).to_owned();
        let reader = StoreReader::new(&self.store);
        // A save that was stopped before the record had its head.
        if record.rescue_head.is_none() && reader.heads.exists(&head).unwrap_or(true) {
            record.rescue_head = Some(head);
        }
        record.state = STATE_REMOVED.to_string();
        record.worktree.get_or_insert_default().removed_at = Some(now_iso());
    }
}

#[cfg(target_os = "linux")]
impl Registry {
    /// Validate a prospective cleanup handoff without adopting or repairing
    /// anything. A Git id alone is enough for protection, never for release.
    pub fn cleanup_ownership(
        &self,
        tree: &Path,
        common: &Path,
        expected: Option<&Record>,
    ) -> Result<bool, String> {
        let git = linked(tree)
            .map_err(|e| e.message)?
            .filter(|g| same_path(common, &g.common))
            .ok_or("Git no longer identifies this linked worktree")?;
        let Some(record) = expected else {
            if git.id.is_some() || !crate::staging::gone(&tree.join(MARKER_FILE)) {
                return Err("the worktree carries an unconfirmed workspace identity".into());
            }
            return Ok(false);
        };
        self.refuse_unless_ours(record).map_err(|e| e.message)?;
        if record.state != STATE_READY
            || !same_path(Path::new(&record.path), tree)
            || ((git.id.is_some() || had_id(record)) && !git.is_known_as(record))
        {
            return Err("Git and the workspace record disagree. Inspect the registration".into());
        }
        if !had_id(record) && restored_here(record, tree).map_err(|e| e.message)? {
            return Err("restored workspace awaiting its first protection scan".into());
        }
        match liveness(record).marker {
            MarkerState::Ok => Ok(true),
            MarkerState::ById => Ok(false),
            _ => Err("missing or conflicting workspace marker".into()),
        }
    }
}

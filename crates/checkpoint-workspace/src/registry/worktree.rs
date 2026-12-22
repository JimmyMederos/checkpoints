//! Which of Git's linked worktrees a workspace is (HAZARDS H213).
//!
//! A path does not say it: when a worktree was removed, another one can be made
//! in its place, and `git worktree move` takes one elsewhere. So the workspace's
//! id is written into Git's own folder of the worktree
//! (`<repository>/worktrees/<name>/ckpt-id`), and below it the store. Git does
//! not look at it, leaves it where it is when the worktree moves, and deletes it
//! with the worktree; `git clean -fdx` does not reach it, as it does the marker
//! in the tree.
//!
//! A worktree without an id is the workspace of its path only while its marker
//! says so too, and no id was ever written for that workspace: that is how one
//! that an older ckpt registered, or that `ws new` made, gets its id. Any other
//! is a new one.

use super::*;

use crate::register::gitio::read_small;
use crate::saved::load_manifest;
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
    /// The save before the last one, when the last one has not all of its files:
    /// it can have been made while the worktree was being deleted.
    pub fuller_save: Option<String>,
}

impl WorktreeInfo {
    pub(super) fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("git_dir", records::opt(&self.git_dir)),
            ("removed_at", records::opt(&self.removed_at)),
            ("fuller_save", records::opt(&self.fuller_save)),
        ]))
    }

    pub(super) fn from_json(value: &JsonValue) -> Option<WorktreeInfo> {
        let o = value.as_object()?;
        let text = |key: &str| o.get(key).and_then(JsonValue::as_str).map(str::to_owned);
        Some(WorktreeInfo {
            git_dir: text("git_dir"),
            removed_at: text("removed_at"),
            fuller_save: text("fuller_save"),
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
    /// The store that has the workspace of that id.
    pub store: Option<PathBuf>,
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
        let common = checkpoint_fs::ntfs::real_path(&named.join(common.trim())).ok()?;
        let git_dir = crate::restore::git::registration_of(&dotgit, &common)?;
        Some((git_dir, common))
    };
    let Some((git_dir, common)) = found() else {
        return Ok(None);
    };
    let named = read_id(&git_dir).map_err(|why| {
        refusal(
            "ws/cannot-tell",
            format!(
                "which workspace {} is cannot be told: {why}",
                tree.display()
            ),
            detail([("path", JsonValue::from(tree.to_string_lossy().as_ref()))]),
        )
    })?;
    let (id, store) = named.map_or((None, None), |(id, store)| (Some(id), store));
    Ok(Some(Linked {
        dotgit,
        git_dir,
        common,
        id,
        store,
    }))
}

/// The id that Git's folder `git_dir` of a worktree has, and the store it names.
fn read_id(git_dir: &Path) -> Result<Option<(String, Option<PathBuf>)>, String> {
    let Some(text) = read_small(&git_dir.join(ID_FILE))? else {
        return Ok(None);
    };
    let mut lines = text.lines().map(str::to_owned);
    let id = lines.next();
    let id = id.filter(|id| is_record_file(&format!("{id}.json")).is_some());
    Ok(id.map(|id| (id, lines.next().map(PathBuf::from))))
}

/// Every id in the repository's folders of its worktrees, with its folder.
/// `Err`: one could not be read.
pub(crate) fn ids_of(common: &Path) -> Result<BTreeMap<String, PathBuf>, String> {
    let folders = common.join("worktrees");
    let names = crate::staging::listed(&folders).map_err(|err| err.to_string())?;
    let mut ids = BTreeMap::new();
    for name in names.unwrap_or_default() {
        let folder = folders.join(name);
        if let Some((id, _)) = read_id(&folder)? {
            ids.insert(id, folder);
        }
    }
    Ok(ids)
}

impl Linked {
    /// Git's folder of the worktree of this repository that has the id
    /// `workspace_id`, and where Git has that worktree now.
    pub(super) fn worktree_of(
        &self,
        workspace_id: &str,
    ) -> Result<Option<(String, String)>, CheckpointError> {
        let found = || {
            let Some(folder) = ids_of(&self.common)?.remove(workspace_id) else {
                return Ok(None);
            };
            let dotgit = read_small(&folder.join("gitdir"))?;
            let dotgit = dotgit.ok_or("Git's folder of it has no gitdir file")?;
            // Relative to that folder, where Git was told to write it so.
            let dotgit = checkpoint_fs::lexical_resolve(&folder.join(dotgit.trim()));
            let tree = dotgit.parent().and_then(Path::to_str);
            let tree = tree.ok_or("where it is now is no path that can be written down")?;
            Ok(Some((
                folder.to_string_lossy().into_owned(),
                tree.to_owned(),
            )))
        };
        found().map_err(|why: String| {
            refusal(
                "ws/cannot-tell",
                format!("where Git has the worktree of {workspace_id} cannot be told: {why}"),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )
        })
    }

    /// Is `record` known to be this worktree?
    pub(crate) fn is_known_as(&self, record: &Record) -> bool {
        self.id.as_deref() == Some(&record.workspace_id) && self.is_folder_of(record)
    }

    fn is_folder_of(&self, record: &Record) -> bool {
        let known = record.worktree.as_ref().and_then(|w| w.git_dir.as_deref());
        known.is_some_and(|known| checkpoint_fs::ntfs::same_path(Path::new(known), &self.git_dir))
    }

    /// Give the worktree the id of `record`, which says so from now on. The id
    /// first: a record that says there is one, where none is, reads as a
    /// worktree that is gone.
    pub(super) fn identify(
        &self,
        record: &mut Record,
        store: &Path,
    ) -> Result<(), CheckpointError> {
        let named = self.store.as_deref() == Some(store);
        if !named || self.id.as_deref() != Some(&record.workspace_id) {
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
            let text = format!("{}\n{}\n", record.workspace_id, store.display());
            dir.durable_write(ID_FILE, text.as_bytes(), PublishOptions::DURABLE)?;
        }
        record.worktree = Some(WorktreeInfo {
            git_dir: Some(self.git_dir.to_string_lossy().into_owned()),
            ..WorktreeInfo::default()
        });
        Ok(())
    }
}

/// Was an id ever written for `record`?
pub(crate) fn had_id(record: &Record) -> bool {
    record
        .worktree
        .as_ref()
        .is_some_and(|w| w.git_dir.is_some())
}

impl Registry {
    /// `record` is [`STATE_REMOVED`] from now on: the caller has seen that Git no
    /// longer has its worktree, holds the store lock, and writes it.
    pub(crate) fn set_removed(&self, record: &mut Record) {
        let head = crate::reclaim::head_name(&record.workspace_id).to_owned();
        let reader = StoreReader::new(&self.store);
        // A save that was stopped before the record had its head.
        if record.rescue_head.is_none() && reader.heads.exists(&head).unwrap_or(true) {
            record.rescue_head = Some(head);
        }
        let fuller = fuller_save(&reader, record);
        let known = record.worktree.take().unwrap_or_default();
        record.state = STATE_REMOVED.to_string();
        record.worktree = Some(WorktreeInfo {
            removed_at: Some(now_iso()),
            fuller_save: fuller,
            ..known
        });
    }
}

/// The save before the last one of `record`, when it has files that the last one
/// has not. Also when that cannot be read.
fn fuller_save(reader: &StoreReader, record: &Record) -> Option<String> {
    let last = reader
        .resolve(Some(record.rescue_head.as_deref()?))
        .ok()?
        .id;
    // The first save of a workspace can have one of another head before it.
    if record.base_checkpoint.as_deref() == Some(&last) {
        return None;
    }
    let read = reader
        .records
        .read(&checkpoint_format::RecordId::new(&last).ok()?);
    let before = read.ok()?.parents()?.first()?.as_str()?.to_owned();
    let Ok(now) = load_manifest(reader, &last) else {
        return Some(before);
    };
    let now: BTreeSet<&str> = now.entries().iter().map(|entry| entry.path()).collect();
    let then = load_manifest(reader, &before).ok()?;
    let lost = then.entries().iter().any(|e| !now.contains(e.path()));
    lost.then_some(before)
}

//! Whose workspace a record is.
//!
//! Records have absolute paths, so the records in a copy of a project
//! (`cp -a proj copy`, or a copied `.checkpoints`) name the trees, the trash,
//! the containers and the repository of the project that was copied. Every verb
//! that changes a workspace or runs in one asks here first, and once more under
//! the store lock (HAZARDS H199).
//!
//! What tells them apart is the store that the workspace was made for: the
//! marker in its tree names it, wherever that tree is now (in place, in the
//! trash, in the container of a restore), and so does the record itself, for
//! when there is no tree. A store is compared by the directory it is, never by
//! how its path is spelled.
//!
//! Only files are read: Git is not asked, so a repository that it refuses to read
//! locks nobody out. A workspace that cannot be told is its owner's to name with
//! `ws adopt`, in every state ([`Registry::claim`]).

use super::*;

use checkpoint_fs::ntfs::{real_path, same_path};

/// Whose workspace a record of this store is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// This project's: made here, or the project was moved here since (the
    /// store it was made for is not there any more, or does not know it).
    Ours,
    /// The project's whose store is this one, which is there and has the
    /// workspace's record.
    Another(PathBuf),
    /// It was made for this store, or may have been, and whether that is there
    /// could not be found out.
    Unknown { store: Option<PathBuf>, why: String },
}

/// What one store that is named for a workspace is to the store that asks.
enum Named {
    This,
    Another,
    /// It is not there, or has no record of the workspace.
    Gone,
    Unknown(String),
}

/// Do both paths lead to one directory? `None`: they have one device and inode
/// number, and that cannot be told.
///
/// The number alone is no proof on Linux: overlayfs without `xino` can give one
/// to two directories, and a deletion may rest on the answer. A directory that has
/// two real paths is reached through two mounts (a bind mount), and the mount table
/// leads both to one place. macOS and Windows number every directory of a volume
/// once.
pub(crate) fn same_directory(a: &Path, b: &Path) -> Option<bool> {
    if same_path(a, b) {
        return Some(true);
    }
    let (Ok(one), Ok(other)) = (PlatformRootedDir::open(a), PlatformRootedDir::open(b)) else {
        return Some(false);
    };
    if one.identity() != other.identity() {
        return Some(false);
    }
    #[cfg(target_os = "linux")]
    {
        let (a, b) = (real_path(a).ok()?, real_path(b).ok()?);
        // (A folder of ext4 can be one that folds case.)
        if a.as_os_str().eq_ignore_ascii_case(b.as_os_str()) {
            return Some(true);
        }
        let mounts = (one.mount_id().ok()??, other.mount_id().ok()??);
        let table = std::fs::read("/proc/self/mountinfo").ok()?;
        one_place(&table, (mounts.0, &a), (mounts.1, &b))
    }
    #[cfg(not(target_os = "linux"))]
    Some(true)
}

/// Are these two real paths, each with the mount it goes through, one directory?
#[cfg(target_os = "linux")]
fn one_place(table: &[u8], a: (u64, &Path), b: (u64, &Path)) -> Option<bool> {
    let place = |(mount, path)| checkpoint_fs::mounts::place_in(table, mount, path);
    Some(place(a)? == place(b)?)
}

fn absent(err: &std::io::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    matches!(err.kind(), NotFound | NotADirectory)
}

/// The store that the marker in the tree `tree` names, when it is a marker of
/// one of the workspaces `ids`. `Ok(None)`: no tree, no marker, another
/// workspace's, or one that names no store.
fn named_by_marker(tree: &Path, ids: &[&str]) -> Result<Option<PathBuf>, CheckpointError> {
    if std::fs::symlink_metadata(tree).is_err_and(|err| absent(&err)) {
        return Ok(None);
    }
    let dir = match PlatformRootedDir::open(tree) {
        Ok(dir) => dir,
        Err(err) if err.code == "ENOENT" || err.code == "ENOTDIR" => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(marker_store(&dir)?
        .filter(|(marker, _)| ids.contains(&marker.workspace_id.as_str()))
        .and_then(|(_, store)| store))
}

/// The marker in the open tree `dir`, and the store it names.
pub(super) fn marker_store(
    dir: &PlatformRootedDir,
) -> Result<Option<(Marker, Option<PathBuf>)>, CheckpointError> {
    let Some(bytes) = dir.read_file_bounded(MARKER_FILE, MARKER_BUDGET)? else {
        return Ok(None);
    };
    let store = || {
        let value = parse_json_bytes(&bytes).ok()?;
        let store = PathBuf::from(value.as_object()?.get("store")?.as_str()?);
        // One of another system (WSL and Windows) says nothing here.
        store.is_absolute().then_some(store)
    };
    Ok(Marker::parse(&bytes).map(|marker| (marker, store())))
}

/// Every place where the tree of `record` can be.
fn trees(record: &Record) -> Vec<PathBuf> {
    let mut trees = vec![PathBuf::from(&record.path)];
    if let Some(info) = &record.reclaim {
        trees.push(PathBuf::from(&info.trash_path));
    }
    if let Some(op) = record.restore.as_ref().filter(|op| op.in_progress()) {
        trees.push(PathBuf::from(&op.target));
        let containers = op.staging.iter().chain(&op.staging_left);
        trees.extend(containers.map(|path| Path::new(path).join("tree")));
    }
    if let Some(staging) = record.create.as_ref().and_then(|c| c.staging.as_ref()) {
        trees.push(Path::new(staging).join("tree"));
    }
    trees
}

/// The stores of the projects whose repository `record` is registered in: what
/// is left to ask when neither a marker nor the record names one (a record
/// that ckpt 0.1.0 wrote, with the tree gone).
fn stores_of_its_repository(record: &Record) -> Vec<PathBuf> {
    let reclaim = record.reclaim.as_ref();
    let restore = record.restore.as_ref();
    let recorded = [
        reclaim.and_then(|i| i.git.as_ref()?.common_dir.as_deref()),
        reclaim.and_then(|i| Some(i.vcs_cleanup.as_ref()?.common_dir.as_str())),
        restore.and_then(|op| {
            op.from_reclaim
                .as_ref()?
                .git
                .as_ref()?
                .common_dir
                .as_deref()
        }),
        record.create.as_ref().map(|c| c.common_dir.as_str()),
        record.recycle.as_ref().map(|r| r.common_dir.as_str()),
    ];
    let commons: BTreeSet<&Path> = recorded.into_iter().flatten().map(Path::new).collect();
    let mut projects: BTreeSet<PathBuf> = BTreeSet::new();
    for common in commons.into_iter().filter(|common| common.is_absolute()) {
        projects.extend(common.parent().map(Path::to_path_buf));
        // Its linked worktrees can be projects too.
        let worktrees = common.join("worktrees");
        let entries = crate::staging::listed(&worktrees).ok().flatten();
        for entry in entries.into_iter().flatten() {
            let gitdir = worktrees.join(entry).join("gitdir");
            let read = checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(&gitdir));
            let Ok(dotgit) = read else {
                continue;
            };
            projects.extend(Path::new(dotgit.trim_end()).parent().map(Path::to_path_buf));
        }
    }
    projects
        .into_iter()
        .map(|project| project.join(".checkpoints"))
        .filter(|store| store.is_dir())
        .collect()
}

impl Registry {
    /// This store as its markers and records name it.
    fn real(&self) -> PathBuf {
        real_path(&self.store).unwrap_or_else(|_| self.store.clone())
    }

    /// What the store `named`, which the workspace `id` was made for, is to
    /// this one.
    fn named(&self, named: &Path, id: &str) -> Named {
        let shown = named.display();
        // As text first: a path that is not UTF-8 was written down lossily.
        if same_path(
            Path::new(&*self.real().to_string_lossy()),
            Path::new(&*named.to_string_lossy()),
        ) {
            return Named::This;
        }
        match same_directory(named, &self.store) {
            Some(true) => return Named::This,
            Some(false) => {}
            None => {
                return Named::Unknown(format!(
                    "{shown} and this project's store have the same number on their disk, and the \
                     system does not say whether they are one folder"
                ))
            }
        }
        match std::fs::metadata(named) {
            Ok(meta) if !meta.is_dir() => return Named::Gone,
            Ok(_) => {}
            Err(err) if !absent(&err) => {
                return Named::Unknown(format!("{shown} cannot be looked at ({err})"))
            }
            Err(_)
                if named
                    .to_string_lossy()
                    .contains(char::REPLACEMENT_CHARACTER) =>
            {
                return Named::Unknown(format!(
                    "its path is not UTF-8 and was written down as {shown}"
                ))
            }
            Err(_) => {
                return match not_attached(named) {
                    Some(why) => Named::Unknown(why),
                    None => Named::Gone,
                }
            }
        }
        // Whether the record can be read does not matter: it has one.
        let has = PlatformRootedDir::open(named).and_then(|dir| dir.metadata(&Self::rel(id)));
        match has {
            Ok(Some(_)) => Named::Another,
            Ok(None) => Named::Gone,
            Err(err) if err.code == "ENOENT" || err.code == "ENOTDIR" => Named::Gone,
            Err(err) => Named::Unknown(format!("{shown} cannot be read ({})", err.message)),
        }
    }

    /// Whose workspace is `record`, a record of this store? Writes nothing.
    ///
    /// A marker that is there is believed before the record, which a project
    /// takes with it when it is copied. A store that is gone says that the
    /// project was moved, so what is asked next decides, and with nothing left
    /// to ask the workspace is this project's.
    pub fn owner(&self, record: &Record) -> Owner {
        let mut ids = vec![record.workspace_id.as_str()];
        ids.extend(record.recycle.as_ref().map(|r| r.into_id.as_str()));
        let mut unknown: Option<(Option<PathBuf>, String)> = None;
        let mut named_at_all = false;
        let mut another = None;
        for tree in trees(record) {
            match named_by_marker(&tree, &ids) {
                Ok(None) => {}
                Err(err) => {
                    let why = format!(
                        "the marker in {} cannot be read ({})",
                        tree.display(),
                        err.message
                    );
                    unknown.get_or_insert((None, why));
                }
                Ok(Some(store)) => {
                    named_at_all = true;
                    match self.named(&store, &record.workspace_id) {
                        Named::This => return Owner::Ours,
                        Named::Another => another = another.or(Some(store)),
                        Named::Gone => {}
                        Named::Unknown(why) => unknown = Some((Some(store), why)),
                    }
                }
            }
        }
        if let Some(store) = another {
            return Owner::Another(store);
        }
        let begun_by = record.create.as_ref().and_then(|c| c.store.as_deref());
        let recorded = [record.store.as_deref(), begun_by];
        for store in recorded.into_iter().flatten().map(PathBuf::from) {
            if !store.is_absolute() {
                continue;
            }
            named_at_all = true;
            match self.named(&store, &record.workspace_id) {
                // Also where the marker names one that cannot be looked at: the
                // record has this one's name from a time when that was settled,
                // or from its owner ([`Self::claim`]).
                Named::This => return Owner::Ours,
                Named::Gone => {}
                Named::Another => return Owner::Another(store),
                Named::Unknown(why) => unknown = Some((Some(store), why)),
            }
        }
        if let Some((store, why)) = unknown {
            return Owner::Unknown { store, why };
        }
        if named_at_all {
            return Owner::Ours;
        }
        self.by_its_repository(record)
    }

    /// [`Self::owner`] of a record that no store is named for.
    fn by_its_repository(&self, record: &Record) -> Owner {
        let (mut here, mut other) = (false, None);
        for store in stores_of_its_repository(record) {
            match self.named(&store, &record.workspace_id) {
                Named::This => here = true,
                Named::Another => other = other.or(Some(store)),
                Named::Gone | Named::Unknown(_) => {}
            }
        }
        match other {
            None => Owner::Ours,
            Some(store) if !here => Owner::Another(store),
            Some(store) => {
                let why = format!(
                    "{} has a record of it too, both are projects of its repository, and an \
                     older ckpt did not write down whose it is",
                    store.display()
                );
                Owner::Unknown {
                    store: Some(store),
                    why,
                }
            }
        }
    }

    /// The store of the project that `record` is a workspace of, when that is
    /// not this one's.
    pub fn other_store(&self, record: &Record) -> Option<PathBuf> {
        match self.owner(record) {
            Owner::Another(store) => Some(store),
            Owner::Ours | Owner::Unknown { .. } => None,
        }
    }

    /// For what changes the workspace `record` or runs in it: refuse
    /// `ws/other-store` when it is another project's.
    pub fn refuse_anothers(&self, record: &Record) -> Result<(), CheckpointError> {
        match self.owner(record) {
            Owner::Another(store) => Err(self.anothers(record, &store)),
            Owner::Ours | Owner::Unknown { .. } => Ok(()),
        }
    }

    /// For what deletes: [`Self::refuse_anothers`], and `ws/cannot-tell` when
    /// whose workspace it is cannot be told.
    pub fn refuse_unless_ours(&self, record: &Record) -> Result<(), CheckpointError> {
        match self.owner(record) {
            Owner::Ours => Ok(()),
            Owner::Another(store) => Err(self.anothers(record, &store)),
            Owner::Unknown { store, why } => Err(self.cannot_tell_whose(record, store, &why)),
        }
    }

    /// For `ws new --continue` and `--abandon` of the run that made `record`.
    /// What it deletes is ckpt's own, half made, so one that cannot be told is
    /// let through: both can make or end it again. Windows asks more, and drops
    /// the record of a copy: `create::windows::reach`.
    pub(crate) fn may_end_its_new(&self, record: Option<&Record>) -> Result<(), CheckpointError> {
        match record {
            Some(record) if cfg!(not(windows)) => self.refuse_anothers(record),
            _ => Ok(()),
        }
    }

    /// `ws adopt` of `path`, where a workspace is that no folder can be adopted
    /// for (it is being reclaimed, restored or recycled), and whose it is cannot be
    /// told: the owner says that it is this project's. Its record says so from now
    /// on, and nothing else is changed. `None`: there is no such workspace.
    pub fn claim(&self, path: &Path) -> Result<Option<AdoptOutcome>, CheckpointError> {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let stopped = |record: &Record| {
            record.state != STATE_READY
                && !is_history(&record.state)
                && (record.state != STATE_CREATING || record.recycled_from.is_some())
                && same_path(Path::new(&record.path), &path)
                && matches!(self.owner(record), Owner::Unknown { .. })
        };
        let mut claimed = None;
        for record in self.list()?.records.into_iter().filter(stopped) {
            let (record, ()) = self.update("ws-adopt", &record.workspace_id, |record| {
                self.name_store(record);
                Ok(())
            })?;
            claimed = claimed.or(Some(record));
        }
        Ok(claimed.map(|record| AdoptOutcome {
            record,
            kind: AdoptKind::Claimed,
            git_excluded: None,
            named_streams: None,
            changeable_by: None,
        }))
    }

    /// The folder `tree` has `marker`, which names the store `named`. Refuse
    /// to take it from the project of that store, where it is a workspace. A
    /// copy of the workspace's folder is nobody's.
    pub(super) fn refuse_anothers_tree(
        &self,
        marker: &Marker,
        named: &Path,
        tree: &str,
    ) -> Result<(), CheckpointError> {
        let Named::Another = self.named(named, &marker.workspace_id) else {
            return Ok(());
        };
        let theirs = Registry::open(named).list().ok().and_then(|listing| {
            let mut records = listing.records.into_iter();
            records.find(|r| r.workspace_id == marker.workspace_id)
        });
        let copied = |r: &Record| {
            is_history(&r.state)
                || (!same_path(Path::new(&r.path), Path::new(tree)) && liveness(r).is_ok())
        };
        if theirs.as_ref().is_some_and(copied) {
            return Ok(());
        }
        Err(refusal(
            "ws/other-store",
            format!(
                "{tree} is the workspace {} of another project, whose store {} is there and has \
                 it. Nothing was changed",
                theirs.map_or_else(|| marker.workspace_id.clone(), |r| r.name),
                named.display()
            ),
            detail([
                ("path", JsonValue::from(tree)),
                (
                    "workspace_id",
                    JsonValue::from(marker.workspace_id.as_str()),
                ),
                ("store", JsonValue::from(named.to_string_lossy().as_ref())),
            ]),
        ))
    }

    /// The last look, under the store lock and before the first change:
    /// [`Self::refuse_anothers`], and the record names its store from here on.
    /// One that cannot be told keeps the store that could not be looked at.
    pub(crate) fn settle_owner(&self, record: &mut Record) -> Result<(), CheckpointError> {
        match self.owner(record) {
            Owner::Another(store) => return Err(self.anothers(record, &store)),
            Owner::Ours => self.name_store(record),
            Owner::Unknown { store, .. } => {
                if let Some(store) = store {
                    record.store = Some(store.to_string_lossy().into_owned());
                }
            }
        }
        Ok(())
    }

    /// `record` is this store's, and says so.
    pub(super) fn name_store(&self, record: &mut Record) {
        record.store = Some(self.real().to_string_lossy().into_owned());
    }

    fn anothers(&self, record: &Record, store: &Path) -> CheckpointError {
        use crate::reclaim::advice;
        let name = &record.name;
        let shown = store.display();
        let files = record
            .rescue_head
            .as_deref()
            .filter(|_| is_history(&record.state) || record.state == STATE_RESTORING)
            .map(|head| {
                use checkpoint_reconcile::restore_command::preview_in_store_empty_dir;
                let back = preview_in_store_empty_dir(&self.store, head);
                format!(" Its saved files can be had from this store too: {back}")
            })
            .unwrap_or_default();
        refusal(
            "ws/other-store",
            format!(
                "{name} is a workspace of another project, whose store {shown} is there and has \
                 it: this project is a copy of that one, or its store is. Nothing was changed. \
                 Work on {name} from that project (or with {}). Here, make a workspace of this \
                 project's own with `ckpt ws new` and another name.{files}",
                advice::code(&format!(
                    "--store={}",
                    advice::quoted(&store.to_string_lossy())
                )),
            ),
            detail([
                (
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                ),
                ("path", JsonValue::from(record.path.as_str())),
                ("store", JsonValue::from(store.to_string_lossy().as_ref())),
            ]),
        )
    }

    fn cannot_tell_whose(
        &self,
        record: &Record,
        store: Option<PathBuf>,
        why: &str,
    ) -> CheckpointError {
        use crate::reclaim::advice;
        let way = if record.state != STATE_READY || store.is_some() {
            format!(
                " If this project is the one it was made in, moved here since, {} says so, and \
                 this goes on",
                advice::adopt_command(&self.store, &record.path)
            )
        } else {
            String::new()
        };
        refusal(
            "ws/cannot-tell",
            format!(
                "whether {} is this project's workspace cannot be told: {why}. If this project is \
                 a copy, it is the other one's, and to delete it here would take it from there. \
                 Nothing was changed. Make that readable (attach its disk, say) and run this \
                 again.{way}",
                record.name
            ),
            detail([
                (
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                ),
                (
                    "store",
                    store.map_or(JsonValue::Null, |store| {
                        JsonValue::from(store.to_string_lossy().as_ref())
                    }),
                ),
            ]),
        )
    }
}

/// `path` is not there. Is that because the disk it was on is not attached?
/// Then why that is thought.
#[cfg(windows)]
fn not_attached(path: &Path) -> Option<String> {
    let root = path.ancestors().last()?;
    std::fs::metadata(root).is_err().then(|| {
        format!(
            "{} is not there, nor is the drive or share it was on",
            path.display()
        )
    })
}

/// See the Windows definition. Where disks are attached, a folder that is
/// missing at the level of the disk says nothing about the folder; and a file
/// system that `/etc/fstab` has may just not be mounted now.
#[cfg(not(windows))]
fn not_attached(path: &Path) -> Option<String> {
    let there = path.ancestors().find(|at| std::fs::metadata(at).is_ok())?;
    let said = |what: String| Some(format!("{} is not there, and {what}", path.display()));
    let mounted = mount_points();
    let places = ["/mnt", "/media", "/run/media", "/Volumes"];
    if let Some(place) = places
        .map(Path::new)
        .into_iter()
        .find(|p| path.starts_with(p))
    {
        let below = there.strip_prefix(place).ok();
        let on_a_disk = mounted
            .iter()
            .any(|at| at != place && at.starts_with(place) && there.starts_with(at));
        let empty = || std::fs::read_dir(there).is_ok_and(|mut entries| entries.next().is_none());
        let a_users = |below: &Path| place.ends_with("media") && below.components().count() < 2;
        let attached = cfg!(target_os = "macos") || on_a_disk;
        if below.is_none_or(|below| {
            below.as_os_str().is_empty() || (!attached && (a_users(below) || empty()))
        }) {
            return said(format!(
                "the disk it was on is not at {} now",
                place.display()
            ));
        }
    }
    // waits: no, there is no such file on Windows.
    let table = std::fs::read("/etc/fstab").unwrap_or_default();
    unmounted(&table, &mounted, path).and_then(|at| {
        said(format!(
            "the file system that /etc/fstab has for {} is not mounted",
            at.display()
        ))
    })
}

#[cfg(target_os = "linux")]
fn mount_points() -> Vec<PathBuf> {
    let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    checkpoint_fs::mounts::parse_mountinfo(&table).unwrap_or_default()
}

#[cfg(not(any(target_os = "linux", windows)))]
fn mount_points() -> Vec<PathBuf> {
    Vec::new()
}

/// The mount point above `path` that `fstab` has and that is not `mounted`.
#[cfg(not(windows))]
fn unmounted(fstab: &[u8], mounted: &[PathBuf], path: &Path) -> Option<PathBuf> {
    if mounted.is_empty() {
        return None;
    }
    let points = fstab.split(|byte| *byte == b'\n').filter_map(|line| {
        let mut fields = line
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        fields.next().filter(|device| !device.starts_with(b"#"))?;
        let point = checkpoint_fs::mounts::unescape_mount_field(fields.next()?);
        Some(PathBuf::from(String::from_utf8(point).ok()?))
    });
    points
        .filter(|point| point.is_absolute() && point.parent().is_some())
        .find(|point| {
            // real-path: no, not on Windows, and the mount table has it like this.
            let real = std::fs::canonicalize(point).unwrap_or_else(|_| point.clone());
            path.starts_with(point) && !mounted.contains(point) && !mounted.contains(&real)
        })
}

#[cfg(test)]
#[path = "owner/tests.rs"]
mod tests;

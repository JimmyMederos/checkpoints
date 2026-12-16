//! What `ws adopt` asks on Windows before it makes a folder a workspace
//! (Windows parity PR 6; HAZARDS W47 to W49). `ws new` makes its folder itself and
//! knows what is in it. An adopted one can be anything, and a reclaim may
//! delete it later, so whatever that must not touch, or would refuse half way,
//! is refused here, with the folder as it was and nothing registered.
//!
//! [`admit`] looks at the place and then at every entry, without the store's
//! lock: the looks take a second for a hundred thousand files. Under the lock,
//! [`Admitted::unclaimed`] asks what another command could have changed: that
//! the folder is still that folder, and that no workspace has a claim to it.
//!
//! What the tree holds can change right after. A reclaim looks again, so this
//! is what keeps a wrong folder out, not what makes the delete safe.

use std::path::{Component, Path, PathBuf};

use checkpoint_capture::root_identity;
use checkpoint_fs::ntfs::{path_within, real_path, same_name_any_case, same_path};
use checkpoint_fs::{AdoptionSurvey, HandleIdentity, HolderOptions, Sampled, Unadmitted};

use super::*;
use crate::reclaim::{advice, quarantine_pending};
use crate::saved::{self, Loaded};

const STORE_DIR: &str = ".checkpoints";

fn no(code: &'static str, path: &Path, message: String) -> CheckpointError {
    refusal(
        code,
        format!("{message}. Nothing was registered and the folder was not changed"),
        detail([("path", JsonValue::from(path.to_string_lossy().as_ref()))]),
    )
}

/// A folder that may become a workspace.
pub(super) struct Admitted {
    identity: HandleIdentity,
    /// The entries with named data streams, which no checkpoint holds. They do
    /// not refuse: the plan of a reclaim counts them, and a stale one leaves
    /// the workspace alone. The user is told.
    pub(super) streams: Sampled<Vec<String>>,
}

/// Look at the folder `tree` (its real path), which the user wrote as `given`.
pub(super) fn admit(given: &Path, tree: &Path, store: &Path) -> Result<Admitted, CheckpointError> {
    not_a_link(given, tree, store)?;
    let project = Project::of(store, tree)?;
    project.is_not(tree)?;
    a_place_for_a_workspace(tree, store)?;
    project.holds_no_part(tree)?;
    checkpoint_fs::windows_no_bind_link_on_the_way(tree)?;
    let parent = tree.parent().unwrap_or(tree);
    only_mine_to_rename(parent)?;
    for at in [parent, tree] {
        on_a_volume_for_workspaces(at)?;
    }
    let dir = PlatformRootedDir::open(tree)?;
    let found = {
        // The step is the process's, and unit tests share theirs.
        let _step = (!cfg!(test))
            .then(|| crate::reclaim::progress_step("looking at every file and folder of the tree"));
        let theirs = |path: &str, folder: bool| not_the_trees_own(&project, tree, path, folder);
        dir.survey_for_adoption(&theirs, HolderOptions::default().workers)
    };
    nothing_a_removal_must_not_meet(tree, &found)?;
    Ok(Admitted {
        identity: dir.identity(),
        streams: found.tree.streams,
    })
}

/// The path names the folder itself. One that is a link is refused: a later
/// look at the link, and one at the folder, would be of two things. (A link
/// further up is only another way to write the path.)
fn not_a_link(given: &Path, tree: &Path, store: &Path) -> Result<(), CheckpointError> {
    let unread = |err: std::io::Error| {
        no(
            "ws/cannot-tell",
            given,
            format!(
                "whether {} is a link cannot be told ({err})",
                given.display()
            ),
        )
    };
    // Without a `\` at the end, which would lead through the link.
    let named = checkpoint_fs::lexical_resolve(&std::path::absolute(given).map_err(unread)?);
    if named.file_name().is_none() {
        return Ok(());
    }
    if std::fs::symlink_metadata(&named)
        .map_err(unread)?
        .is_symlink()
    {
        let itself = advice::adopt_command(store, &tree.to_string_lossy());
        return Err(no(
            "ws/adopt-link",
            given,
            format!(
                "{} is a link to {}. A workspace is the folder itself: {itself}",
                named.display(),
                tree.display()
            ),
        ));
    }
    Ok(())
}

/// The folders that hold a home, an installation or ckpt's own state.
fn a_place_for_a_workspace(tree: &Path, store: &Path) -> Result<(), CheckpointError> {
    let shown = tree.display();
    if matches!(
        tree.components().next(),
        Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
    ) {
        return Err(no(
            "ws/path-invalid",
            tree,
            format!(
                "{shown} can be written only in that form, which Git and most programs do not \
                 take; rename the folder"
            ),
        ));
    }
    if tree.parent().is_none() {
        return Err(no(
            "ws/adopt-drive-root",
            tree,
            format!("{shown} is the root of a drive, with everything on it"),
        ));
    }
    let homes = homes();
    if homes.is_empty() {
        return Err(no(
            "ws/cannot-tell",
            tree,
            format!(
                "your home folder cannot be told (USERPROFILE is not set), so {shown} cannot be \
                 shown not to be it"
            ),
        ));
    }
    if let Some(home) = homes.iter().find(|home| path_within(home, tree)) {
        return Err(no(
            "ws/adopt-home",
            tree,
            if same_path(home, tree) {
                format!("{shown} is your home folder")
            } else {
                format!("{shown} holds your home folder {}", home.display())
            },
        ));
    }
    let of_ckpt = tree.components().find_map(|part| match part {
        Component::Normal(name) => name.to_str().filter(|name| {
            name.get(..6)
                .is_some_and(|start| start.eq_ignore_ascii_case(".ckpt-"))
        }),
        _ => None,
    });
    if let Some(name) = of_ckpt {
        return Err(no(
            "ws/adopt-ckpt-folder",
            tree,
            format!("{shown} is in {name}, where ckpt keeps trees it is moving or deleting"),
        ));
    }
    if path_within(store, tree) {
        return Err(no(
            "ws/store-inside-tree",
            tree,
            format!(
                "the checkpoint store {} is inside {shown}: a reclaim would delete it with the \
                 workspace it is to save",
                store.display()
            ),
        ));
    }
    Ok(())
}

/// This user's home folders, by each way Windows tells them.
fn homes() -> Vec<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let mut homes: Vec<PathBuf> = ["USERPROFILE", "HOME"]
        .into_iter()
        .filter_map(var)
        .map(PathBuf::from)
        .collect();
    if let (Some(mut drive), Some(path)) = (var("HOMEDRIVE"), var("HOMEPATH")) {
        drive.push(path);
        homes.push(PathBuf::from(drive));
    }
    homes.extend(std::env::home_dir());
    homes.retain(|home| home.is_absolute() && home.parent().is_some());
    homes
        .into_iter()
        .map(|home| real_path(&home).unwrap_or(home))
        .collect()
}

/// The project whose store it is.
struct Project {
    /// The folder the store is in, when that is the project.
    dir: Option<PathBuf>,
    /// What the project's last checkpoint says of its folder, when that is not
    /// [`Self::dir`] (the store is somewhere else).
    elsewhere: Option<String>,
}

impl Project {
    fn of(store: &Path, tree: &Path) -> Result<Project, CheckpointError> {
        let dir = store
            .parent()
            .filter(|_| store.file_name().is_some_and(|name| name == STORE_DIR))
            .map(Path::to_path_buf);
        let saved = match saved::load_head(store) {
            Loaded::Ready(head) => head.root_id().map(str::to_string),
            Loaded::Answer(saved::Saved::CannotTell { reason }) if dir.is_none() => {
                return Err(no(
                    "ws/cannot-tell",
                    tree,
                    format!(
                        "which folder the store's project is in cannot be told ({reason}), so {} \
                         cannot be shown not to be it",
                        tree.display()
                    ),
                ));
            }
            Loaded::Answer(_) => None,
        };
        let elsewhere = saved.filter(|id| {
            let here = dir.as_deref().map(root_identity);
            here.as_ref() != Some(id)
        });
        Ok(Project { dir, elsewhere })
    }

    fn is_at(&self, path: &Path) -> bool {
        self.dir.as_deref().is_some_and(|dir| same_path(dir, path))
            || self
                .elsewhere
                .as_ref()
                .is_some_and(|id| *id == root_identity(path))
    }

    fn is_not(&self, tree: &Path) -> Result<(), CheckpointError> {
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
    fn holds_no_part(&self, tree: &Path) -> Result<(), CheckpointError> {
        let shown = tree.display();
        if self.holds(tree) {
            return Err(no(
                "ws/store-inside-tree",
                tree,
                format!("the project itself is inside {shown}: a reclaim would delete it too"),
            ));
        }
        let above = tree.ancestors().skip(1).find(|at| self.is_at(at));
        let own = [".git", ".jj", ".sl"]
            .iter()
            .any(|entry| std::fs::symlink_metadata(tree.join(entry)).is_ok());
        match above {
            Some(project) if !own => Err(no(
                "ws/adopt-project-folder",
                tree,
                format!(
                    "{shown} is a folder of the project {}, not a working tree of its own (it has \
                     no .git): a reclaim would take it out of the project",
                    project.display()
                ),
            )),
            _ => Ok(()),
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
fn not_the_trees_own(project: &Project, tree: &Path, path: &str, folder: bool) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let called = |what: &str| same_name_any_case(name, what);
    (folder && called(STORE_DIR))
        || (path.contains('/') && called(MARKER_FILE))
        || (folder
            && project.elsewhere.is_some()
            && project.is_at(&tree.join(path.replace('/', "\\"))))
}

/// Nobody else may move the folder away, or put another in its place.
fn only_mine_to_rename(parent: &Path) -> Result<(), CheckpointError> {
    let shown = parent.display();
    let look = format!(
        "`icacls {}` lists who may change it",
        advice::quoted(&parent.to_string_lossy())
    );
    match checkpoint_fs::windows_directory_shared_with(parent) {
        Ok(None) => Ok(()),
        Ok(Some(how)) => Err(no(
            "ws/adopt-parent-unsafe",
            parent,
            format!(
                "{shown}, the folder it is in, is {how}, so another user could put something \
                 else in the workspace's place. Move the workspace to a folder that only you \
                 control ({look})"
            ),
        )),
        Err(err) => Err(no(
            "ws/cannot-tell",
            parent,
            format!("who may change {shown}, the folder it is in, cannot be read ({err})"),
        )),
    }
}

/// [`checkpoint_fs::windows_workspace_admission`], as a refusal.
fn on_a_volume_for_workspaces(at: &Path) -> Result<(), CheckpointError> {
    let shown = at.display();
    match checkpoint_fs::windows_workspace_admission(at) {
        Ok(None) => Ok(()),
        Ok(Some(Unadmitted::Volume(what))) => Err(no(
            "ws/adopt-volume-unsupported",
            at,
            format!("{shown} is on {what}; a workspace needs a local, fixed NTFS volume"),
        )),
        Ok(Some(Unadmitted::CaseSensitive)) => Err(no(
            "ws/adopt-case-sensitive",
            at,
            format!(
                "{shown} is a case-sensitive folder, and workspaces assume NTFS's \
                 case-insensitive names (`fsutil file queryCaseSensitiveInfo {}` shows the flag)",
                advice::quoted(&at.to_string_lossy())
            ),
        )),
        Ok(Some(Unadmitted::CloudSync(how))) => Err(no(
            "ws/adopt-cloud-sync",
            at,
            format!(
                "{how}: a sync client deletes in the cloud what a reclaim removes, and downloads \
                 what a save reads. Move the folder out of OneDrive (or any other sync client) \
                 first"
            ),
        )),
        Err(err) => Err(no(
            "ws/cannot-tell",
            at,
            format!(
                "which volume {shown} is on, or whether a sync client keeps it, cannot be told \
                 ({err})"
            ),
        )),
    }
}

/// How many, and the first few, each as `one` says it.
fn some<T>(found: &Sampled<T>, one: impl Fn(&str, &T) -> String) -> String {
    let mut shown: Vec<String> = found.sample.iter().map(|(p, what)| one(p, what)).collect();
    let more = found.entries.saturating_sub(shown.len() as u64);
    if more > 0 {
        shown.push(format!("and {more} more"));
    }
    shown.join("; ")
}

fn entries(count: u64) -> String {
    format!("{count} entr{}", if count == 1 { "y" } else { "ies" })
}

fn nothing_a_removal_must_not_meet(
    tree: &Path,
    found: &AdoptionSurvey,
) -> Result<(), CheckpointError> {
    let shown = tree.display();
    if let Some((path, first)) = found.tree.refused.sample.first() {
        // As it can be pasted, and without what only a removal would say.
        let at = advice::quoted(&tree.join(path.replace('/', "\\")).to_string_lossy());
        let hint = first.detail.get("hint").and_then(JsonValue::as_str);
        let hint = hint.map(|hint| {
            let hint = hint.strip_prefix("it was not removed; ").unwrap_or(hint);
            hint.replace("<dir>", &at)
        });
        return Err(no(
            first.code,
            tree,
            format!(
                "{} of {shown} could not be removed safely by a later reclaim: {}{}",
                entries(found.tree.refused.entries),
                some(&found.tree.refused, |_, error| error.message.clone()),
                hint.map(|hint| format!(" ({hint})")).unwrap_or_default()
            ),
        ));
    }
    if found.theirs.entries > 0 {
        return Err(no(
            "ws/contains-workspace",
            tree,
            format!(
                "{shown} holds another workspace or a checkpoint store, which a reclaim would \
                 delete with it: {}",
                some(&found.theirs, |path, ()| path.to_string())
            ),
        ));
    }
    if found.foreign.entries > 0 {
        return Err(no(
            "ws/adopt-foreign-owner",
            tree,
            format!(
                "{} of {shown} belong to another account: {}. `takeown /F {} /R` makes them \
                 yours, if they are",
                entries(found.foreign.entries),
                some(&found.foreign, |path, owner| format!(
                    "{path} (owner {owner})"
                )),
                advice::quoted(&tree.to_string_lossy())
            ),
        ));
    }
    if found.tree.unread.entries > 0 {
        return Err(no(
            "ws/cannot-tell",
            tree,
            format!(
                "{} of {shown} could not be looked at: {}",
                entries(found.tree.unread.entries),
                some(&found.tree.unread, |_, error| error.message.clone())
            ),
        ));
    }
    Ok(())
}

impl Admitted {
    /// Under the store's lock: the folder is the one that was looked at, and
    /// it belongs to no other workspace, whatever its marker or its path says.
    /// (A workspace that is ready at this very path is this one.)
    pub(super) fn unclaimed(
        &self,
        registry: &Registry,
        tree: &Path,
        store: &Path,
    ) -> Result<(), CheckpointError> {
        let dir = PlatformRootedDir::open(tree)?;
        if dir.identity() != self.identity {
            return Err(no(
                "ws/busy",
                tree,
                format!(
                    "{} was replaced by another folder while it was looked at",
                    tree.display()
                ),
            ));
        }
        let bytes = dir.read_file_bounded(MARKER_FILE, MARKER_BUDGET)?;
        let marker = bytes.as_deref().and_then(Marker::parse);
        let listing = registry.list()?;
        let mut known = false;
        for record in listing.records.iter().filter(|r| !is_history(&r.state)) {
            let marked = marker.as_ref().is_some_and(|m| {
                m.workspace_id == record.workspace_id && m.marker_nonce == record.marker_nonce
            });
            known |= marked;
            claims(record, marked, tree, self.identity, registry.store())?;
        }
        let Some(marker) = marker.filter(|_| !known) else {
            return Ok(());
        };
        let damaged = listing.damaged.iter().find(|damaged| {
            Path::new(&damaged.file).file_stem() == Some(marker.workspace_id.as_ref())
        });
        if let Some(damaged) = damaged {
            return Err(no(
                "ws/cannot-tell",
                tree,
                format!(
                    "the folder's marker names the workspace {}, whose record {} cannot be read \
                     ({})",
                    marker.workspace_id, damaged.file, damaged.reason
                ),
            ));
        }
        of_another_store(&marker, bytes.as_deref().unwrap_or_default(), tree, store)
    }
}

/// The ready workspace whose registered path leads to the folder `tree` holds,
/// but is not its own path.
pub(super) fn registered_by_another_path<'a>(
    listing: &'a Listing,
    tree: &PlatformRootedDir,
) -> Option<&'a Record> {
    let mut ready = listing.records.iter().filter(|r| r.state == STATE_READY);
    ready.find(|record| {
        PlatformRootedDir::open(Path::new(&record.path))
            .is_ok_and(|dir| dir.identity() == tree.identity())
    })
}

/// Does the workspace `record` have a claim to `tree`, or to a part of it?
/// `marked`: the tree's marker names it.
fn claims(
    record: &Record,
    marked: bool,
    tree: &Path,
    identity: HandleIdentity,
    store: &Path,
) -> Result<(), CheckpointError> {
    let at = Path::new(&record.path);
    let shown = tree.display();
    let name = &record.name;
    if marked || same_path(at, tree) {
        return match record.state.as_str() {
            STATE_QUARANTINED => Err(quarantine_pending(store, record)),
            STATE_HELD => Err(no(
                "ws/stale-held",
                tree,
                format!(
                    "{shown} belongs to the workspace {name}, whose tree a stale reclaim holds; \
                     {} returns it",
                    advice::move_back_command(store, name)
                ),
            )),
            STATE_RECLAIMING => Err(reclaiming(store, record, tree, "is the tree of")),
            STATE_CREATING => Err(no(
                "ws/creating",
                tree,
                format!(
                    "{shown} belongs to the workspace {name}, which a `ws new` that was stopped \
                     is creating, and Windows cannot finish or undo that yet"
                ),
            )),
            STATE_READY if !same_path(at, tree) => moved_or_copied(record, tree),
            // `adopt_locked` goes on with the one, and refuses the other.
            STATE_READY | STATE_PRESERVED => Ok(()),
            _ => {
                let (code, why) = advice::elsewhere_only(record).unwrap_or_else(|| {
                    (
                        "ws/not-ready",
                        format!("the workspace {name} is {}", record.state),
                    )
                });
                Err(no(code, tree, format!("{shown}: {why}")))
            }
        };
    }
    if record.state == STATE_READY {
        // A workspace that is gone has nothing here.
        if liveness(record).path == PathState::Missing {
            return Ok(());
        }
        // This very folder, by another path ([`registered_by_another_path`]).
        if PlatformRootedDir::open(at).is_ok_and(|dir| dir.identity() == identity) {
            return Ok(());
        }
    }
    let target = record.restore.as_ref().map(|op| Path::new(&op.target));
    for place in [Some(at), target].into_iter().flatten() {
        if path_within(place, tree) {
            return Err(no(
                "ws/contains-workspace",
                tree,
                format!(
                    "the workspace {name} ({}) is inside {shown}: a reclaim would delete it too",
                    place.display()
                ),
            ));
        }
        if path_within(tree, place) && record.state == STATE_RECLAIMING {
            return Err(reclaiming(store, record, tree, "is inside the tree of"));
        }
        if path_within(tree, place) {
            return Err(no(
                "ws/inside-workspace",
                tree,
                format!(
                    "{shown} is inside the workspace {name} ({}), which holds and saves it already",
                    place.display()
                ),
            ));
        }
    }
    Ok(())
}

fn reclaiming(store: &Path, record: &Record, tree: &Path, is: &str) -> CheckpointError {
    no(
        "ws/reclaiming",
        tree,
        format!(
            "{} {is} the workspace {}, which is being reclaimed; {} finishes that",
            tree.display(),
            record.name,
            advice::named_command(store, &record.name, "--yes")
        ),
    )
}

/// The marker names a ready workspace with another path: the tree was moved
/// here when that path is gone, and copied when the workspace still stands.
/// When neither can be told, nothing is.
fn moved_or_copied(record: &Record, tree: &Path) -> Result<(), CheckpointError> {
    let live = liveness(record);
    let why = match (&live.path, &live.marker) {
        (PathState::Unreadable(why), _) | (_, MarkerState::Unreadable(why)) => why,
        _ => return Ok(()),
    };
    Err(no(
        "ws/cannot-tell",
        tree,
        format!(
            "{} has the marker of the workspace {}, and whether that still stands at {} cannot \
             be told ({why})",
            tree.display(),
            record.name,
            record.path
        ),
    ))
}

/// A marker that no record of this store is for. Written by an adopt that was
/// killed before its record, it is nobody's. Another store's workspace is not
/// to be taken from it.
fn of_another_store(
    marker: &Marker,
    bytes: &[u8],
    tree: &Path,
    store: &Path,
) -> Result<(), CheckpointError> {
    let named = parse_json_bytes(bytes).ok().and_then(|value| {
        let store = value.as_object()?.get("store")?.as_str()?;
        Some(PathBuf::from(store))
    });
    let shown = tree.display();
    let remove = format!(
        "`Remove-Item -LiteralPath {}`",
        advice::quoted(&tree.join(MARKER_FILE).to_string_lossy())
    );
    let gone = |why: String| {
        no(
            "ws/other-store",
            tree,
            format!(
                "{shown} is marked as the workspace {} of another store, {why}. If that store is \
                 gone for good, remove the marker ({remove}) and adopt the folder again",
                marker.workspace_id
            ),
        )
    };
    let Some(other) = named.filter(|other| other.is_absolute()) else {
        return Err(gone("which the marker does not name".to_string()));
    };
    let real = real_path(&other)
        .map_err(|err| gone(format!("{}, which cannot be read ({err})", other.display())))?;
    if same_path(&real, store) {
        return Ok(());
    }
    let listing = Registry::open(&real).list().map_err(|err| {
        gone(format!(
            "{}, which cannot be read ({})",
            real.display(),
            err.message
        ))
    })?;
    let record = listing.records.iter().find(|r| {
        !is_history(&r.state)
            && r.workspace_id == marker.workspace_id
            && r.marker_nonce == marker.marker_nonce
    });
    match record {
        None if listing.damaged.is_empty() => Ok(()),
        None => Err(gone(format!(
            "{}, whose registry has a record that cannot be read",
            real.display()
        ))),
        // The folder is a copy of it, which the workspace does not need.
        Some(record) if liveness(record).is_ok() && !same_path(Path::new(&record.path), tree) => {
            Ok(())
        }
        Some(record) => Err(no(
            "ws/other-store",
            tree,
            format!(
                "{shown} is the workspace {} of another store, {}",
                record.name,
                real.display()
            ),
        )),
    }
}

/// The marker could not be put in its place: say what stands there.
pub(super) fn unmarked(tree: &Path, mut error: CheckpointError) -> CheckpointError {
    let of = |key: &str| error.detail.get(key).and_then(JsonValue::as_str);
    if error.code == "EACCES" && of("path") == Some(MARKER_FILE) && of("op") == Some("rename") {
        let marker = tree.join(MARKER_FILE);
        let read_only =
            std::fs::symlink_metadata(&marker).is_ok_and(|meta| meta.permissions().readonly());
        error.message = format!(
            "the marker {} could not be replaced: {}. Nothing was registered and the folder was \
             not changed",
            marker.display(),
            if read_only {
                format!(
                    "it is read-only, which `attrib -R {}` takes off",
                    advice::quoted(&marker.to_string_lossy())
                )
            } else {
                "another program has it open, or you may not change it".to_string()
            }
        );
    }
    error
}

/// The record of a new workspace could not be written, and its marker `wrote`
/// was: put back what was there `before`, unless the record is there after all.
pub(super) fn put_back(
    registry: &Registry,
    tree: &PlatformRootedDir,
    record: &Record,
    wrote: &[u8],
    before: Option<Vec<u8>>,
    mut error: CheckpointError,
) -> CheckpointError {
    let done = checkpoint_fs::wait_limit::with_reserve(|| {
        let listing = registry.list()?;
        if listing
            .records
            .iter()
            .any(|r| r.workspace_id == record.workspace_id)
        {
            return Ok(false);
        }
        if tree
            .read_file_bounded(MARKER_FILE, MARKER_BUDGET)?
            .as_deref()
            == Some(wrote)
        {
            match before {
                Some(bytes) => {
                    tree.durable_write(MARKER_FILE, &bytes, PublishOptions::DURABLE)?;
                }
                None => tree.remove_entry(MARKER_FILE)?,
            }
        }
        Ok::<bool, CheckpointError>(true)
    });
    error.message = match done {
        Ok(true) => format!(
            "{}. Nothing was registered, and the folder's marker is as it was",
            error.message
        ),
        Ok(false) => format!(
            "{}. The registry has the workspace all the same: run the command again",
            error.message
        ),
        Err(left) => format!(
            "{}. Nothing was registered, and {MARKER_FILE} could not be taken out of the folder \
             again ({}). It does no harm: the next `ws adopt` replaces it",
            error.message, left.message
        ),
    };
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_and_a_home_are_no_workspace_however_they_are_written() {
        let store = Path::new(r"Z:\elsewhere\.checkpoints");
        let code = |tree: &Path| a_place_for_a_workspace(tree, store).map_err(|e| e.code);
        assert_eq!(code(Path::new(r"Z:\")), Err("ws/adopt-drive-root"));
        let home = homes().into_iter().next().unwrap();
        let upper = PathBuf::from(home.to_str().unwrap().to_uppercase());
        for at in [home.as_path(), &upper, home.parent().unwrap()] {
            let found = code(at);
            assert!(
                matches!(found, Err("ws/adopt-home" | "ws/adopt-drive-root")),
                "{at:?}: {found:?}"
            );
        }
        assert_eq!(code(&home.join("work").join("tree")), Ok(()));
        assert_eq!(
            code(Path::new(r"Z:\elsewhere")),
            Err("ws/store-inside-tree")
        );
        assert_eq!(code(Path::new(r"\\?\Z:\odd.")), Err("ws/path-invalid"));
        let trash = Path::new(r"Z:\w")
            .join(crate::reclaim::TRASH_DIR)
            .join("0123");
        for at in [&trash, Path::new(r"Z:\w\.CKPT-wsnew-ws-1-2\tree")] {
            assert_eq!(code(at), Err("ws/adopt-ckpt-folder"), "{at:?}");
        }
    }
}

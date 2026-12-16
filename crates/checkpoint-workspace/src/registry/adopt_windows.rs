//! What `ws adopt` asks on Windows before it makes a folder a workspace
//! (Windows parity PR 6; HAZARDS W47 to W49). `ws new` makes its folder itself and
//! knows what is in it. An adopted one can be anything, and a reclaim may
//! delete it later, so whatever that must not touch, or would refuse half way,
//! is refused here, with the folder as it was and nothing registered.
//!
//! [`admit`] looks at the place and then at every entry, without the store's
//! lock: the looks take a second for a hundred thousand files. Under the lock,
//! [`Admitted::unclaimed`] asks what another command could have changed: that
//! the folder is still that folder, at that path, and that no workspace has a
//! claim to it. The folder stays open from there until its record is written
//! ([`mark`]).
//!
//! What the tree holds can change right after. A reclaim looks again, so this
//! is what keeps a wrong folder out, not what makes the delete safe. For the
//! same reason an entry that goes away while the tree is walked is no error: a
//! build that is running removes files all the time, and what is gone needs no
//! look. One that comes after the walk passed is the reclaim's to find.

use std::path::{Component, Path, PathBuf};

use checkpoint_fs::ntfs::{path_within, real_path, same_name_any_case, same_path};
use checkpoint_fs::{
    AdoptionSurvey, HandleIdentity, HolderOptions, Sampled, SystemFolders, Unadmitted,
};

use super::adopt::HeldTree;
use super::*;
use crate::reclaim::{advice, quarantine_pending};

mod claims;
mod mark;
mod place;
mod project;

pub(crate) use claims::resolved;
pub(super) use mark::{mark, record, Held};

use place::{a_place_for_a_workspace, not_a_volume, system_folders};
use project::{no_submodule, not_the_trees_own, Project};

/// What every refusal of an adoption ends with.
const UNCHANGED: &str = ". Nothing was registered and the folder was not changed";

fn no(code: &'static str, path: &Path, message: String) -> CheckpointError {
    refusal(
        code,
        format!("{message}{UNCHANGED}"),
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
    /// The accounts that may change what is in the folder, besides this user,
    /// the administrators and the system. They do not refuse either: every
    /// account of the computer may, in a folder of a second drive as Windows
    /// makes one. The user is told.
    pub(super) changeable_by: Vec<String>,
}

/// Look at the folder `tree` (its real path), which the user wrote as `given`.
pub(super) fn admit(given: &Path, tree: &Path, store: &Path) -> Result<Admitted, CheckpointError> {
    not_a_volume(tree)?;
    not_a_link(given, tree, store)?;
    let project = Project::of(store, tree)?;
    project.is_not(tree)?;
    a_place_for_a_workspace(tree, store, &system_folders(tree)?)?;
    project.holds_no_part(tree)?;
    no_submodule(tree)?;
    checkpoint_fs::windows_no_bind_link_on_the_way(tree)?;
    let parent = tree.parent().unwrap_or(tree);
    only_mine_to_rename(parent)?;
    for at in [parent, tree] {
        on_a_volume_for_workspaces(at)?;
    }
    let changeable_by = checkpoint_fs::windows_directory_changeable_by(tree).map_err(|err| {
        no(
            "ws/cannot-tell",
            tree,
            format!("who may change {} cannot be read ({err})", tree.display()),
        )
    })?;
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
        changeable_by,
    })
}

/// May `ws restore` make a tree at `at`, where nothing is? Asked of the place
/// alone, as [`admit`] asks it of a folder: not of the system's, a home, ckpt's
/// own, around the store or the project. `was_here`: the workspace was at this
/// very path, so it needs no proof that the project is elsewhere.
/// `has_git`: the tree gets a `.git` of its own, so a folder of the project may
/// hold it.
pub(crate) fn a_place_for_a_restore(
    at: &Path,
    store: &Path,
    was_here: bool,
    has_git: bool,
) -> Result<(), CheckpointError> {
    let asked = || {
        a_place_for_a_workspace(at, store, &system_folders(at)?)?;
        let project = match Project::of(store, at) {
            Ok(project) => project,
            Err(_) if was_here => return Ok(()),
            Err(err) => return Err(err),
        };
        project.is_not(at)?;
        project.is_not_in(at)?;
        if was_here || has_git {
            return Ok(());
        }
        project.has_no_folder(at)
    };
    asked().map_err(|mut err: CheckpointError| {
        if let Some(message) = err.message.strip_suffix(UNCHANGED) {
            err.message = message.to_string();
        }
        err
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

/// Nobody else may move the folder away, or put another in its place.
fn only_mine_to_rename(parent: &Path) -> Result<(), CheckpointError> {
    let shown = parent.display();
    let look = format!(
        "{} lists who may change it",
        advice::code(&format!(
            "icacls {}",
            advice::quoted(&parent.to_string_lossy())
        ))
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

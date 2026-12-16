//! What `ws new` asks on Windows besides what it asks everywhere, when it goes
//! on with a run that stopped, or lets go of one (Windows parity PR 8).
//!
//! - **The place** ([`check_place`]): the folder the tree goes into is the one
//!   this run began in, may still hold a workspace, and nothing is at the
//!   target. Asked before Git hears of the place and before the tree moves.

use super::*;
use checkpoint_fs::ntfs;

use crate::register::evidence::Evidence;

mod durable;

pub(super) use durable::{record_flushed, settle, sync_tree, unlock_flushed, writable_to_the_disk};

const MOVED: &str = "ws/new-parent-moved";

/// May this run make the folder that its workspace goes into? Only the default
/// one: every other is the user's, and where it went is theirs to say.
pub(super) fn may_make_parent(request: &NewRequest, target: &Path) -> bool {
    let default = workspaces_dir(&request.project_root);
    matches!((target.parent(), default), (Some(parent), Some(default))
        if ntfs::same_path(parent, &default))
}

fn moved(parent: &Path) -> CheckpointError {
    fail(
        MOVED,
        format!(
            "{} is no longer the folder this run began in; nothing was placed in it",
            parent.display()
        ),
    )
}

/// The folder the workspace goes into is where its path says, with no link on
/// the way, is the one held since the run began, and may still hold a
/// workspace; nothing is at the target.
pub(super) fn check_place(run: &Run<'_>) -> Result<(), CheckpointError> {
    let path = run.parent_path();
    let real = ntfs::real_path(&path).map_err(|_| moved(&path))?;
    if !ntfs::same_path(&real, &path) {
        return Err(moved(&path));
    }
    if let Some(held) = &run.parent {
        let now = PlatformRootedDir::open(&path)?;
        if now.identity() != held.identity() {
            return Err(moved(&path));
        }
    }
    admit_parent(&path)?;
    checkpoint_fs::windows_no_bind_link_on_the_way(&path)?;
    match std::fs::symlink_metadata(&run.plan.target) {
        Err(err) if staging::is_gone(&err) => Ok(()),
        Err(err) => Err(fail(
            "ws/cannot-tell",
            format!(
                "whether something is at {} cannot be told ({err})",
                run.plan.target.display()
            ),
        )),
        Ok(_) => Err(fail(
            "ws/new-placing-blocked",
            format!(
                "{} is there now, and this run did not make it. It was not touched, and the new \
                 tree is kept in {}. Move it away, then go on",
                run.plan.target.display(),
                run.staging_path().display()
            ),
        )),
    }
}

/// Hold the folder the workspace goes into from here on, when it is there.
pub(super) fn hold_parent(run: &mut Run<'_>) {
    if run.parent.is_none() {
        run.parent = PlatformRootedDir::open(&run.parent_path()).ok();
    }
}

/// What a resume asks of the place before it goes on, while nothing was public.
pub(super) fn may_go_on(run: &mut Run<'_>, ev: &Evidence) -> Result<(), CheckpointError> {
    hold_parent(run);
    if ev.may_have_been_public() {
        return Ok(());
    }
    plan::refuse_unregistrable(
        &run.plan.request.project_root,
        &run.plan.common_dir,
        "ws/new",
    )?;
    refuse_registered(run, ev)?;
    if run.parent.is_some() {
        check_place(run)?;
    } else if !may_make_parent(&run.plan.request, &run.plan.target) {
        let parent = run.parent_path();
        return Err(fail(
            "ws/new-no-parent",
            format!(
                "{} is gone or cannot be opened; ws new creates only the workspace directory \
                 itself. Put it back, then go on",
                parent.display()
            ),
        ));
    }
    note_moved_rev(run);
    Ok(())
}

/// Somebody registered a worktree at the target since the run stopped.
fn refuse_registered(run: &Run<'_>, ev: &Evidence) -> Result<(), CheckpointError> {
    let common = &run.plan.common_dir;
    let at = crate::restore::git::registered_at(common, &run.plan.target)
        .map_err(|why| fail("ws/cannot-tell", format!("{why}; nothing was changed")))?;
    match at {
        Some(reg)
            if !ev
                .admin()
                .is_some_and(|own| ntfs::same_path(own, &reg.admin)) =>
        {
            Err(fail(
                "ws/new-target-registered",
                format!(
                    "{}; nothing was changed. Drop that registration, then go on",
                    crate::restore::git::stale_registration(common, &reg)
                ),
            ))
        }
        _ => Ok(()),
    }
}

/// The workspace is made at the commit the run planned. A name that leads to
/// another one by now is told.
fn note_moved_rev(run: &mut Run<'_>) {
    let (rev, commit) = (&run.plan.rev, &run.plan.commit);
    if let Ok(Some(now)) = rev_parse(&run.plan.request.project_root, rev) {
        if now != *commit {
            let note = format!(
                "{rev:?} is at {} now; the workspace is made at {}, where it was when the run \
                 began",
                short(&now),
                short(commit)
            );
            run.notes.push(note);
        }
    }
}

/// Say of the folder that the tree was built in, when it is still there, why.
pub(super) fn tell_what_is_left(run: &mut Run<'_>, staging: &Path) {
    let shown = staging.display().to_string();
    if let Some(why) = staging::lost(staging) {
        run.notes.push(why);
    } else if !staging::gone(staging) && !run.notes.iter().any(|note| note.contains(&shown)) {
        run.notes.push(abandon::not_removed(staging));
    }
}

/// Who may use the folder of a workspace that is ready.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    /// The user and the system, as ckpt made it.
    Private,
    /// Somebody changed that while the run was stopped, or it cannot be read:
    /// what is known.
    Changed(String),
}

pub(super) fn access(target: &Path) -> Access {
    let opened = match (target.parent(), target.file_name().and_then(|n| n.to_str())) {
        (Some(parent), Some(name)) => {
            PlatformRootedDir::open(parent).and_then(|parent| parent.open_private_child_root(name))
        }
        _ => return Access::Changed("its path has no folder above it".to_string()),
    };
    match opened {
        Ok(_) => Access::Private,
        Err(err) => Access::Changed(
            err.detail
                .get("reason")
                .and_then(JsonValue::as_str)
                .map_or_else(|| err.message.clone(), str::to_string),
        ),
    }
}

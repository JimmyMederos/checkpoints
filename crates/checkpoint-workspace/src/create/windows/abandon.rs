//! `ws new --abandon` on Windows: the state table's answer
//! ([`crate::register::resume::abandon`]) carried out, with everything that is
//! not proven to be ckpt's kept and listed. In this order, so that a kill
//! between any two leaves what the next run can read: the mark that a tree may
//! have been public, its placement, the registration and its locks, the private
//! folders, the marker, and the record last. The branch stays, and is named.
//!
//! It always ends the run: what cannot be looked at, or has something else in
//! its place, is left as it is and told. Only a lock of the run that cannot be
//! taken away, or a registration that cannot be asked for one, keeps the record
//! that names it.

use super::*;
use checkpoint_fs::wait_limit::with_reserve;

use crate::register::admin;
use crate::register::engine::{self, Verb};
use crate::register::evidence::SENTINEL;
use crate::register::gitio::Answer;
use crate::register::resume;

fn left(note: String, notes: &mut Vec<String>) {
    if !notes.contains(&note) {
        notes.push(note);
    }
}

/// See the module's documentation. What was kept and what is left, in words.
pub(in crate::create) fn abandon_run(run: &Run<'_>) -> Result<Vec<String>, CheckpointError> {
    if let Reach::Elsewhere(why, common) = &run.plan.reach {
        return leave(run, why, common.as_deref());
    }
    let (mut ev, info, unread) = flow::judge_to_let_go(run);
    let staging = run.staging_path();
    let private = Path::new(&info.private);
    // What is not ckpt's to use any more stays, so nothing about it is asked.
    let lost = staging::lost(&staging);
    if lost.is_some() {
        ev.leave_staging();
    }
    let odd = work::not_a_registration(private);
    if odd.is_some() {
        ev.io = None;
    }
    let lock = run.lock();
    let planned = flow::planned(run, &staging, &lock, &info);
    let plan = resume::abandon(&ev, &planned);
    if let Some(why) = plan.stop {
        return Err(engine::unanswered(Verb::New, &why));
    }
    let common = &run.plan.common_dir;
    let failed = |why: String| fail("ws/new-register-failed", why);
    let once_public = ev.may_have_been_public();
    let mut notes = Vec::new();
    let gone = admin::is_gone(common);
    if gone {
        notes.push(format!(
            "the repository {} is not there any more: nothing was looked for in it",
            common.display()
        ));
    }
    // Asked while the registration is there to ask: what is in the private
    // folder, and whether it still is private.
    let kept = match &lost {
        Some(why) => Some(why.clone()),
        None if once_public || !ev.staging => None,
        None => match work::look(run, common).map(work::Work::everything) {
            Ok(found) if found.is_empty() => None,
            Ok(found) => Some(format!(
                "{} holds files that ckpt did not put there, or that were changed since ({}): \
                 it was left whole, with what was written of the workspace. Move what you need \
                 out of it before you remove it",
                staging.display(),
                work::some(&found)
            )),
            Err(why) => Some(format!(
                "whether {} holds anything but files of the commit cannot be told ({}), so it \
                 was left whole. Look at what is in it before you remove it",
                staging.display(),
                if gone {
                    "the repository has the commit"
                } else {
                    why.as_str()
                }
            )),
        },
    };

    if once_public {
        // A tree that stays in the container may have been public: the
        // container says so before the record that does is dropped (finding 3).
        with_reserve(|| engine::keep_public_mark(&staging))?;
    }
    if plan.place_staged && lost.is_none() {
        with_reserve(|| place(run, &mut notes))?;
        crash_point("ws-new:abandon-placed");
    }
    let mut release = plan.release.clone();
    match &plan.unpublish {
        // It would be taken back through the folder that is not ckpt's.
        Some(found) if odd.is_some() => {
            release.push(found.clone());
            notes.push(format!(
                "the worktree registration {} (naming {}) was made by this run; ckpt removed its \
                 own lock from it and left it registered",
                found.display(),
                run.plan.target.display()
            ));
        }
        Some(found) => {
            let take = || admin::unpublish(common, found, private, &info.manifest);
            if !with_reserve(take).map_err(failed)? {
                // Changed since the decision: kept, and only ckpt's lock goes.
                release.push(found.clone());
            }
        }
        None => {}
    }
    let stuck: Vec<String> = release
        .iter()
        .filter_map(|found| {
            let why = with_reserve(|| admin::release_lock(found, &lock)).err()?;
            Some(format!(
                "ckpt could not remove its own lock from {} ({why}): {} removes it",
                found.display(),
                advice::code(&admin::release_lock_command(found))
            ))
        })
        .collect();
    if !stuck.is_empty() {
        // No lock outlives the record that names it (review round 9).
        return Err(fail(
            "ws/new-git-failed",
            format!(
                "{}. The run is kept as it is until that lock is gone: remove it, then run {} \
                 again",
                stuck.join("; "),
                advice::new_command(run.registry.store(), &run.record.name, "--abandon")
            ),
        ));
    }
    crash_point("ws-new:abandon-unregistered");
    match odd {
        Some(why) => left(why, &mut notes),
        None => with_reserve(|| admin::remove_private(common, private)).map_err(failed)?,
    }
    let mut removed = false;
    match kept {
        Some(why) => left(why, &mut notes),
        None if once_public => with_reserve(|| clear(run, &staging, &mut notes)),
        None => removed = with_reserve(|| run.remove_staging())?,
    }
    crash_point("ws-new:abandon-cleared");
    let staged = lost.is_none().then(|| staging.join("tree"));
    with_reserve(|| forget_the_tree(run, staged, unread, &mut notes));
    // What was asked of a repository that is gone says nothing.
    notes.extend(plan.describe.into_iter().filter(|_| !gone || once_public));
    if let Some(kept) = plan.branch {
        let branch = run.plan.branch.as_deref().unwrap_or_default();
        // Git would refuse it while a worktree has it; then it is in use.
        let free = admin::branch_in_use(common, branch, None) == Answer::Yes(None);
        let command = free.then(|| target::remove_branch(&run.plan.request.project_root, branch));
        notes.push(match command.flatten() {
            Some(command) => format!(
                "{kept}; {command} removes it, unless it has commits by then that are nowhere else"
            ),
            None => kept,
        });
    }
    crash_point("ws-new:abandon-unrecorded");
    if removed {
        notes.push("removed the staging directory the interrupted run left".to_string());
    }
    discard(run)?;
    Ok(notes)
}

/// The record goes: the last step, with what is kept back of the time for it.
fn discard(run: &Run<'_>) -> Result<(), CheckpointError> {
    let drop = || {
        run.registry
            .discard_create(&run.record.workspace_id, &run.create().op)
    };
    with_reserve(drop)
}

/// Finish the placement an earlier run began, out of the container itself and
/// only while that is ckpt's alone (B5). Where the place is not what it was,
/// the tree stays where it is.
fn place(run: &Run<'_>, notes: &mut Vec<String>) -> Result<(), CheckpointError> {
    let staged = run.staging_path().join("tree");
    let target = &run.plan.target;
    if let Err(why) = check_place(run) {
        notes.push(format!(
            "the tree was not put at {} ({}): it is kept in {}",
            target.display(),
            why.message,
            staged.display()
        ));
        return Ok(());
    }
    let parent_path = run.parent_path();
    let parent = PlatformRootedDir::open(&parent_path)?;
    let name = run.staging_name().unwrap_or_default();
    let container = staging::reopen(&parent, &parent_path, &name)?;
    if let Err(err) = container.rename_noreplace_into("tree", &parent, &run.target_name()) {
        if !staging::gone(target) {
            notes.push(format!(
                "{} appeared meanwhile, so the tree is kept in {}",
                target.display(),
                staged.display()
            ));
            return Ok(());
        }
        return Err(fail(
            "ws/new-place-failed",
            format!(
                "could not rename the tree to {}: {}{}; it is kept in {}",
                target.display(),
                err.message,
                staging::HELD_OPEN,
                staged.display()
            ),
        ));
    }
    let _ = parent.sync_directory("");
    notes.push(format!(
        "the placement an earlier run began was finished: the tree is at {}",
        target.display()
    ));
    Ok(())
}

/// After a placement: the sentinel and the container go, when no tree is in it
/// and nothing else is.
fn clear(run: &Run<'_>, staging: &Path, notes: &mut Vec<String>) {
    let Some(name) = run.staging_name() else {
        return;
    };
    let Ok(parent) = PlatformRootedDir::open(&run.parent_path()) else {
        return;
    };
    if !matches!(parent.metadata(&format!("{name}/tree")), Ok(None)) {
        return;
    }
    if !staging::carries_streams(staging) {
        let _ = parent.remove_entry(&format!("{name}/{SENTINEL}"));
        let _ = staging::remove_emptied(&parent, &name);
    }
    if !staging::gone(staging) {
        notes.push(not_removed(staging));
    }
}

/// Take ckpt's own marker out of the tree, wherever it is, and say where the
/// tree is kept.
/// `unread`: the target cannot be looked at, in words.
fn forget_the_tree(
    run: &Run<'_>,
    staged: Option<PathBuf>,
    unread: Option<String>,
    notes: &mut Vec<String>,
) {
    let target = run.plan.target.clone();
    let mut found = None;
    for tree in std::iter::once(target.clone()).chain(staged) {
        let Ok(dir) = PlatformRootedDir::open(&tree) else {
            continue;
        };
        if !matches!(read_marker_at(&dir), Ok(Some(m))
            if m.workspace_id == run.record.workspace_id
                && m.marker_nonce == run.create().marker_nonce)
        {
            continue;
        }
        if !remove_own_marker(run, &dir) {
            notes.push(format!(
                "ckpt could not remove its marker {} from {}: a program has it open, or it \
                 changed. It names no workspace any more",
                MARKER_FILE,
                tree.display()
            ));
        }
        found.get_or_insert(tree);
    }
    let shown = target.display();
    match found {
        Some(tree) if tree == target => notes.push(format!(
            "{shown} holds the files of {}; nothing in it was removed but ckpt's own marker, and \
             it is not a registered workspace. {}",
            run.plan.rev,
            unsaved(run)
        )),
        Some(tree) => notes.push(format!(
            "{} holds the files of {}; nothing in it was removed but ckpt's own marker. No \
             checkpoint holds what was changed or added in it: copy out what you want before you \
             remove it",
            tree.display(),
            run.plan.rev
        )),
        None if unread.is_none() && !staging::gone(&target) => notes.push(format!(
            "{shown} is kept as it is (it holds no marker of this run); nothing in it was touched"
        )),
        None => {}
    }
    notes.extend(unread);
}

/// What to do with a tree that `--abandon` left at the target.
fn unsaved(run: &Run<'_>) -> String {
    format!(
        "No checkpoint holds it as it is now, so removing it cannot be undone: copy out what you \
         want, or make it a workspace again with {} and save that, before you remove it. Or \
         keep it.",
        advice::adopt_command(run.registry.store(), &run.plan.target.to_string_lossy())
    )
}

/// The run is another project's, or began on another system: nothing but this
/// store's record of it, and what the project's own repository has of it (a copy
/// of both), is let go of.
fn leave(run: &Run<'_>, why: &str, common: Option<&Path>) -> Result<Vec<String>, CheckpointError> {
    let create = run.create();
    let mut notes = vec![format!(
        "{why}. So only this store's record of the run was dropped, and nothing that it names \
         was looked at or changed: the workspace {}, the folder {} it was being built in, and \
         its registration in {}",
        run.record.path,
        create.staging.as_deref().unwrap_or("(none)"),
        create.common_dir
    )];
    if let Some(common) = common {
        let info = run.register_info();
        let (found, unread) = admin::find_own(common, &info.wid, &run.lock());
        let found = match found {
            Answer::Yes(found) => found,
            Answer::No => Vec::new(),
            Answer::Unknown(why) => return Err(engine::unanswered(Verb::New, &why)),
        };
        for admin_dir in &found {
            with_reserve(|| admin::release_lock(admin_dir, &run.lock()))
                .map_err(|why| fail("ws/new-register-failed", why))?;
            notes.push(format!(
                "this project's repository has a worktree registration of the run, {}; ckpt \
                 removed its own lock from it and left it registered",
                admin_dir.display()
            ));
        }
        for other in unread {
            notes.push(format!(
                "the worktree registration {} could not be read, so ckpt cannot say whether it \
                 carries a lock of this run; it was left as it is",
                other.display()
            ));
        }
        let op = format!("{STAGING_PREFIX}{}-{}", run.record.workspace_id, create.op);
        let private = admin::private_path(common, &op);
        match work::not_a_registration(&private) {
            Some(why) => notes.push(why),
            None => with_reserve(|| admin::remove_private(common, &private))
                .map_err(|why| fail("ws/new-register-failed", why))?,
        }
    }
    discard(run)?;
    Ok(notes)
}

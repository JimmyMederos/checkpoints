//! What `ws new` asks on Windows besides what it asks everywhere, when it goes
//! on with a run that stopped, or lets go of one (Windows parity PR 8).
//!
//! - **Whose run it is** ([`reach`]): the record names paths. A project that
//!   was moved or copied since has the record, but the paths lead to another
//!   place, or to what is still the first project's.
//! - **The place** ([`check_place`]): the folder the tree goes into is the one
//!   this run began in, may still hold a workspace, and nothing is at the
//!   target. Asked before Git hears of the place and before the tree moves.
//! - **What is in the private folder** ([`work`]): before anything of it is
//!   removed or built again, what ckpt cannot prove to be its own is found.
//! - **How to go on** ([`with_the_way_on`]): every error of a run that is not
//!   finished names the command that ends it.

use super::*;
use checkpoint_fs::ntfs;

use crate::git::GitError;
use crate::reclaim::advice;
use crate::register::admin;
use crate::register::evidence::{Evidence, Target};
use crate::register::resume::Next;

mod abandon;
mod durable;
mod work;

pub(super) use abandon::abandon_run;
pub(super) use durable::{record_flushed, settle, sync_tree, unlock_flushed, writable_to_the_disk};

/// The run's private folder cannot be used: what is in it, or who may use it,
/// is not what ckpt left.
pub(super) const CHANGED: &str = "ws/new-staging-changed";
/// What the record says cannot be gone on with from here.
pub(super) const RESUME_CHANGED: &str = "ws/new-resume-changed";
const MOVED: &str = "ws/new-parent-moved";

/// Where the repository that a stopped run was registering in is, seen from the
/// project whose store has the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Where the record says, and it is the project's.
    Here,
    /// The record's is gone, and the project's is now this one; where the
    /// record's was.
    Moved(PathBuf, PathBuf),
    /// The record's is gone, and the project has none.
    Gone,
    /// The record's is another one than the project's, or another store began
    /// the run: it is not this project's to touch. Why, and the project's own
    /// repository, if it has one that is not the run's.
    Elsewhere(String, Option<PathBuf>),
}

fn same_directory(a: &Path, b: &Path) -> bool {
    ntfs::same_path(a, b)
        || match (PlatformRootedDir::open(a), PlatformRootedDir::open(b)) {
            (Ok(a), Ok(b)) => a.identity() == b.identity(),
            _ => false,
        }
}

/// See [`Reach`]. `Err`: Git did not answer, so nothing is known.
pub(super) fn reach(request: &NewRequest, create: &CreateInfo) -> Result<Reach, CheckpointError> {
    let project = &request.project_root;
    let recorded = Path::new(&create.common_dir);
    let now = match git_run(
        project,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ) {
        Ok(out) => Some(plan::plain_or_refuse(
            PathBuf::from(git_text(out)),
            "the repository's git directory",
        )?),
        Err(GitError::Failed { stderr }) if stderr.contains("not a git repository") => None,
        // Its own repository, which Git does not read now: what is asked of it
        // next says so.
        Err(GitError::Failed { .. }) if ntfs::path_within(recorded, project) => {
            return Ok(Reach::Here)
        }
        Err(err) => {
            return Err(crate::register::engine::unanswered(
                crate::register::engine::Verb::New,
                &err.reason(),
            ))
        }
    };
    if !recorded.is_absolute() {
        let why = format!(
            "it was begun on another system, where the repository is {}",
            recorded.display()
        );
        return Ok(Reach::Elsewhere(why, now));
    }
    let same_repository = now
        .as_deref()
        .is_some_and(|now| same_directory(now, recorded));
    // The store that began the run is asked first: a copy of a project that is
    // itself a linked worktree has the same repository. A record without it (from
    // an older ckpt) is judged by the repository alone, so there such a copy is
    // still taken for the project.
    if let Some(store) = create.store.as_deref().map(Path::new) {
        if !same_directory(store, &request.store) && !admin::is_gone(store) {
            let why = format!(
                "it was begun by the project whose store is {}, which is there and is not this \
                 one: this project is a copy, or has another store now",
                store.display()
            );
            return Ok(Reach::Elsewhere(why, now.filter(|_| !same_repository)));
        }
    }
    if same_repository {
        return Ok(Reach::Here);
    }
    if admin::is_gone(recorded) {
        return Ok(now.map_or(Reach::Gone, |now| Reach::Moved(now, recorded.to_path_buf())));
    }
    if now.is_none() && ntfs::path_within(recorded, project) {
        return Ok(Reach::Here);
    }
    let why = format!(
        "it was begun in the repository {}, which is there and is not this project's: this \
         project is a copy, or has another repository now",
        recorded.display()
    );
    Ok(Reach::Elsewhere(why, now))
}

/// `--continue` finishes only what the record still describes.
pub(super) fn refuse_unreachable(
    reach: &Reach,
    create: &CreateInfo,
) -> Result<(), CheckpointError> {
    let why = match reach {
        Reach::Here => return Ok(()),
        Reach::Moved(now, _) => format!(
            "the repository is not at {} any more, where this run began to register the \
             workspace; the project's is {} now",
            create.common_dir,
            now.display()
        ),
        Reach::Gone => format!(
            "the repository {}, in which this run began to register the workspace, is gone",
            create.common_dir
        ),
        Reach::Elsewhere(why, _) => format!("this run is not this project's to finish: {why}"),
    };
    Err(fail(RESUME_CHANGED, format!("{why}. Nothing was changed")))
}

/// `record` as the run is to take it: with the project's repository where it
/// is now. Only `--abandon` goes on with a moved one, and it never writes the
/// record back.
pub(super) fn follow(mut record: Record, reach: &Reach) -> Record {
    let (Reach::Moved(now, _), Some(create)) = (reach, record.create.as_mut()) else {
        return record;
    };
    if let Some(info) = create.register.as_mut() {
        let op = format!("{STAGING_PREFIX}{}-{}", record.workspace_id, create.op);
        info.private = admin::private_path(now, &op).to_string_lossy().into_owned();
    }
    create.common_dir = now.to_string_lossy().into_owned();
    record
}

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

/// What is in the place of this run's private folders and is not ckpt's, or
/// cannot be read, is found before anything is decided on it.
///
/// While nothing was public the run cannot go on with it: it stops here. A tree
/// that is in its place needs neither folder any more, so a look at one that
/// failed then stops nothing.
pub(super) fn without_what_changed(
    run: &Run<'_>,
    ev: &mut Evidence,
) -> Result<(), CheckpointError> {
    let placed = ev.may_have_been_public() && ev.target == Target::Ours;
    let unread = ev.staging_io.is_some();
    if let Some(why) = staging::lost(&run.staging_path()) {
        if !ev.may_have_been_public() || (unread && !placed) {
            return Err(fail(CHANGED, why));
        }
        ev.leave_staging();
    }
    if let Some(why) = work::not_a_registration(Path::new(&run.register_info().private)) {
        if !ev.may_have_been_public() {
            return Err(fail(CHANGED, why));
        }
        ev.io = None;
    }
    Ok(())
}

/// What a resume asks before it goes on with what [`resume::next`] answered,
/// while nothing was public: the next step, or why there is none.
///
/// [`resume::next`]: crate::register::resume::next
pub(super) fn go_on(
    run: &mut Run<'_>,
    next: Next,
    ev: &mut Evidence,
) -> Result<Next, CheckpointError> {
    hold_parent(run);
    if ev.may_have_been_public() {
        return Ok(next);
    }
    let staging = run.staging_path();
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
    if !ev.staging {
        return Ok(next);
    }
    let mut found = work::look(run, &run.plan.common_dir).map_err(|why| {
        crate::register::engine::unanswered(crate::register::engine::Verb::New, &why)
    })?;
    let rebuild = next == Next::Restart || found.damaged;
    // The folder itself is made again then, so what is beside the tree counts.
    if rebuild {
        found.others.append(&mut found.beside);
    }
    if !found.others.is_empty() {
        let named = work::some(&found.others);
        if rebuild {
            return Err(fail(
                CHANGED,
                format!(
                    "this run stopped before its tree was whole, and the private folder {} holds \
                     files that ckpt did not put there, or that were changed since ({named}). \
                     Building the tree again would remove them, so nothing was changed. Move \
                     them out of it, then go on",
                    staging.display()
                ),
            ));
        }
        run.notes.push(format!(
            "while the run was stopped, files were put or changed in the folder it was building \
             the workspace in; they are in the workspace as they were: {named}"
        ));
    }
    if !found.beside.is_empty() {
        run.notes.push(format!(
            "while the run was stopped, something was put beside the tree, in the folder {}: {}. \
             It is not in the workspace: it stays there",
            staging.display(),
            work::some(&found.beside)
        ));
    }
    if !rebuild && !found.unfinished.is_empty() {
        // A kill came before these got their names; nobody else's are in there.
        let parent = PlatformRootedDir::open(&run.parent_path())?;
        for path in &found.unfinished {
            let name = run.staging_name().unwrap_or_default();
            let _ = parent.remove_entry(&format!("{name}/{path}"));
        }
    }
    if found.damaged {
        // Not whole any more: built again, as a torn one is (H168).
        ev.staged_torn = true;
        return flow::decide_on(run, ev);
    }
    Ok(next)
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
        run.notes.push(not_removed(staging));
    }
}

fn not_removed(staging: &Path) -> String {
    format!(
        "{} could not be removed: something is in it that this run did not put there, or a \
         program has it open. Look at what is in it before you remove it",
        staging.display()
    )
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

/// `err`, which stopped the run of the workspace `id`, with the commands that
/// end the run, when it is not finished and the error does not say.
pub(super) fn with_the_way_on(
    registry: &Registry,
    id: &str,
    mut err: CheckpointError,
) -> CheckpointError {
    if matches!(err.code, "ws/busy" | "ws/new-busy") || err.message.contains("ckpt ws new") {
        return err;
    }
    let listed = registry.list().ok();
    let Some(record) = listed.and_then(|all| {
        let mut all = all.records.into_iter();
        all.find(|r| r.workspace_id == id && r.state == STATE_CREATING)
    }) else {
        return err;
    };
    let store = registry.store();
    let abandon = advice::new_command(store, &record.name, "--abandon");
    // Every further `--continue` meets the same.
    let only_abandon = err.code == staging::CHANGED || err.code == RESUME_CHANGED;
    let way = if only_abandon {
        format!("{abandon} lets go of it, and leaves what is not ckpt's as it is")
    } else {
        advice::unfinished_new(store, &record)
    };
    err.message = format!(
        "{}. This `ws new` is not finished: {way}",
        err.message.trim_end_matches('.')
    );
    err
}

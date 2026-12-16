//! Whose run it is, when `ws new --continue` or `--abandon` takes one up: the
//! record names paths. A project that was moved or copied since has the record,
//! but the paths lead to another place, or to what is still the first project's.
//! And what is in the place of the run's private registration.
//!
//! [`with_the_way_on`]: an error of a run that is not finished names the command
//! that ends it.

use super::*;
use checkpoint_fs::ntfs;
use checkpoint_fs::wait_limit::with_reserve;

use crate::git::GitError;
use crate::reclaim::advice;
use crate::register::admin;
use crate::register::engine::{self, Verb};
use crate::register::gitio::Answer;

/// What the record says cannot be gone on with from here.
pub(super) const RESUME_CHANGED: &str = "ws/new-resume-changed";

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
        Err(err) => return Err(engine::unanswered(Verb::New, &err.reason())),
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

/// The run is another project's, or began on another system: nothing but this
/// store's record of it, and what the project's own repository has of it (a copy
/// of both), is let go of.
pub(super) fn leave(
    run: &Run<'_>,
    why: &str,
    common: Option<&Path>,
) -> Result<Vec<String>, CheckpointError> {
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
        match not_a_registration(&private) {
            Some(why) => notes.push(why),
            None => with_reserve(|| admin::remove_private(common, &private))
                .map_err(|why| fail("ws/new-register-failed", why))?,
        }
    }
    discard(run)?;
    Ok(notes)
}

/// The record goes: the last step, with what is kept back of the time for it.
pub(super) fn discard(run: &Run<'_>) -> Result<(), CheckpointError> {
    let drop = || {
        run.registry
            .discard_create(&run.record.workspace_id, &run.create().op)
    };
    with_reserve(drop)
}

/// Why the private registration at `private` is not the one this run made, when
/// something is there: a link or a file in its place, or an entry that neither
/// ckpt nor Git writes in one.
pub(super) fn not_a_registration(private: &Path) -> Option<String> {
    let instead = |path: &Path| {
        format!(
            "something else is in the place of the folder that ckpt made at {}: it was not \
             followed, changed or removed",
            path.display()
        )
    };
    // The folder above it first, where ckpt makes them: without it nothing can
    // be said of this one, or done with it.
    let above = private.parent()?;
    match std::fs::symlink_metadata(above) {
        Err(err) if staging::is_gone(&err) => return None,
        Ok(meta) if !meta.is_dir() => return Some(instead(above)),
        _ => {}
    }
    if let Err(err) = staging::listed(above) {
        return Some(format!(
            "{} cannot be listed ({err}): nothing in it was used or removed",
            above.display()
        ));
    }
    let shown = private.display();
    match std::fs::symlink_metadata(private) {
        Err(err) if staging::is_gone(&err) => return None,
        Err(err) => return Some(format!("{shown} cannot be looked at ({err})")),
        Ok(meta) if !meta.is_dir() => return Some(instead(private)),
        Ok(_) => {}
    }
    let names = match staging::listed(private) {
        Ok(names) => names.unwrap_or_default(),
        Err(err) => return Some(format!("{shown} cannot be listed ({err})")),
    };
    const WRITTEN: [&str; 6] = [
        "commondir",
        "gitdir",
        "HEAD",
        "locked",
        "index",
        "config.worktree",
    ];
    let others: Vec<String> = names
        .into_iter()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| {
            let plain = name.strip_suffix(".lock").unwrap_or(name);
            !(WRITTEN.contains(&plain) || name.starts_with("sharedindex"))
        })
        .collect();
    (!others.is_empty()).then(|| {
        format!(
            "{shown} holds what neither ckpt nor Git puts there ({}): nothing in it was used or \
             removed",
            some(&others)
        )
    })
}

/// The first few of `paths`, and how many more there are.
pub(super) fn some(paths: &[String]) -> String {
    let mut shown: Vec<String> = paths
        .iter()
        .take(5)
        .map(|path| path.escape_debug().to_string())
        .collect();
    if paths.len() > shown.len() {
        shown.push(format!("and {} more", paths.len() - shown.len()));
    }
    shown.join(", ")
}

/// `err`, which stopped the run of the workspace `id`, with the commands that
/// end the run, when it is not finished and the error does not say.
pub(super) fn with_the_way_on(
    registry: &Registry,
    id: &str,
    mut err: CheckpointError,
) -> CheckpointError {
    // On Linux only those that no other text of it names a command for.
    let told = cfg!(windows)
        || (cfg!(target_os = "linux")
            && matches!(err.code, RESUME_CHANGED | work::CHANGED | staging::CHANGED));
    if !told {
        return err;
    }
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

//! `ws new --sync` on Windows. There is no call that flushes a volume without an
//! administrator, so every file, folder, ref and record that the workspace needs
//! is flushed by itself, and a flush that is refused refuses the command: it
//! says "synced" only when each of them was.
//!
//! - Before anything is written, every folder that gets an entry is flushed once
//!   ([`writable_to_the_disk`]): NTFS flushes a folder only for an account that
//!   may add files to it, so one that may not is named before there is anything
//!   to undo.
//! - The tree and the private registration are flushed while they are private
//!   ([`sync_tree`]), before the record says that the tree is whole.
//! - What names them is flushed once the tree is in its place and before the
//!   record says `ready` ([`settle`]); the record's folder and the registration
//!   after they changed for the last time ([`record_flushed`],
//!   [`unlock_flushed`]).

use super::*;
use checkpoint_fs::{EntryKind, SyncVerified};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

const NOT_DURABLE: &str = "ws/new-not-durable";

/// Flush the folder at `path`, or say why it was not.
fn flush_folder(path: &Path) -> Result<(), String> {
    let dir = PlatformRootedDir::open(path).map_err(|err| err.message)?;
    match dir.sync_held_directory() {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "Windows does not flush the folder {}: this account may not add files to it, or its \
             volume cannot flush folders",
            path.display()
        )),
        Err(err) => Err(format!("{}: {}", path.display(), err.message)),
    }
}

/// Flush the file at `path`, which ckpt or Git wrote. One that is read-only, as
/// Git leaves some, too.
fn flush_file(path: &Path) -> Result<(), String> {
    let cannot = |err: CheckpointError| format!("{}: {}", path.display(), err.message);
    let gone = || format!("{} is gone", path.display());
    let (Some(folder), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Err(format!("{} has no folder above it", path.display()));
    };
    let folder = PlatformRootedDir::open(folder).map_err(cannot)?;
    let id = folder
        .entry_file_id(name)
        .map_err(cannot)?
        .ok_or_else(gone)?;
    match folder
        .sync_regular_file_verified(name, id)
        .map_err(cannot)?
    {
        SyncVerified::Synced => Ok(()),
        _ => Err(format!("{} changed while it was flushed", path.display())),
    }
}

/// Flush every file of the folder `path`, which has no folders, then itself.
fn flush_flat(path: &Path) -> Result<(), String> {
    let cannot = |err: std::io::Error| format!("{}: {err}", path.display());
    for entry in std::fs::read_dir(path).map_err(cannot)? {
        let entry = entry.map_err(cannot)?;
        if entry.file_type().map_err(cannot)?.is_file() {
            flush_file(&entry.path())?;
        }
    }
    flush_folder(path)
}

/// One that cannot be looked at is there, so its flush is asked for and fails.
fn is_there(path: &Path) -> bool {
    !staging::gone(path)
}

/// The folders from the top of `common` down to a file of `branch` below it, the
/// highest first. `log`: the one of its log, and not of the reference itself.
fn folders_of(common: &Path, branch: &str, log: bool) -> Vec<PathBuf> {
    let above: &[&str] = match log {
        true => &["logs", "refs", "heads"],
        false => &["refs", "heads"],
    };
    let mut at = common.to_path_buf();
    let mut folders = Vec::new();
    let parts: Vec<&str> = above.iter().copied().chain(branch.split('/')).collect();
    for part in &parts[..parts.len() - 1] {
        at.push(part);
        folders.push(at.clone());
    }
    folders
}

/// Can every folder that this run adds an entry to be flushed? Asked before
/// anything is written.
pub(in crate::create) fn writable_to_the_disk(plan: &NewPlan) -> Result<(), CheckpointError> {
    let common = &plan.common_dir;
    let parent = plan.target.parent().unwrap_or(&plan.target);
    let mut folders = vec![if is_there(parent) {
        parent.to_path_buf()
    } else {
        parent.parent().unwrap_or(parent).to_path_buf()
    }];
    folders.push(common.clone());
    if let Some(branch) = &plan.branch {
        folders.extend(folders_of(common, branch, false));
        folders.extend(folders_of(common, branch, true));
    }
    folders.extend(["worktrees", "info", "ckpt-staging"].map(|name| common.join(name)));
    folders.push(plan.request.store.clone());
    folders.push(plan.request.store.join(crate::registry::REGISTRY_DIR));
    for folder in folders.iter().filter(|folder| is_there(folder)) {
        flush_folder(folder).map_err(|why| {
            fail(
                "ws/new-sync-unavailable",
                format!(
                    "--sync cannot be kept here: {why}. Nothing was written. Without --sync the \
                     workspace is made, and Windows writes it to the disk in its own time"
                ),
            )
        })?;
    }
    Ok(())
}

fn not_durable(why: &str) -> CheckpointError {
    fail(
        NOT_DURABLE,
        format!(
            "the new tree could not be made durable (--sync): {why}; it was not placed. Once \
             that is put right the run can go on; without --sync a new one would not need it"
        ),
    )
}

/// Every file and folder of the staged tree, and the private registration, are
/// on the disk when this returns.
pub(in crate::create) fn sync_tree(run: &Run<'_>) -> Result<(), CheckpointError> {
    let parent_path = run.parent_path();
    let parent = PlatformRootedDir::open(&parent_path)?;
    let name = run.staging_name().unwrap_or_default();
    let container = staging::reopen(&parent, &parent_path, &name)?;
    let tree = staging::private_tree(&container, &run.staging_path(), "tree")?
        .ok_or_else(|| not_durable("the staged tree is gone"))?;
    flush_tree(&tree).map_err(|why| not_durable(&why))?;
    let private = PathBuf::from(&run.register_info().private);
    if is_there(&private) {
        flush_flat(&private).map_err(|why| not_durable(&why))?;
    }
    container
        .sync_held_directory()
        .map_err(|err| err.message)
        .and_then(|flushed| {
            flushed
                .then_some(())
                .ok_or_else(|| "its folder cannot be flushed".to_string())
        })
        .map_err(|why| not_durable(&why))
}

/// Flush all files below `tree`, several at a time, then all folders, the
/// deepest first.
fn flush_tree(tree: &PlatformRootedDir) -> Result<(), String> {
    let mut folders = vec![String::new()];
    let mut files = Vec::new();
    let mut at = 0;
    while at < folders.len() {
        let folder = folders[at].clone();
        at += 1;
        let entries = if folder.is_empty() {
            tree.root_entries().map(Some)
        } else {
            tree.read_dir(&folder)
        };
        let entries = entries.map_err(|err| format!("{folder}: {}", err.message))?;
        for entry in entries.ok_or_else(|| format!("{folder} is gone"))? {
            let name = entry.name.to_string_lossy();
            let path = if folder.is_empty() {
                name.into_owned()
            } else {
                format!("{folder}/{name}")
            };
            match entry.kind {
                EntryKind::File => files.push(path),
                EntryKind::Dir => folders.push(path),
                // Windows has no call that says a link itself was written.
                _ => {
                    return Err(format!(
                        "{path} is a link, and Windows cannot be asked whether a link is on the \
                         disk"
                    ))
                }
            }
        }
    }
    let workers = std::thread::available_parallelism()
        .map_or(4, usize::from)
        .clamp(1, 16);
    let next = AtomicUsize::new(0);
    let flush = |tree: PlatformRootedDir| -> Result<(), String> {
        while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            let cannot = |err: CheckpointError| format!("{path}: {}", err.message);
            let id = tree
                .entry_file_id(path)
                .map_err(cannot)?
                .ok_or_else(|| format!("{path} is gone"))?;
            match tree.sync_regular_file_verified(path, id).map_err(cannot)? {
                SyncVerified::Synced => {}
                _ => return Err(format!("{path} changed while it was flushed")),
            }
        }
        Ok(())
    };
    let handles: Vec<PlatformRootedDir> = (0..workers.min(files.len()))
        .map(|_| tree.try_clone().map_err(|err| err.message))
        .collect::<Result<_, _>>()?;
    std::thread::scope(|scope| {
        let running: Vec<_> = handles
            .into_iter()
            .map(|tree| scope.spawn(|| flush(tree)))
            .collect();
        running
            .into_iter()
            .map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|_| Err("a flush thread panicked".to_string()))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .collect::<Result<(), String>>()
    })?;
    for folder in folders.iter().rev() {
        let flushed = tree
            .sync_directory(folder)
            .map_err(|err| format!("{folder}: {}", err.message))?;
        if !flushed {
            return Err(format!("the folder {folder:?} of it cannot be flushed"));
        }
    }
    Ok(())
}

/// Everything that leads to the placed tree is on the disk: asked right before
/// the record says `ready`.
pub(in crate::create) fn settle(run: &Run<'_>) -> Result<(), CheckpointError> {
    everything_that_names_it(run).map_err(|why| {
        fail(
            "ws/new-placed-not-durable",
            format!(
                "the tree is in its place at {}, but not everything that leads to it could be \
                 flushed to the disk (--sync): {why}",
                run.plan.target.display()
            ),
        )
    })
}

fn everything_that_names_it(run: &Run<'_>) -> Result<(), String> {
    let target = &run.plan.target;
    let common = &run.plan.common_dir;
    for own in [MARKER_FILE, ".git"] {
        flush_file(&target.join(own))?;
    }
    flush_folder(target)?;
    let parent = run.parent_path();
    flush_folder(&parent)?;
    if may_make_parent(&run.plan.request, target) {
        let flushed = flush_folder(parent.parent().unwrap_or(&parent));
        // Whoever may not flush it may not add a folder to it either, so it is
        // only asked for when this run made the one in it.
        if flushed.is_err() && !older_than_the_run(run, &parent) {
            flushed?;
        }
    }
    flush_flat(&common.join("worktrees").join(&run.register_info().wid))?;
    flush_folder(&common.join("worktrees"))?;
    if let Some(branch) = &run.plan.branch {
        let loose = common.join("refs").join("heads").join(branch);
        if is_there(&loose) {
            flush_file(&loose)?;
            flush_up(folders_of(common, branch, false))?;
        } else {
            // Packed since.
            flush_file(&common.join("packed-refs"))?;
        }
        // Git writes one unless it was told not to.
        let log = common.join("logs").join("refs").join("heads").join(branch);
        if is_there(&log) {
            flush_file(&log)?;
            flush_up(folders_of(common, branch, true))?;
        }
    }
    flush_file(&common.join("info").join("exclude"))?;
    flush_folder(&common.join("info"))?;
    flush_folder(common)?;
    // The folder of the records can be as new as the workspace.
    flush_folder(&records(run))?;
    flush_folder(&run.plan.request.store)
}

/// Flush `folders`, the last one first.
fn flush_up(folders: Vec<PathBuf>) -> Result<(), String> {
    let mut folders = folders.iter().rev();
    folders.try_for_each(|folder| flush_folder(folder))
}

/// Was the folder `path` there before the run began? When that cannot be told it
/// was not.
fn older_than_the_run(run: &Run<'_>, path: &Path) -> bool {
    let made = std::fs::symlink_metadata(path).and_then(|meta| meta.created());
    let made = made.ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok());
    let began = checkpoint_format::parse_iso_ms_utc(&run.create().started_at);
    matches!((made, began), (Some(made), Some(began)) if (made.as_millis() as i64) < began)
}

fn records(run: &Run<'_>) -> PathBuf {
    run.plan.request.store.join(crate::registry::REGISTRY_DIR)
}

/// The folder of the records, after the one that says `ready` was written.
pub(in crate::create) fn record_flushed(run: &Run<'_>) -> Result<(), CheckpointError> {
    flush_folder(&records(run)).map_err(|why| ready_but(run, "its record", &why))
}

/// The registration, after ckpt's lock was taken out of it. Come back after a
/// power loss, the lock would keep Git from removing the worktree.
pub(in crate::create) fn unlock_flushed(run: &Run<'_>) -> Result<(), CheckpointError> {
    let worktrees = run.plan.common_dir.join("worktrees");
    flush_folder(&worktrees.join(&run.register_info().wid)).map_err(|why| {
        ready_but(
            run,
            "the removal of ckpt's lock from its registration",
            &why,
        )
    })
}

fn ready_but(run: &Run<'_>, what: &str, why: &str) -> CheckpointError {
    fail(
        "ws/new-placed-not-durable",
        format!(
            "the workspace {} is ready at {}, but {what} could not be flushed to the disk \
             (--sync): {why}",
            run.record.name,
            run.plan.target.display()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_folder_down_to_the_branch_is_flushed() {
        let shown = |branch: &str, log: bool| -> Vec<String> {
            let folders = folders_of(Path::new("c"), branch, log);
            let text = |path: &PathBuf| path.to_string_lossy().replace('\\', "/");
            folders.iter().map(text).collect()
        };
        assert_eq!(shown("w", false), ["c/refs", "c/refs/heads"]);
        assert_eq!(
            shown("a/w", true),
            [
                "c/logs",
                "c/logs/refs",
                "c/logs/refs/heads",
                "c/logs/refs/heads/a"
            ]
        );
    }

    #[test]
    fn a_folder_that_is_gone_is_not_flushed() {
        let gone = std::env::temp_dir().join("ckpt-no-such-folder-to-flush");
        assert!(flush_folder(&gone).is_err());
        assert!(flush_file(&gone).is_err());
        assert!(flush_folder(&std::env::temp_dir()).is_ok());
    }
}

//! The private registration on macOS: written and published through the
//! directories this run holds, never by their paths.

use super::*;
use checkpoint_fs::PlatformRootedDir;

/// [`build_private`]'s files on macOS, in the P this run made and holds
/// (`private`): each file is created through that handle, never by its path,
/// so a P moved or replaced meanwhile receives none of them in its place. No
/// git command runs: `config.worktree` is filtered in process, and macOS
/// always takes the slow path, whose checkout writes P's index (`index` is
/// only ever given on the fast path).
pub(crate) fn build_private_on_apfs(
    b: &Build<'_>,
    private: &PlatformRootedDir,
) -> Result<(), String> {
    let create = |name: &str, bytes: &[u8]| -> Result<(), String> {
        match private.create_file_exclusive_durable(name, bytes) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(format!("{name} already exists in the private registration")),
            Err(err) => Err(fail("creating", &b.private.join(name), err)),
        }
    };
    create("commondir", b"../..\n")?;
    create(
        "gitdir",
        format!("{}\n", git_path_text(&b.target.join(".git"))).as_bytes(),
    )?;
    create("HEAD", b.head.text().as_bytes())?;
    create("locked", format!("{}\n", b.lock).as_bytes())?;
    if let Some(source) = &b.worktree_config {
        if let Some(text) = gitio::read_small(source)? {
            let filtered = super::worktree_config::without_bare_and_worktree(&text)?;
            create("config.worktree", filtered.as_bytes())?;
        }
    }
    if let Some(bytes) = b.index {
        create("index", bytes)?;
    }
    private.sync_directory("").map_err(|err| err.to_string())?;
    Ok(())
}

/// [`manifest`] of the P this run holds, read through that handle: each
/// regular file hashed as it streams, within a bound, and nothing that is
/// not a regular file ever opened.
pub(crate) fn manifest_on_apfs(private: &PlatformRootedDir) -> Result<Manifest, String> {
    const BOUND: checkpoint_fs::ByteBudget = checkpoint_fs::ByteBudget {
        role: "private registration file",
        bytes: 4 << 30,
    };
    let why = |err: checkpoint_format::CheckpointError| err.to_string();
    let mut out = Vec::new();
    for entry in private.root_entries().map_err(why)? {
        let name = entry.name.to_string_lossy().into_owned();
        let meta = private
            .metadata(&name)
            .map_err(why)?
            .ok_or_else(|| format!("{name} disappeared from the private registration"))?;
        let digest = if meta.kind == checkpoint_fs::EntryKind::File {
            private
                .hash_file_streaming(&name, BOUND)
                .map_err(why)?
                .ok_or_else(|| format!("{name} disappeared from the private registration"))?
                .1
        } else {
            String::new()
        };
        out.push((name, digest));
    }
    out.sort();
    Ok(out)
}

/// [`publish`] on macOS: P renamed, no-replace, from the `ckpt-staging`
/// directory into `worktrees`, as one rename between the two directories
/// held open below the held Git directory `common`. Just before, the entry
/// at P's name must be the directory `private` holds (not a link to it, or
/// anything else), and just after, the entry published must be it too.
/// `Ok(false)`: `wid` is taken.
pub(crate) fn publish_on_apfs(
    common: &PlatformRootedDir,
    private: &PlatformRootedDir,
    private_path: &Path,
    wid: &str,
) -> Result<bool, checkpoint_format::CheckpointError> {
    use crate::darwin::{held_at, moved};
    let what = "this run's private Git registration";
    let name = private_path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| moved(what, "its name is not valid"))?;
    let staging = common
        .open_child_root_no_xdev("ckpt-staging")
        .map_err(|err| moved(what, &err.message))?;
    let worktrees = common
        .open_child_root_no_xdev("worktrees")
        .map_err(|err| moved("the Git worktrees directory", &err.message))?;
    held_at(&staging, name, private, what)?;
    if let Err(err) = staging.rename_noreplace_into(name, &worktrees, wid) {
        return match worktrees.metadata(wid)? {
            Some(_) => Ok(false),
            None => Err(err),
        };
    }
    held_at(&worktrees, wid, private, what)?;
    worktrees.sync_directory("")?;
    staging.sync_directory("")?;
    common.sync_directory("")?;
    Ok(true)
}

/// The tree's `.git` gitfile, written durably through the held tree.
pub(crate) fn write_gitfile_on_apfs(
    tree: &PlatformRootedDir,
    common: &Path,
    wid: &str,
) -> Result<(), String> {
    let text = format!(
        "gitdir: {}\n",
        git_path_text(&common.join("worktrees").join(wid))
    );
    tree.durable_write(
        ".git",
        text.as_bytes(),
        checkpoint_fs::PublishOptions::DURABLE,
    )
    .map(|_| ())
    .map_err(|err| err.message)
}

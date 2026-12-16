//! What `ws restore` asks on Windows besides what it asks everywhere
//! (Windows parity PR 7; HAZARDS W51 to W53).
//!
//! - **The place** ([`place`], [`admitted`]): a restored tree goes only where
//!   `ws new` would make one and `ws adopt` would take one. The parent is asked
//!   again right before ckpt writes in it and before the tree is placed.
//! - **What is there already** ([`taken`]): nothing is replaced, not even an
//!   empty folder. It can have an access list, named streams or a program that
//!   watches it, and Windows cannot exchange it for the tree in one step.
//! - **What the checkpoint holds** ([`contents`]): a tree that Windows cannot
//!   hold byte for byte, name for name, is refused before anything is written.
//! - **What is private** ([`opened`]): the container a run made is read and
//!   emptied only while its owner and access list are what ckpt gave it.

use super::*;
use checkpoint_fs::ntfs;
use checkpoint_reconcile::manifest::ManifestEntry;
use checkpoint_reconcile::TreeManifest;

use crate::reclaim::advice;
use crate::register::evidence::SENTINEL;

/// [`crate::staging::reopen`]: the container is not ckpt's alone any more.
const CHANGED: &str = "fs/private-dir-changed";

/// A refusal of `ws new` or `ws adopt` as one of a restore.
fn for_restore(mut err: CheckpointError) -> CheckpointError {
    err.code = match err.code {
        "ws/new-no-parent" => "ws/restore-no-parent",
        "ws/new-parent-unsafe" => "ws/restore-parent-unsafe",
        "ws/new-volume-unsupported" => "ws/restore-volume-unsupported",
        "ws/new-case-sensitive" => "ws/restore-case-sensitive",
        "ws/new-cloud-sync" => "ws/restore-cloud-sync",
        "ws/adopt-drive-root" => "ws/restore-drive-root",
        "ws/adopt-home" => "ws/restore-home",
        "ws/adopt-system-folder" => "ws/restore-system-folder",
        "ws/adopt-ckpt-folder" => "ws/restore-ckpt-folder",
        "ws/adopt-project-root" => "ws/restore-project-root",
        "ws/adopt-project-folder" => "ws/restore-project-folder",
        "ws/store-inside-tree" => "ws/restore-inside-store",
        "ws/path-invalid" => "ws/restore-target-invalid",
        other => other,
    };
    err.message = err.message.replace("--path", "--to");
    err
}

fn blocker(err: CheckpointError) -> Blocker {
    if err.code == "ws/cannot-tell" {
        Blocker::cannot_tell(err.code, err.message)
    } else {
        Blocker::verdict(err.code, err.message)
    }
}

/// Is `parent` (its real path) a folder that a workspace may be made in?
pub(super) fn admitted(parent: &Path) -> Result<(), CheckpointError> {
    crate::create::admit_parent(parent).map_err(for_restore)?;
    checkpoint_fs::windows_no_bind_link_on_the_way(parent)
}

/// May a tree be made at `target`? See
/// [`crate::registry::a_place_for_a_restore`] for the two flags.
pub(super) fn place(store: &Path, target: &Path, was_here: bool, has_git: bool) -> Vec<Blocker> {
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        // The plan says so itself.
        return Vec::new();
    };
    if let Some(why) = name.to_str().and_then(ntfs::unwritable_reason) {
        return vec![Blocker::verdict(
            "ws/restore-target-invalid",
            format!("{} cannot be created on Windows: {why}", target.display()),
        )];
    }
    let store = ntfs::real_path(store).unwrap_or_else(|_| store.to_path_buf());
    let asked = [
        crate::registry::a_place_for_a_restore(target, &store, was_here, has_git)
            .map_err(for_restore),
        admitted(parent),
    ];
    asked
        .into_iter()
        .filter_map(|answer| answer.err().map(blocker))
        .collect()
}

/// Something is at `target`: what, and how to go on.
pub(super) fn taken(target: &Path, meta: &std::fs::Metadata) -> Blocker {
    let shown = target.display();
    let exists = |what: &str, then: String| {
        Blocker::verdict(
            "ws/restore-target-exists",
            format!("{shown} {what}; a restore never writes into or over anything. {then}"),
        )
    };
    let elsewhere = || "Move it away, or restore somewhere else with --to".to_string();
    if meta.is_symlink() {
        return exists("is a link", elsewhere());
    }
    if !meta.is_dir() {
        return exists("exists and is not a folder", elsewhere());
    }
    match PlatformRootedDir::open(target).and_then(|dir| dir.root_entries()) {
        Ok(entries) if entries.is_empty() => exists(
            "is an empty folder",
            format!(
                "Windows cannot put the tree in its place in one step, so it is left as it is: \
                 remove it with `{}`, or restore somewhere else with --to",
                advice::remove_empty_folder(&target.to_string_lossy())
            ),
        ),
        Ok(_) => exists("exists and is not empty", elsewhere()),
        Err(err) => Blocker::cannot_tell(
            "ws/path-unreadable",
            format!("{shown} cannot be listed: {}", err.message),
        ),
    }
}

/// The list of another verb, whose columns two spaces keep apart, on one line.
fn listed(lines: &str) -> String {
    lines.replace("  (", " (").replace("  <->  ", " <-> ")
}

/// How many, and the first few.
fn some(paths: &[&str]) -> String {
    let mut shown: Vec<String> = paths
        .iter()
        .take(3)
        .map(|path| path.escape_debug().to_string())
        .collect();
    if paths.len() > shown.len() {
        shown.push(format!("and {} more", paths.len() - shown.len()));
    }
    shown.join(", ")
}

/// Longer paths are opened only by programs that ask for it (`MAX_PATH`, with
/// the zero at its end).
const LONGEST_FOR_ALL: usize = 259;

/// Can Windows hold the tree `manifest` at `target` as it was saved? What it
/// cannot refuses; what it leaves out of every file is told in `notes`.
/// `has_git`: ckpt writes a `.git` into the tree.
pub(super) fn contents(
    manifest: &TreeManifest,
    target: &Path,
    has_git: bool,
    notes: &mut Vec<String>,
) -> Vec<Blocker> {
    let mut blockers = Vec::new();
    let elsewhere = "Nothing was written. Restore it with ckpt on the system that saved it, or \
                     take the other files out of the rescue with `ckpt take`";
    let of_kind = |wanted: &dyn Fn(&ManifestEntry) -> bool| -> Vec<&str> {
        manifest
            .entries()
            .iter()
            .filter(|entry| wanted(entry))
            .map(ManifestEntry::path)
            .collect()
    };
    let links = of_kind(&|entry| matches!(entry, ManifestEntry::Link { .. }));
    if !links.is_empty() {
        blockers.push(Blocker::verdict(
            "ws/restore-links",
            format!(
                "the rescue holds {} symbolic link(s) ({}), and ckpt neither makes nor saves \
                 links on Windows. {elsewhere}",
                links.len(),
                some(&links)
            ),
        ));
    }
    let names = target
        .parent()
        .map_or(checkpoint_fs::NameSemantics::STRICTEST, |parent| {
            checkpoint_fs::name_semantics_at(parent)
        });
    match fresh_plan(manifest, names) {
        // What ckpt or Git keeps for itself is not written by any restore.
        Ok(plan) if !plan.conflicts.is_empty() => {
            let kept: Vec<&str> = plan.conflicts.iter().map(|c| c.path()).collect();
            blockers.push(Blocker::verdict(
                "ws/restore-names-protected",
                format!(
                    "the rescue holds {} path(s) with a name that Git or ckpt keeps for itself \
                     on Windows ({}). {elsewhere}",
                    kept.len(),
                    some(&kept)
                ),
            ));
        }
        Ok(_) => {}
        Err(err) => {
            // Without the way on that the other verbs name after the list.
            let what = err.message.split("to go on,").next().unwrap_or_default();
            let what: Vec<&str> = what.lines().map(str::trim).collect();
            blockers.push(Blocker::verdict(
                err.code,
                format!("{}. {elsewhere}", listed(what.join(" ").trim_end())),
            ));
        }
    }
    if has_git {
        let temporary = crate::register::admin::GITFILE_TEMP;
        let held = of_kind(&|entry| {
            let top = entry.path().split('/').next().unwrap_or_default();
            ntfs::same_name_any_case(top, temporary)
        });
        if !held.is_empty() {
            blockers.push(Blocker::verdict(
                "ws/restore-names-protected",
                format!(
                    "the rescue holds {temporary}, the name ckpt writes the tree's .git under \
                     first. Nothing was written. `--files-only` restores the files without Git"
                ),
            ));
        }
    }
    let modes = |wanted: fn(u32) -> bool| {
        of_kind(
            &|entry| matches!(entry, ManifestEntry::File { mode: Some(mode), .. } if wanted(*mode)),
        )
        .len()
    };
    let (programs, read_only) = (
        modes(|mode| mode & 0o111 != 0),
        modes(|mode| mode & 0o200 == 0),
    );
    if programs + read_only > 0 {
        notes.push(format!(
            "the rescue was saved with file modes, which Windows has not: {programs} executable \
             and {read_only} read-only file(s) come back as ordinary ones, with their bytes as \
             they were"
        ));
    }
    let root = target.to_string_lossy().encode_utf16().count() + 1;
    let long = of_kind(&|entry| root + entry.path().encode_utf16().count() > LONGEST_FOR_ALL);
    if !long.is_empty() {
        notes.push(format!(
            "{} path(s) are longer there than the {LONGEST_FOR_ALL} characters every program can \
             open ({}): they are restored, but some programs, and Git without core.longpaths, \
             will not find them. A shorter folder with --to avoids that",
            long.len(),
            some(&long)
        ));
    }
    blockers
}

/// `what` keeps the rescue from being restored whole: how its parts come back
/// one by one.
pub(super) fn by_hand(store: &Path, head: &str, what: &str) -> String {
    use checkpoint_reconcile::restore_command::{
        preview_in_store_empty_dir, render, with_recovery_store,
    };
    let log = with_recovery_store(store, || {
        let log = render("log", Some(head), None, &[], Default::default());
        log.code().unwrap_or_else(|| log.plain())
    });
    format!(
        "{what}. Nothing was written. {log} lists every checkpoint of the head. Restore each by \
         hand into an empty folder of its own, with its id in the place of the head's: {}",
        preview_in_store_empty_dir(store, head)
    )
}

/// A record that cannot be read may be of the workspace whose place or name
/// this is.
pub(super) fn damaged(
    registry: &Registry,
    listing: &crate::registry::Listing,
    target: &Path,
) -> Option<Blocker> {
    let damaged = listing.damaged.first()?;
    let file = damaged.file.split('/');
    let file = file.fold(registry.store().to_path_buf(), |at, name| at.join(name));
    Some(Blocker::cannot_tell(
        "ws/cannot-tell",
        format!(
            "a workspace record cannot be read ({}: {}), and it may be of {}, or of a folder in \
             it or above it. Put the file back as it was, or move it out of that folder if its \
             workspace is gone for good; then restore again",
            file.display(),
            damaged.reason,
            target.display()
        ),
    ))
}

/// Is the tree at `target` the one `op` placed (see [`super::is_placed`])? A
/// program can keep the folder or its marker from being read: then that is the
/// answer, not "no".
pub(super) fn is_placed(
    target: &Path,
    workspace_id: &str,
    op: &RestoreInfo,
) -> Result<bool, CheckpointError> {
    let Some(want) = &op.tree_identity else {
        return Ok(false);
    };
    let (Some(parent), Some(name)) = (target.parent(), target.file_name().and_then(|n| n.to_str()))
    else {
        return Ok(false);
    };
    let unread = |err: CheckpointError| CheckpointError {
        message: format!(
            "whether {} is the tree this restore placed cannot be told: {}",
            target.display(),
            err.message
        ),
        ..err
    };
    // Reads attributes only, so it waits for nobody.
    match std::fs::symlink_metadata(target) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(false),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false)
        }
        Err(err) => {
            return Err(unread(CheckpointError::io(
                err,
                "look at",
                JsonObject::new(),
            )))
        }
    }
    let parent = PlatformRootedDir::open(parent).map_err(unread)?;
    let tree = parent.open_child_root(name).map_err(unread)?;
    if identity_of(&parent, name).as_deref() != Some(want.as_str()) {
        return Ok(false);
    }
    let marker = read_marker_at(&tree).map_err(unread)?;
    Ok(marker.is_some_and(|m| m.workspace_id == workspace_id && m.marker_nonce == op.marker_nonce))
}

/// The container `name` in `parent` (at `parent_path`), only while it is as private as ckpt made
/// it. `None`: it is gone.
fn opened(
    parent: &PlatformRootedDir,
    parent_path: &Path,
    name: &str,
) -> Result<Option<PlatformRootedDir>, CheckpointError> {
    if parent.metadata(name)?.is_none() {
        return Ok(None);
    }
    crate::staging::reopen(parent, parent_path, name).map(Some)
}

/// Why an `--abandon` leaves the container at `path` as it is, when somebody
/// changed who may use it or made it again: the files in it can be the owner's.
pub(super) fn left_whole(
    parent_path: &Path,
    path: &Path,
) -> Result<Option<String>, CheckpointError> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let gone = std::fs::symlink_metadata(path);
    if gone.is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let parent = PlatformRootedDir::open(parent_path)?;
    match opened(&parent, parent_path, name) {
        Ok(_) => Ok(None),
        Err(err) if err.code == CHANGED => Ok(Some(format!(
            "{} is not as private as ckpt made it, so nothing in it was used, moved or removed. \
             What is in its folder `tree` can be your files: move what you need out of it",
            path.display()
        ))),
        Err(err) => Err(err),
    }
}

/// The container this run holds is still the one at `path`, as private as ckpt
/// made it.
pub(super) fn unchanged(
    parent: &PlatformRootedDir,
    path: &Path,
    held: &PlatformRootedDir,
) -> Result<(), CheckpointError> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let at = path.parent().unwrap_or(path);
    let again = crate::staging::reopen(parent, at, name)?;
    if again.identity() == held.identity() {
        return Ok(());
    }
    Err(refusal(
        "ws/restore-staging-tampered",
        format!("{} is not the folder this run made", path.display()),
        JsonObject::new(),
    ))
}

/// Remove the container at `path` if nothing but the sentinel of a placement
/// that is done is left in it.
pub(super) fn clear(path: &Path) -> Result<(), CheckpointError> {
    let (Some(parent_path), Some(name)) =
        (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Ok(());
    };
    let parent = PlatformRootedDir::open(parent_path)?;
    let Some(container) = opened(&parent, parent_path, name)? else {
        return Ok(());
    };
    if container.metadata("tree")?.is_some() {
        return Ok(());
    }
    if container.metadata(SENTINEL)?.is_some() {
        container.remove_entry(SENTINEL)?;
    }
    drop(container);
    crate::staging::remove_emptied(&parent, name)
}

/// The note that the folder is private, which the one beside it need not be.
pub(super) fn private_note(target: &Path) -> String {
    format!(
        "the folder is private to you and the system, as `ws new` makes one; `icacls {} /grant \
         'ACCOUNT:(OI)(CI)(RX)'` lets another account, named in ACCOUNT's place, read it",
        git::q(&target.to_string_lossy())
    )
}

/// `err`, which stopped the restore of the workspace `id`, with how to go on
/// when the restore is still under way and the error does not say.
pub(super) fn with_the_way_on(
    registry: &Registry,
    id: &str,
    mut err: CheckpointError,
) -> CheckpointError {
    let under_way = registry
        .resolve_name_or_id(id)
        .ok()
        .filter(|record| record.state == STATE_RESTORING);
    let Some(record) = under_way.filter(|_| !err.message.contains("ckpt ws restore")) else {
        return err;
    };
    if err.code == CHANGED {
        // Every further run meets the same folder.
        err.message = format!(
            "{}. The restore is not finished: {} lets go of it, and leaves that folder as it is",
            err.message.trim_end_matches('.'),
            advice::restore_command(registry.store(), &record, &["--abandon"])
        );
    } else {
        err.message = format!(
            "{}. The restore is not finished: {}",
            err.message.trim_end_matches('.'),
            advice::unfinished_restore(registry.store(), &record)
        );
    }
    err
}

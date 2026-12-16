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
//! - **What is private** ([`unchanged`], [`crate::staging`]): the container a run
//!   made, and the tree in it, are used and emptied only while their owner and
//!   access list are what ckpt gave them.

use super::*;
use checkpoint_fs::ntfs;
use checkpoint_reconcile::manifest::ManifestEntry;
use checkpoint_reconcile::TreeManifest;

use crate::reclaim::advice;
use crate::staging::CHANGED;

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
            if meta.permissions().readonly() {
                "is an empty folder, and read-only"
            } else {
                "is an empty folder"
            },
            format!(
                "Windows cannot put the tree in its place in one step, so it is left as it is: \
                 {}remove it with {}, or restore somewhere else with --to",
                if meta.permissions().readonly() {
                    "take that attribute off and "
                } else {
                    ""
                },
                advice::code(&advice::remove_empty_folder(&target.to_string_lossy()))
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

/// The paths that a refusal of the names in a plan is about.
fn refused_paths(err: &CheckpointError) -> Vec<String> {
    let list = |key: &str| err.detail.get(key).and_then(JsonValue::as_array);
    let (named, collide) = (list("paths"), list("collisions"));
    let text = |value: &JsonValue| value.as_str().map(str::to_string);
    let named = named.into_iter().flatten();
    let named = named.filter_map(|row| text(row.as_object()?.get("path")?));
    let collide = collide.into_iter().flatten();
    let collide = collide.filter_map(|row| row.as_object()?.get("paths")?.as_array());
    named.chain(collide.flatten().filter_map(text)).collect()
}

/// The command that takes everything but `bad` out of the rescue, by the names
/// at its top; `None` where each of them holds something of `bad`.
fn take_the_others(
    store: &Path,
    head: &str,
    manifest: &TreeManifest,
    bad: &[String],
) -> Option<String> {
    use checkpoint_reconcile::restore_command::{render, with_recovery_store, Destination, Root};
    let top = |path: &str| path.split('/').next().unwrap_or_default().to_string();
    let bad: std::collections::BTreeSet<String> = bad.iter().map(|path| top(path)).collect();
    let all: std::collections::BTreeSet<String> =
        manifest.entries().iter().map(|e| top(e.path())).collect();
    let mut rest: Vec<String> = all.difference(&bad).map(|name| git::q(name)).collect();
    if rest.is_empty() {
        return None;
    }
    // A command line has an end: the owner names the others in their place.
    if rest.len() > 40 {
        rest = vec!["'<path>'".to_string()];
    }
    let mut flags = vec!["--yes", "--"];
    flags.extend(rest.iter().map(String::as_str));
    let to = Destination {
        root: Some(Root::Template("<empty dir>")),
        accept_different_root: true,
        ..Destination::default()
    };
    let command = with_recovery_store(store, || render("take", Some(head), None, &flags, to));
    let code = command.code()?;
    Some(format!(
        "the others come out of the rescue with {code}, with the absolute path of an empty folder \
         as the value of --root"
    ))
}

/// Can Windows hold the tree `manifest` at `target` as it was saved? What it
/// cannot refuses; what it leaves out of every file is told in `notes`.
/// `rescue`: the store and the head it is in, for the command that takes the
/// rest of it.
pub(super) fn contents(
    manifest: &TreeManifest,
    target: &Path,
    rescue: (&Path, &str),
    notes: &mut Vec<String>,
) -> Vec<Blocker> {
    let of_kind = |wanted: &dyn Fn(&ManifestEntry) -> bool| -> Vec<&str> {
        manifest
            .entries()
            .iter()
            .filter(|entry| wanted(entry))
            .map(ManifestEntry::path)
            .collect()
    };
    let mut found: Vec<(&'static str, String)> = Vec::new();
    let mut bad: Vec<String> = Vec::new();
    let links = of_kind(&|entry| matches!(entry, ManifestEntry::Link { .. }));
    if !links.is_empty() {
        bad.extend(links.iter().map(|path| path.to_string()));
        found.push((
            "ws/restore-links",
            format!(
                "the rescue holds {} symbolic link(s) ({}), and ckpt neither makes nor saves \
                 links on Windows",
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
    // ckpt's marker is refused at any depth: what carries one is a workspace.
    let mut kept = of_kind(&|entry| {
        let mut parts = entry.path().split('/');
        parts.any(|part| ntfs::same_name_any_case(part, MARKER_FILE))
    });
    let plan = fresh_plan(manifest, names);
    if let Ok(plan) = &plan {
        // What ckpt or Git keeps for itself is not written by any restore.
        kept.extend(plan.conflicts.iter().map(|c| c.path()));
    }
    kept.sort_unstable();
    kept.dedup();
    if !kept.is_empty() {
        bad.extend(kept.iter().map(|path| path.to_string()));
        found.push((
            "ws/restore-names-protected",
            format!(
                "the rescue holds {} path(s) with a name that Git or ckpt keeps for itself on \
                 Windows ({})",
                kept.len(),
                some(&kept)
            ),
        ));
    }
    if let Err(err) = plan {
        bad.extend(refused_paths(&err));
        // Without the way on that the other verbs name on the last lines.
        let lines = err.message.lines().map(str::trim);
        let what: Vec<&str> = lines
            .take_while(|line| !line.starts_with("to go on,"))
            .collect();
        found.push((err.code, listed(what.join(" ").trim_end())));
    }
    let others = take_the_others(rescue.0, rescue.1, manifest, &bad);
    // Only other systems save modes and links.
    let from_elsewhere = !links.is_empty()
        || manifest
            .entries()
            .iter()
            .any(|entry| matches!(entry, ManifestEntry::File { mode: Some(_), .. }));
    let way = match (from_elsewhere, others) {
        (true, Some(others)) => {
            format!("Restore it with ckpt on the system that saved it; here {others}")
        }
        (true, None) => "Restore it with ckpt on the system that saved it".to_string(),
        (false, others) => format!(
            "Such names can be saved on Windows, but ckpt does not write them there{}. Files with \
             such a name come back with ckpt on Linux, from a copy of the store",
            others.map_or(String::new(), |others| format!("; {others}"))
        ),
    };
    let blocker = |(code, what)| {
        let message = format!("{what}. Nothing was written. {way}");
        Blocker::verdict(code, message)
    };
    let blockers = found.into_iter().map(blocker).collect();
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
    use checkpoint_reconcile::restore_command::preview_in_store_empty_dir;
    let log = advice::log_command(store, head);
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

/// The note that the folder is private, which the one beside it need not be.
pub(super) fn private_note(target: &Path) -> String {
    format!(
        "the folder is private to you and the system, as `ws new` makes one; {} lets another \
         account, named in ACCOUNT's place, read it",
        advice::code(&format!(
            "icacls {} /grant 'ACCOUNT:(OI)(CI)(RX)'",
            git::q(&target.to_string_lossy())
        ))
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

//! The marker and the record on Windows, where two stores may want one folder.
//!
//! Each store has its own lock, so two can look at one folder at once, find it
//! free, and go on. The marker decides: it is put only where nothing is, or in
//! place of exactly what was read under the lock ([`mark`]), and once the
//! record is written the marker must still be this workspace's ([`record`]).
//! A marker that names another store's workspace without a record may be of an
//! adopt that is about to write it, so that store is asked once more after the
//! marker was replaced. Whichever of the two writes its record second sees the
//! other: at most one workspace is ready, and where both withdraw, none is.
//!
//! What is left: an adopt that is killed between its record and its last look
//! at the marker, at the moment another store took the folder. Its store has a
//! ready record whose marker names the other's workspace, which every verb that
//! changes a tree refuses.

use std::io::Read as _;

use checkpoint_format::seam::pause_point;
use checkpoint_fs::{wait_limit::with_reserve, Existing};

use super::claims::of_another_store;
use super::*;

/// What an adopt knows of the folder it holds open.
pub(in crate::registry) struct Held {
    tree: PathBuf,
    store: PathBuf,
    /// The marker's bytes, as read under the store's lock.
    was: Option<Vec<u8>>,
    /// What they say, when that names no workspace of this store.
    theirs: Option<Marker>,
    /// The marker that this adopt put there.
    put: Option<Vec<u8>>,
}

impl Held {
    pub(super) fn new(
        tree: &Path,
        store: &Path,
        was: Option<Vec<u8>>,
        theirs: Option<Marker>,
    ) -> Held {
        Held {
            tree: tree.to_path_buf(),
            store: store.to_path_buf(),
            was,
            theirs,
            put: None,
        }
    }

    pub(in crate::registry) fn marker(&self) -> MarkerRead {
        let read = self.was.as_deref().map(Marker::parse);
        read.map_or(MarkerRead::Absent, |marker| {
            marker.map_or(MarkerRead::Foreign, MarkerRead::Valid)
        })
    }
}

/// Accept the marker that has exactly `bytes`.
fn still(bytes: &[u8]) -> impl Fn(Existing<'_>) -> Result<(), CheckpointError> + '_ {
    move |existing| {
        let mut found = Vec::new();
        let read = match existing {
            Existing::File(file) => file
                .take(MARKER_BUDGET.bytes + 1)
                .read_to_end(&mut found)
                .is_ok(),
            _ => false,
        };
        if read && found == bytes {
            Ok(())
        } else {
            Err(refusal(
                "ws/busy",
                "the marker is not the one that was read",
                JsonObject::new(),
            ))
        }
    }
}

/// Put `bytes` as the marker of the folder, in place of nothing but what was
/// read under the lock.
pub(in crate::registry) fn mark(tree: &mut HeldTree, bytes: &[u8]) -> Result<(), CheckpointError> {
    pause_point("ws-adopt:claimed-before-mark");
    let HeldTree { dir, held } = tree;
    let put = match &held.was {
        None => dir.durable_write_noreplace(MARKER_FILE, bytes, None, PublishOptions::DURABLE),
        Some(was) => dir.durable_write_replacing(
            MARKER_FILE,
            bytes,
            None,
            PublishOptions::DURABLE,
            &still(was),
        ),
    };
    put.map_err(|err| unmarked(&held.tree, err))?;
    held.put = Some(bytes.to_vec());
    let (Some(theirs), Some(was)) = (&held.theirs, &held.was) else {
        return Ok(());
    };
    match of_another_store(theirs, was, &held.tree, &held.store) {
        Ok(()) => Ok(()),
        Err(error) => Err(withdrawn(with_reserve(|| put_back(dir, held)), error)),
    }
}

/// Write `record` for the folder, whose marker names it. `previous` is the
/// record of the same workspace as it was.
pub(in crate::registry) fn record(
    registry: &Registry,
    authority: &PlatformRootedDir,
    tree: &HeldTree,
    record: &Record,
    previous: Option<&Record>,
) -> Result<(), CheckpointError> {
    let HeldTree { dir, held } = tree;
    if let Err(error) = registry.write_record(authority, record) {
        return Err(unrecorded(registry, tree, record, error));
    }
    let Err(error) = is_its_marker(dir, held, record) else {
        return Ok(());
    };
    let undone = with_reserve(|| {
        match previous {
            Some(previous) => registry.write_record(authority, previous)?,
            None => authority.remove_entry(&Registry::rel(&record.workspace_id))?,
        }
        put_back(dir, held)
    });
    Err(withdrawn(undone, error))
}

/// The folder is where its record says, and its marker names the workspace.
fn is_its_marker(
    dir: &PlatformRootedDir,
    held: &Held,
    record: &Record,
) -> Result<(), CheckpointError> {
    let marker = dir.read_file_bounded(MARKER_FILE, MARKER_BUDGET)?;
    let marker = marker.as_deref().and_then(Marker::parse);
    let its = marker.is_some_and(|m| {
        m.workspace_id == record.workspace_id && m.marker_nonce == record.marker_nonce
    });
    if its && same_path(&dir.real_path()?, &held.tree) {
        return Ok(());
    }
    Err(refusal(
        "ws/busy",
        format!(
            "{} was moved, or registered by another store, while it was adopted",
            held.tree.display()
        ),
        detail([(
            "path",
            JsonValue::from(held.tree.to_string_lossy().as_ref()),
        )]),
    ))
}

/// Put back the marker that this adopt replaced, or take its own away. One
/// that somebody else has put there since stays.
fn put_back(dir: &PlatformRootedDir, held: &Held) -> Result<(), CheckpointError> {
    let Some(put) = &held.put else {
        return Ok(());
    };
    let found = dir.read_file_bounded(MARKER_FILE, MARKER_BUDGET)?;
    if found.as_ref() != Some(put) {
        return Ok(());
    }
    match &held.was {
        Some(was) => dir
            .durable_write_replacing(MARKER_FILE, was, None, PublishOptions::DURABLE, &still(put))
            .map(drop),
        None => dir.remove_entry_no_xdev_guarded(MARKER_FILE, &still(put)),
    }
}

/// The folder is nobody's of this store after all: `error`, and what was undone.
fn withdrawn(undone: Result<(), CheckpointError>, mut error: CheckpointError) -> CheckpointError {
    let said = error.message.clone();
    let said = said
        .strip_suffix(". Nothing was registered and the folder was not changed")
        .unwrap_or(&said);
    error.message = match undone {
        Ok(()) => format!("{said}. Nothing was registered here; look at the folder and try again"),
        Err(left) => format!(
            "{said}. That could not be undone ({}): run the command again once the folder is not \
             in use",
            left.message
        ),
    };
    error
}

fn read_only(tree: &Path) -> bool {
    std::fs::symlink_metadata(tree.join(MARKER_FILE))
        .is_ok_and(|meta| meta.permissions().readonly())
}

fn unmarkable(tree: &Path) -> CheckpointError {
    let marker = tree.join(MARKER_FILE);
    let why = if read_only(tree) {
        format!(
            "it is read-only, which `attrib -R {}` takes off",
            advice::quoted(&marker.to_string_lossy())
        )
    } else {
        "another program has it open, or you may not change it".to_string()
    };
    no(
        "ws/marker-locked",
        tree,
        format!(
            "the marker {} could not be replaced: {why}",
            marker.display()
        ),
    )
}

/// The marker could not be put in its place: say what stands there.
fn unmarked(tree: &Path, error: CheckpointError) -> CheckpointError {
    let of = |key: &str| error.detail.get(key).and_then(JsonValue::as_str);
    match error.code {
        "EEXIST" | "ws/busy" => no(
            "ws/busy",
            tree,
            format!(
                "{} was marked by another store, or its marker changed, while it was looked at",
                tree.display()
            ),
        ),
        "EACCES" if of("path") == Some(MARKER_FILE) => unmarkable(tree),
        _ => error,
    }
}

/// The record of the folder could not be written, and its marker perhaps was:
/// put back what was there before, unless the record is there after all.
fn unrecorded(
    registry: &Registry,
    tree: &HeldTree,
    record: &Record,
    mut error: CheckpointError,
) -> CheckpointError {
    let done = with_reserve(|| {
        let there = registry.list()?.records.into_iter().any(|r| {
            r.workspace_id == record.workspace_id
                && same_path(Path::new(&r.path), Path::new(&record.path))
        });
        if !there {
            put_back(&tree.dir, &tree.held)?;
        }
        Ok::<bool, CheckpointError>(!there)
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

//! Read-only workspace identity binding for ordinary status. A marker is a
//! locator, not authority: its store, record, nonce and canonical tree path
//! must agree before a workspace head can be selected. Where a tree has none,
//! the id in Git's own folder of a linked worktree
//! ([`crate::registry::worktree`]) is one, under the same checks.

use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{parse_json_bytes, CheckpointError, JsonObject};
use checkpoint_fs::{ByteBudget, PlatformRootedDir};

use crate::registry::worktree::by_id;
use crate::registry::{
    canonical_tree, liveness, MarkerState, Record, Registry, MARKER_FILE, REGISTRY_SCHEMA,
    STATE_READY,
};

struct StatusMarker {
    workspace_id: String,
    /// `None`: it is not the file in the tree but the id in Git's folder.
    nonce: Option<String>,
    store: PathBuf,
}

fn invalid(message: impl Into<String>) -> CheckpointError {
    refusal("ws/status-identity", message, JsonObject::new())
}

fn marker(root: &Path) -> Result<Option<StatusMarker>, CheckpointError> {
    let Some(bytes) = PlatformRootedDir::open(root)?.read_file_bounded(
        MARKER_FILE,
        ByteBudget {
            role: "workspace-status-marker",
            bytes: 16 * 1024,
        },
    )?
    else {
        return Ok(by_id(root).map(|(store, record)| StatusMarker {
            workspace_id: record.workspace_id,
            nonce: None,
            store,
        }));
    };
    let parse = || {
        let value = parse_json_bytes(&bytes).ok()?;
        let object = value.as_object()?;
        if object.get("schema")?.as_int()? != REGISTRY_SCHEMA {
            return None;
        }
        let workspace_id = object.get("workspace_id")?.as_str()?.to_owned();
        let nonce = object.get("marker_nonce")?.as_str()?.to_owned();
        let store = PathBuf::from(object.get("store")?.as_str()?);
        if workspace_id.is_empty() || nonce.is_empty() || !store.is_absolute() {
            return None;
        }
        Some(StatusMarker {
            workspace_id,
            nonce: Some(nonce),
            store,
        })
    };
    parse().map(Some).ok_or_else(|| {
        invalid(if cfg!(target_os = "macos") {
            "the workspace marker is invalid. Supply the intended store's absolute path with \
             --store to inspect the registry. Repairing the marker requires a platform that supports workspace adoption."
        } else if cfg!(windows) {
            "the workspace marker is invalid; `ws adopt` with this folder's path and, as --store, \
             the store of its project repairs it"
        } else {
            "the workspace marker is invalid; use `ckpt ws adopt <path>` with its project store to repair the registration"
        })
    })
}

/// Is `dir` a workspace, by a marker, also one that cannot be read, or by the id
/// of a linked worktree?
pub fn says_workspace(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(MARKER_FILE)).is_ok() || by_id(dir).is_some()
}

/// The registered worktree that `dir` is in, by the id in Git's folder of it.
pub fn worktree_around(dir: &Path) -> Option<PathBuf> {
    let around = dir.ancestors().find(|dir| by_id(dir).is_some());
    around.map(Path::to_path_buf)
}

/// Locate the store named by a valid workspace marker at `root`, if present.
/// This only discovers a candidate: [`crate::workspace_status`] also checks
/// its registry before comparing any saved data. Never follows a marker link.
pub fn workspace_store(root: &Path) -> Result<Option<PathBuf>, CheckpointError> {
    Ok(marker(root)?.map(|marker| marker.store))
}

/// What the marker at the root of a tree says of it.
#[derive(Debug)]
pub enum TreeMarker {
    /// There is none.
    None,
    /// The tree is this workspace of the project of `store`.
    Workspace { store: PathBuf, record: Box<Record> },
    /// The store the marker names does not know this tree: it is a copy of a
    /// workspace, or what is left of one.
    Unlisted { store: PathBuf },
}

/// Is the tree at `root` a workspace, and which? An error when the marker or
/// the store that it names cannot say.
pub fn tree_marker(root: &Path) -> Result<TreeMarker, CheckpointError> {
    let Some(marker) = marker(root)? else {
        return Ok(TreeMarker::None);
    };
    let store = marker.store;
    let cannot_tell = |why: String| {
        invalid(format!(
            "{} has a workspace marker ({}) that names the store {}, and {why}",
            root.display(),
            if marker.nonce.is_some() {
                MARKER_FILE
            } else {
                "an id in Git's folder of it"
            },
            store.display()
        ))
    };
    std::fs::metadata(&store).map_err(|err| cannot_tell(format!("that cannot be read: {err}")))?;
    let listing = Registry::open(&store).list()?;
    let its_own = listing.records.into_iter().find(|record| {
        record.workspace_id == marker.workspace_id && !crate::registry::is_history(&record.state)
    });
    let canonical = canonical_tree(root)?;
    match its_own {
        // Its own tree is somewhere else, with its marker: this is a copy. (A
        // workspace that was moved leaves nothing where it was.)
        Some(record)
            if canonical_tree(Path::new(&record.path)).is_ok_and(|at| at != canonical)
                && liveness(&record).marker == MarkerState::Ok =>
        {
            Ok(TreeMarker::Unlisted { store })
        }
        Some(record) => Ok(TreeMarker::Workspace {
            store,
            record: Box::new(record),
        }),
        None if listing.damaged.is_empty() => Ok(TreeMarker::Unlisted { store }),
        None => Err(cannot_tell("its workspace registry is damaged".to_string())),
    }
}

/// `None` means an unmanaged project, whose current project head applies.
/// Registered workspaces always return their own head name, even when that
/// head does not yet exist; absence must never fall back to the project head.
/// The record is returned whole (its id is the head name).
pub(crate) fn registered(root: &Path, store: &Path) -> Result<Option<Record>, CheckpointError> {
    let marker = marker(root)?;
    let canonical_root = canonical_tree(root)?;
    let registry = Registry::open(store);
    let listing = registry.list()?;
    if let Some(marker) = &marker {
        // The store that the project had before it was moved, or this one by
        // another path (HAZARDS H199). A look changes nothing, so one that cannot
        // be told is answered too.
        let its_own = |record: &&Record| {
            record.workspace_id == marker.workspace_id && registry.other_store(record).is_none()
        };
        if !registry.is_at(&marker.store) && !listing.records.iter().any(|record| its_own(&record))
        {
            return Err(invalid(
                "the workspace marker names another store; use its project store for status",
            ));
        }
    }
    let mut at_path: Vec<_> = listing
        .records
        .iter()
        // Reclaimed records are history. A newly adopted tree at the same
        // path has a fresh identity and must not conflict with that history.
        .filter(|record| !crate::registry::is_history(&record.state))
        // A recycle's new record shares the tree's path with the old one
        // until it finishes: the old one answers for the tree meanwhile.
        .filter(|record| {
            !(record.state == crate::registry::STATE_CREATING && record.recycled_from.is_some())
        })
        .filter(|record| {
            canonical_tree(Path::new(&record.path)).ok().as_ref() == Some(&canonical_root)
        })
        .collect();
    // One that waits in the trash area, say, has its old path in its record, and
    // Git can have made another worktree there.
    if at_path.iter().any(|record| record.state == STATE_READY) {
        at_path.retain(|record| record.state == STATE_READY);
    }
    if at_path.len() > 1 {
        return Err(invalid("multiple workspace registrations name this tree"));
    }
    match (marker, at_path.first()) {
        (Some(marker), Some(record))
            if marker.workspace_id == record.workspace_id
                && record.state == STATE_READY
                && match &marker.nonce {
                    Some(nonce) => *nonce == record.marker_nonce,
                    None => liveness(record).is_ok(),
                } =>
        {
            Ok(Some((*record).clone()))
        }
        (None, Some(record)) if record.state == STATE_READY && liveness(record).is_ok() => {
            Ok(Some((*record).clone()))
        }
        (None, None) if listing.damaged.is_empty() => Ok(None),
        (None, None) => Err(invalid(
            "the workspace registry is damaged, so this tree's saved head cannot be established",
        )),
        _ if cfg!(windows) => Err(invalid(format!(
            "the workspace marker and ready registry record do not agree on this tree; {} repairs \
             the registration",
            crate::reclaim::advice::adopt_command(store, &canonical_root.to_string_lossy())
        ))),
        _ => Err(invalid(if cfg!(target_os = "macos") {
            "the workspace marker and ready registry record do not agree on this tree. Use `ckpt ws list --store <dir>` with the project store to inspect the registration."
        } else {
            "the workspace marker and ready registry record do not agree on this tree; use `ckpt ws adopt <path>` with its project store to repair the registration"
        })),
    }
}

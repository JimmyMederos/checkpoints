//! `ckpt ws save` and `ckpt ws reclaim`: Workspaces v1 build-order step 4.
//!
//! Reclaiming a workspace is the one act in this tool that deletes a whole
//! working tree, so it is built as rescue-before-destroy with a durable,
//! resumable record. In one line: save everything valuable to the
//! workspace's own head, verify the save, record the intent, rename the
//! tree into a trash area on the same volume (freeing its path at once),
//! verify again, delete it through an open handle, witness that it is gone,
//! and record the bytes freed. The steps and their crash seams are in
//! [`engine`]; the content classes are the ones `ws status` reports:
//!
//! - project data (and git-tracked files) are saved, then removed;
//! - what `.ckptignore` names is removed without rescue, and its bytes are
//!   reported first;
//! - a path that cannot be read refuses the whole reclaim (exit 3);
//! - what version control would lose refuses it (see [`vcs`]), including
//!   repositories hidden under an ignored path and uncommitted edits to
//!   tracked files there;
//! - a mount point anywhere in the tree refuses it ([`mounts`]), and the
//!   delete never crosses one;
//! - every saved file's content is compared with the rescue on the handle
//!   the delete removes (H75); H101 is an accepted limitation and H76 has residual
//!   limits. This legacy executor is experimental and cannot guarantee
//!   preservation against concurrent writers or namespace mutation.
//!
//! # The two-part API
//!
//! [`plan`] only looks: it classifies the tree, asks git, and returns what
//! a reclaim would do and every reason it would refuse ([`Blocker`]). It
//! writes nothing, so `--dry-run` and the consequence-first refusal share it.
//! [`execute`] acts on a plan that has no blockers.
//!
//! # Trash area
//!
//! `<parent of the tree>/.ckpt-trash/<op id>`. The parent is on the tree's
//! own volume by construction (checked: a tree that is a mount point of its
//! own refuses before anything is written), so the rename is atomic and the
//! original path is free the moment it lands.

pub mod cleanup;
pub mod delete;
mod engine;
pub mod mounts;
mod rescue;
pub mod vcs;

use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_store::{random_bytes_from, GetrandomSource};

pub use engine::{
    execute, move_back, purge, purge_not_begun, quarantine, ReclaimReport, StaleOptions,
};
pub(crate) use engine::{identity_text, manifest_totals, SPLIT_RESCUE_NOTE};
pub(crate) use rescue::{
    check_tree, marker_agrees, require_live, require_project_head, save_and_tag, verify_objects,
};
pub use rescue::{
    head_name, save_workspace, ObjectsVerified, SaveNotice, SaveOutcome, SaveReceipt, StoreIdentity,
};
pub use vcs::{
    blockers as vcs_blockers, Blocker, GitReclaim, Storage, VcsReclaim, CANNOT_TELL_CODES,
};

use crate::git::Vcs;
use crate::registry::{
    Record, Registry, STATE_DAMAGED, STATE_READY, STATE_RECLAIMED, STATE_RECLAIMING,
};
use crate::saved::Saved;
use crate::status::{workspace_status_against, WorkspaceStatus};

/// The trash directory created beside a tree being reclaimed.
pub const TRASH_DIR: &str = ".ckpt-trash";

/// Document schema of the plan and report JSON.
pub const RECLAIM_SCHEMA: i64 = 1;

/// Availability is not a concurrency guarantee. Kept in machine receipts as
/// well as human plans so embeddings cannot confuse this executor with the broker.
pub const LEGACY_SAFETY_WARNING: &str = "EXPERIMENTAL legacy reclaim: H101 (accepted: only a hostile same-user process reaches it) and H76 have documented residual limits. Stop writers and namespace changes before use; neither --dry-run nor a rescue proves concurrency safety. Prefer save and recovery into a fresh directory.";

pub fn legacy_safety() -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("availability", JsonValue::from("experimental")),
        ("implementation", JsonValue::from("legacy")),
        ("concurrent_writers_supported", JsonValue::Bool(false)),
        ("quiescence_verified", JsonValue::Bool(false)),
        ("protected_broker", JsonValue::Bool(false)),
        ("open_hazards", JsonValue::Array(Vec::new())),
        (
            "accepted_hazards",
            JsonValue::Array(vec![JsonValue::from("H101")]),
        ),
        (
            "residual_hazards",
            JsonValue::Array(vec![JsonValue::from("H76")]),
        ),
        ("warning", JsonValue::from(LEGACY_SAFETY_WARNING)),
    ]))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ReclaimOptions {
    /// The owner's statement that commits left on a branch in a shared
    /// repository are intended (see [`vcs`]).
    pub keep_branch: bool,
    /// The plan is for a stale reclaim (`ws reclaim --stale`), which may
    /// pick up a stale reclaim that stopped before its move. An ordinary
    /// reclaim refuses one (H113).
    pub stale: bool,
}

/// What the rescue will have to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RescueState {
    /// The workspace head already holds the tree exactly.
    Already { checkpoint: String },
    /// The head holds an older state: a new checkpoint will be written.
    New {
        added: u64,
        modified: u64,
        removed: u64,
        sample: Vec<String>,
    },
    /// The workspace has never been saved: its first checkpoint.
    First,
    /// The comparison could not be completed.
    Unknown { reason: String },
}

/// A fresh reclaim (or one resumed with the tree still in place), planned.
#[derive(Debug, Clone)]
pub struct ReclaimPlan {
    pub record: Record,
    /// The operation id this reclaim will run under (an earlier one when
    /// resuming in place).
    pub op: String,
    pub resumed_in_place: bool,
    pub keep_branch: bool,
    /// The workspace's head: where the rescue goes.
    pub head: String,
    /// `None` only when the tree could not even be opened.
    pub status: Option<WorkspaceStatus>,
    pub rescue: RescueState,
    pub vcs: VcsReclaim,
    pub trash_path: PathBuf,
    pub blockers: Vec<Blocker>,
}

/// Where a reclaim that already began stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    /// The tree is in the trash area.
    InTrash,
    /// The tree is in neither place: it was deleted, or removed by hand.
    Gone,
}

/// A reclaim that already began and has no tree left in place.
#[derive(Debug, Clone)]
pub struct ResumePlan {
    pub record: Record,
    pub location: Location,
    pub note: String,
}

/// What `plan` found.
#[derive(Debug, Clone)]
pub enum Plan {
    Fresh(Box<ReclaimPlan>),
    Resume(Box<ResumePlan>),
    AlreadyReclaimed(Box<Record>),
}

fn new_op() -> Result<String, CheckpointError> {
    let bytes = random_bytes_from(&GetrandomSource, 8)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn paths_overlap_inside(tree: &Path, other: &str) -> bool {
    let other = Path::new(other);
    other != tree && other.starts_with(tree)
}

/// An interrupted restore (`restore/restore-intent.json` in `store`) whose
/// directory is this workspace or lies inside it. Reclaiming deletes that
/// directory, after which `--continue` and `--abort` have nothing to act on and
/// the record blocks `ckpt save` and every restore for good, so the reclaim
/// refuses until the restore is finished, undone, or the record is moved aside
/// by hand. Reads the record; changes nothing.
pub(crate) fn interrupted_restore_blocker(store: &Path, tree: &Path) -> Option<Blocker> {
    use checkpoint_reconcile::{
        inspect_intent, interrupted_restore_advice, release_record_by_hand, RestoreInspection,
    };
    let control_dir = store.join("restore");
    let RestoreInspection::Incomplete(prior) = inspect_intent(&control_dir).ok()? else {
        return None;
    };
    let recorded = prior.root.strip_prefix(r"\\?\").unwrap_or(&prior.root);
    let root = PathBuf::from(recorded);
    let real_tree = std::fs::canonicalize(tree).unwrap_or_else(|_| tree.to_path_buf());
    let real_tree = PathBuf::from(
        real_tree
            .to_string_lossy()
            .strip_prefix(r"\\?\")
            .map(str::to_string)
            .unwrap_or_else(|| real_tree.to_string_lossy().into_owned()),
    );
    if !(root == real_tree
        || root.starts_with(&real_tree)
        || root == tree
        || root.starts_with(tree))
    {
        return None;
    }
    let advice = interrupted_restore_advice(&prior, &control_dir);
    let way = match &prior.lineage {
        Some(lineage) => format!(
            "Finish or undo it first: `ckpt {verb} --continue` or `ckpt {verb} --abort` (add \
             --dry-run to look). If you mean to let go of it instead, {}",
            release_record_by_hand(&prior, &control_dir),
            verb = lineage.target.verb
        ),
        None => advice.recover.clone(),
    };
    Some(Blocker::verdict(
        "ws/restore-interrupted-here",
        format!(
            "a restore into {} (inside this workspace) was interrupted and its record is in the \
             store at {}. Reclaiming the workspace deletes that directory, after which \
             `--continue` and `--abort` could not act on it and the record would block `ckpt \
             save` and every restore from this store. {way}",
            root.display(),
            control_dir
                .join(checkpoint_reconcile::describe::RESTORE_INTENT_FILE)
                .display(),
        ),
    ))
}

/// Look at `record` and say what reclaiming it would do. Writes nothing.
pub fn plan(
    registry: &Registry,
    record: Record,
    options: &ReclaimOptions,
) -> Result<Plan, CheckpointError> {
    // Written by the linked-worktree prototype (archived at tag
    // `archive/prototypes-2026-11-02`, not on main). Its operations are only resolvable
    // by that prototype's own tools; ordinary reclaim must never plan or
    // resume one. Keep this guard: users may have registries it wrote.
    if record.backend == "broker-linked-prototype" {
        return Err(refusal(
            "ws/vcs-unsupported",
            "this workspace belongs to the explicit linked broker prototype",
            JsonObject::new(),
        ));
    }
    match record.state.as_str() {
        STATE_RECLAIMED => return Ok(Plan::AlreadyReclaimed(Box::new(record))),
        STATE_DAMAGED => {
            return Err(refusal(
                "ws/reclaim-damaged",
                format!(
                    "the earlier reclaim of {} ended with its tree gone and its rescue not \
                     whole ({}). It is not retried: check the store, then ask for help rather \
                     than reclaiming again",
                    record.name,
                    record
                        .reclaim
                        .as_ref()
                        .and_then(|i| i.note.as_deref())
                        .unwrap_or("no detail was recorded")
                ),
                JsonObject::from([(
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                )]),
            ))
        }
        // A stale reclaim's quarantine is finished by its purge, never by
        // an ordinary reclaim (docs/HAZARDS.md, Agent-box reclaim).
        crate::registry::STATE_QUARANTINED => return Err(engine::quarantine_pending(&record)),
        crate::registry::STATE_HELD => {
            return Err(refusal(
                "ws/stale-held",
                format!(
                    "{} is held in the trash area ({}); nothing deletes it. `ckpt ws reclaim {} \
                     --move-back` returns it",
                    record.name,
                    record
                        .reclaim
                        .as_ref()
                        .and_then(|i| i.note.as_deref())
                        .unwrap_or("no reason was recorded"),
                    record.name
                ),
                JsonObject::from([(
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                )]),
            ))
        }
        crate::registry::STATE_CREATING => {
            return Err(refusal(
                "ws/creating",
                format!(
                    "{} is still being created (`ckpt ws new`); finish it with `ckpt ws new {} \
                     --continue` (or undo it with `--abandon`) before reclaiming it",
                    record.name, record.name
                ),
                JsonObject::from([(
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                )]),
            ))
        }
        crate::registry::STATE_RECYCLING => {
            return Err(refusal(
                "ws/recycling",
                format!(
                    "{}'s tree is being recycled into workspace `{}`; finish that with `ckpt ws \
                     new {} --continue` (or `--abandon`)",
                    record.name,
                    record
                        .recycle
                        .as_ref()
                        .map_or("?", |r| r.into_name.as_str()),
                    record
                        .recycle
                        .as_ref()
                        .map_or("?", |r| r.into_name.as_str()),
                ),
                JsonObject::from([(
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                )]),
            ))
        }
        crate::registry::STATE_RECYCLED => {
            return Err(refusal(
                "ws/recycled",
                format!(
                    "{}'s tree was recycled into workspace `{}`, which has it now; there is no \
                     tree of {} to reclaim. Its rescue comes back elsewhere with `ckpt ws \
                     restore {} --to <dir>`",
                    record.name,
                    record
                        .recycle
                        .as_ref()
                        .map_or("?", |r| r.into_name.as_str()),
                    record.name,
                    record.workspace_id
                ),
                JsonObject::from([(
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                )]),
            ))
        }
        crate::registry::STATE_RESTORING => {
            return Err(refusal(
                "ws/restoring",
                format!(
                    "{} is being restored (`ckpt ws restore`); finish it with `ckpt ws restore {} \
                     --yes` before reclaiming it again",
                    record.name, record.name
                ),
                JsonObject::from([(
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                )]),
            ))
        }
        STATE_RECLAIMING => {
            if let Some(resume) = resume_location(&record)? {
                return Ok(Plan::Resume(Box::new(resume)));
            }
            // In place, with a stale reclaim's `due_at`: its quarantine was
            // interrupted before the move. Only a stale run continues it.
            if !options.stale && record.reclaim.as_ref().is_some_and(|i| i.due_at.is_some()) {
                return Err(engine::quarantine_pending(&record));
            }
        }
        _ => {}
    }
    let existing_op = match (&record.state[..], &record.reclaim) {
        (STATE_RECLAIMING, Some(info)) => Some(info.op.clone()),
        _ => None,
    };
    let op = match &existing_op {
        Some(op) => op.clone(),
        None => new_op()?,
    };
    let head = head_name(&record.workspace_id).to_string();
    let tree = PathBuf::from(&record.path);
    let trash_path = tree
        .parent()
        .map(|p| p.join(TRASH_DIR).join(&op))
        .unwrap_or_else(|| PathBuf::from(TRASH_DIR).join(&op));
    let mut blockers: Vec<Blocker> = Vec::new();
    let mut plan = ReclaimPlan {
        resumed_in_place: existing_op.is_some(),
        keep_branch: options.keep_branch,
        head: head.clone(),
        status: None,
        rescue: RescueState::Unknown {
            reason: "not looked at".to_string(),
        },
        vcs: VcsReclaim::None,
        trash_path,
        blockers: Vec::new(),
        op,
        record: record.clone(),
    };

    if let Err(err) = rescue::require_live(&record) {
        blockers.push(Blocker::from_code(err.code, err.message));
        plan.blockers = blockers;
        return Ok(Plan::Fresh(Box::new(plan)));
    }
    let store = registry.store();
    let status = workspace_status_against(&tree, store, Some(&head))?;

    // Cannot tell: any unreadable path (or a head that cannot be compared).
    if status.classification.is_cannot_tell() {
        let first: Vec<String> = status
            .classification
            .cannot_tell
            .iter()
            .take(3)
            .map(|p| format!("{} ({})", p.path, p.code))
            .collect();
        blockers.push(Blocker::cannot_tell(
            "ws/cannot-tell",
            format!(
                "{} path(s) could not be read or classified, so the tree cannot be shown to be \
                 safe to delete: {}",
                status.classification.cannot_tell.len(),
                first.join(", ")
            ),
        ));
    }
    plan.rescue = match &status.saved {
        Saved::Saved { checkpoint, .. } => RescueState::Already {
            checkpoint: checkpoint.clone(),
        },
        Saved::Unsaved(unsaved) => RescueState::New {
            added: unsaved.added,
            modified: unsaved.modified,
            removed: unsaved.removed,
            sample: unsaved.sample.clone(),
        },
        Saved::NoHead => RescueState::First,
        Saved::NoStore => {
            blockers.push(Blocker::verdict(
                "ws/no-store",
                format!("there is no checkpoint store at {}", store.display()),
            ));
            RescueState::Unknown {
                reason: "no store".to_string(),
            }
        }
        Saved::CannotTell { reason } => {
            if !status.classification.is_cannot_tell() {
                blockers.push(Blocker::cannot_tell(
                    "ws/cannot-tell",
                    format!("the saved state cannot be compared: {reason}"),
                ));
            }
            RescueState::Unknown {
                reason: reason.clone(),
            }
        }
    };

    // The store must not be inside what is about to be deleted.
    let store_abs = checkpoint_fs::lexical_resolve(store);
    let store_real = std::fs::canonicalize(store).unwrap_or(store_abs);
    if store_real.starts_with(&tree) {
        blockers.push(Blocker::verdict(
            "ws/store-inside-tree",
            format!(
                "the checkpoint store {} is inside this tree: reclaiming it would delete the \
                 rescue with it",
                store_real.display()
            ),
        ));
    }
    if let Some(blocker) = interrupted_restore_blocker(store, &tree) {
        blockers.push(blocker);
    }
    // Other protected metadata would be deleted without rescue.
    let nested: Vec<&str> = status
        .protected
        .iter()
        .map(String::as_str)
        .filter(|p| !status.protected_in_ignored.iter().any(|q| q == p))
        .filter(|p| {
            // The root's own `.git` and marker are handled elsewhere (the
            // VCS probe, the marker check); another workspace's marker is
            // reported as that workspace; the store as the store.
            !matches!(*p, ".git" | ".jj" | ".sl")
                && Path::new(p).file_name().and_then(|n| n.to_str())
                    != Some(crate::registry::MARKER_FILE)
                && !store_real.starts_with(tree.join(p))
        })
        .collect();
    if !nested.is_empty() {
        blockers.push(Blocker::verdict(
            "ws/nested-vcs",
            format!(
                "protected version-control metadata deeper in the tree would be deleted without \
                 rescue (a nested repository's history is not saved): {}",
                nested
                    .iter()
                    .take(5)
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    // Another registered workspace living inside this one.
    let inner: Vec<String> = registry
        .list()?
        .records
        .into_iter()
        .filter(|r| {
            r.workspace_id != record.workspace_id
                && !crate::registry::is_history(&r.state)
                && paths_overlap_inside(&tree, &r.path)
        })
        .map(|r| r.name)
        .collect();
    if !inner.is_empty() {
        blockers.push(Blocker::verdict(
            "ws/contains-workspace",
            format!(
                "registered workspace(s) live inside this tree: {}. Reclaim them first",
                inner.join(", ")
            ),
        ));
    }
    // A mount point anywhere in the tree (ignored directories included:
    // they are deleted too) is somebody else's data. Nothing is written
    // before this is known. The status already said the tree cannot be read
    // when it could not; one such blocker is enough.
    blockers.extend(mounts::scan_tree(&tree).blockers(blockers.iter().any(|b| b.cannot_tell)));
    // The delete must be able to make the kernel refuse to cross a mount. A
    // system that cannot says so plainly, before anything is saved or moved.
    if !checkpoint_fs::mounts::can_refuse_to_cross_mounts() {
        blockers.push(Blocker::verdict(
            "ws/mount-guard-unavailable",
            "this system cannot be made to refuse to cross a mount point while deleting \
             (the kernel needs openat2 with RESOLVE_NO_XDEV: Linux 5.6 or newer), so reclaim \
             will not delete a tree here. Nothing was changed",
        ));
    }
    // Version control, and the history that sits where the walk does not look.
    let (history, vcs_facts) = history_blockers(&tree, &status, options.keep_branch);
    plan.vcs = vcs_facts;
    blockers.extend(history);

    plan.status = Some(status);
    plan.blockers = blockers;
    Ok(Plan::Fresh(Box::new(plan)))
}

/// The refusals about HISTORY that exists nowhere else: version-control
/// metadata hidden under an ignored path, tracked files git was told not to
/// watch or that have uncommitted edits under an ignored path, untracked
/// files git does not ignore under an ignored path, and the repository's own
/// state (unpushed commits and the rest). The plan asks them before anything is written; a reclaim asks them
/// again after the tree has moved into the trash, because a commit or an edit
/// can land in between.
/// Returns the blockers and the version-control facts behind them.
pub(crate) fn history_blockers(
    tree: &Path,
    status: &WorkspaceStatus,
    keep_branch: bool,
) -> (Vec<Blocker>, VcsReclaim) {
    let mut blockers: Vec<Blocker> = Vec::new();
    // Protected metadata beneath an IGNORED path: the walk prunes the
    // directory above it, so a nested repository there is never listed and
    // would be deleted with its history. Its own refusal, naming the path.
    if !status.protected_in_ignored.is_empty() {
        blockers.push(Blocker::verdict(
            "ws/nested-vcs-ignored",
            format!(
                "version-control metadata inside an ignored directory would be deleted \
                 without rescue, and its history exists nowhere else unless you know it \
                 does: {}. `.ckptignore` ignores the directory above it, so it is neither \
                 saved nor looked at; push or move the repository out, or stop ignoring \
                 its directory",
                status
                    .protected_in_ignored
                    .iter()
                    .take(5)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    // An entry left at a private aside name by a removal or a restore that
    // stopped, anywhere, ignored paths included: its original name is
    // recorded nowhere, so it can be neither rescued as itself nor deleted
    // as build output (H136).
    if !status.aside.is_empty() {
        blockers.push(Blocker::verdict(
            "ws/aside-entry",
            delete::aside_message(&status.aside, tree),
        ));
    }
    // A file git tracks, beneath an ignored path, with uncommitted changes.
    // Ignored content is removed without rescue because git (or nobody) has
    // it; a tracked file whose working copy differs from the commit is the
    // one case where the working copy is the only copy. Git status is
    // already in hand, so cross-reference it with the ignored roots.
    if let Vcs::Git(facts) = &status.vcs {
        let under_ignored = |path: &str| {
            let roots = &status.classification.ignored_roots;
            roots.iter().any(|root| {
                path == root.path
                    || path
                        .strip_prefix(root.path.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        };
        // Files git was told not to watch (skip-worktree, assume-unchanged)
        // hide their edits from `git status`, so "no modified paths" proves
        // nothing about them: under an ignored path they are refused as they
        // stand.
        let mut hidden: Vec<&str> = facts
            .hidden
            .iter()
            .map(String::as_str)
            .filter(|path| under_ignored(path))
            .collect();
        hidden.sort_unstable();
        if !hidden.is_empty() {
            blockers.push(Blocker::verdict(
                "ws/hidden-changes-ignored",
                format!(
                    "{} tracked file(s) under an ignored path are marked skip-worktree or \
                     assume-unchanged, so git cannot show whether they were edited, and \
                     `.ckptignore` keeps them out of the rescue: {}. Clear the flag \
                     (`git update-index --no-skip-worktree` / `--no-assume-unchanged`) and \
                     commit any edit, or stop ignoring their directory",
                    hidden.len(),
                    hidden
                        .iter()
                        .take(5)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
        let mut edited: Vec<&str> = facts
            .view
            .modified
            .iter()
            .map(String::as_str)
            .filter(|path| under_ignored(path))
            .collect();
        edited.sort_unstable();
        if !edited.is_empty() {
            blockers.push(Blocker::verdict(
                "ws/modified-tracked-ignored",
                format!(
                    "{} tracked file(s) under an ignored path have changes git does not hold, \
                     and `.ckptignore` keeps them out of the rescue, so deleting the tree \
                     would lose them: {}. Commit them, or stop ignoring their directory",
                    edited.len(),
                    edited
                        .iter()
                        .take(5)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
        // An untracked file git does not ignore, beneath a path `.ckptignore`
        // ignores, is in no commit and in no rescue. `.ckptignore` is looser
        // than git's rules (an unanchored name matches in any directory, and
        // a trailing `/` matches a file too), so `build/` can cover a source
        // package called `build` that git sees as new work (H123).
        let mut untracked: Vec<&str> = facts
            .untracked_paths
            .iter()
            .map(String::as_str)
            .filter(|path| under_ignored(path.trim_end_matches('/')))
            .collect();
        untracked.sort_unstable();
        if !untracked.is_empty() {
            blockers.push(Blocker::verdict(
                "ws/untracked-ignored",
                format!(
                    "{} untracked file(s) under an ignored path are in no commit, and \
                     `.ckptignore` keeps them out of the rescue, so deleting the tree would \
                     lose them: {}. `.ckptignore` matches a name in any directory, not only \
                     at the root. Commit them or move them out of the ignored path; if they \
                     are build output, add them to `.gitignore` as well",
                    untracked.len(),
                    untracked
                        .iter()
                        .take(5)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
    }
    // Version control.
    let vcs_facts = vcs::probe(tree);
    blockers.extend(vcs::blockers(&vcs_facts, keep_branch));
    // The status's own git facts gate the checks above (H3 reads them). When
    // they could not be obtained for a tree that is, or appears to be, a
    // repository (git failing on a corrupt index, say), the tracked-and-edited
    // question is unanswered, so this is "cannot tell", not "nothing found".
    if let Vcs::Unknown { reason } = &status.vcs {
        let git_absent = reason.contains("not found");
        if (!git_absent || inside_a_repository(tree))
            && !blockers.iter().any(|b| b.code == "ws/vcs-unknown")
        {
            blockers.push(Blocker::cannot_tell(
                "ws/vcs-unknown",
                format!(
                    "the version-control state could not be read ({reason}), so edits git \
                     tracks but has not committed cannot be ruled out"
                ),
            ));
        }
    }

    (blockers, vcs_facts)
}

/// Does `tree` or any directory above it hold a `.git`? (Used only to decide
/// whether git being unavailable matters.)
fn inside_a_repository(tree: &Path) -> bool {
    tree.ancestors()
        .any(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok())
}

/// For a `reclaiming` record: where the tree is. `None` means it is still at
/// its own path (resume as a fresh reclaim, re-planned).
fn resume_location(record: &Record) -> Result<Option<ResumePlan>, CheckpointError> {
    let Some(info) = &record.reclaim else {
        return Ok(None);
    };
    let in_trash = std::fs::symlink_metadata(&info.trash_path).is_ok();
    if in_trash {
        return Ok(Some(ResumePlan {
            record: record.clone(),
            location: Location::InTrash,
            note: format!(
                "the tree is in the trash area at {} ({} phase)",
                info.trash_path, info.phase
            ),
        }));
    }
    // Not in the trash: is the original path still the tree this reclaim
    // started with?
    let original = Path::new(&record.path);
    if let Ok(meta) = std::fs::symlink_metadata(original) {
        if meta.is_dir() {
            let same = match (&info.dir_identity, PlatformRootedDir::open(original)) {
                (Some(want), Ok(dir)) => &engine::identity_text(dir.identity()) == want,
                (None, Ok(_)) => true,
                (_, Err(_)) => false,
            };
            if same {
                return Ok(None);
            }
            return Ok(Some(ResumePlan {
                record: record.clone(),
                location: Location::Gone,
                note: format!(
                    "{} is now a different directory than the one this reclaim moved; it will \
                     not be touched",
                    record.path
                ),
            }));
        }
    }
    Ok(Some(ResumePlan {
        record: record.clone(),
        location: Location::Gone,
        note: "the tree is already gone (deleted by an earlier run, or removed by hand)"
            .to_string(),
    }))
}

// ---------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------

fn count(value: u64) -> JsonValue {
    JsonValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

fn totals(files: u64, bytes: u64) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("files", count(files)),
        ("bytes", count(bytes)),
    ]))
}

fn text_or_null(text: Option<&str>) -> JsonValue {
    text.map_or(JsonValue::Null, JsonValue::from)
}

impl ReclaimPlan {
    /// Why the plan would be refused, as the verdict the CLI exits on:
    /// `ok`, `refused` or `cannot_tell`.
    pub fn verdict(&self) -> &'static str {
        if self.blockers.iter().any(|b| b.cannot_tell) {
            "cannot_tell"
        } else if self.blockers.is_empty() {
            "ok"
        } else {
            "refused"
        }
    }

    /// Every ignored root, sorted by path: the whole list of what is freed
    /// without rescue, which the human plan shortens and the JSON never does.
    pub fn ignored_by_path(&self) -> Vec<&crate::classify::IgnoredRoot> {
        let mut roots: Vec<&crate::classify::IgnoredRoot> = self
            .status
            .as_ref()
            .map(|s| s.classification.ignored_roots.iter().collect())
            .unwrap_or_default();
        roots.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(&a.path, &b.path));
        roots
    }

    /// The ignore file the policy came from, as a path, or `None` when the
    /// tree has no `.ckptignore` (nothing is ignored then).
    pub fn policy_file(&self) -> Option<String> {
        let file = self.status.as_ref()?.policy.file.as_ref()?;
        Some(file.to_string_lossy().into_owned())
    }

    /// The valuable data the store will hold: every non-ignored file.
    pub fn saved_totals(&self) -> (u64, u64) {
        self.status.as_ref().map_or((0, 0), |s| {
            let c = &s.classification;
            (
                c.project_data.files + c.vcs_tracked.files,
                c.project_data.bytes + c.vcs_tracked.bytes,
            )
        })
    }

    /// The `ws reclaim --dry-run --json` document (schema 1).
    ///
    /// ```text
    /// { "schema": 1, "action": "reclaim", "dry_run": bool, "executed": false,
    ///   "verdict": "ok" | "refused" | "cannot_tell",
    ///   "workspace": { <registry record without marker_nonce> },
    ///   "head": "<workspace head>",
    ///   "rescue": { "state": "already_saved" | "new_checkpoint" | "first_save" | "unknown",
    ///               "checkpoint": "<id>"?, "added", "modified", "removed", "sample": [..],
    ///               "reason": ".."? },
    ///   "policy": { "source", "file", "inherited", "hash", .. },  // the .ckptignore used
    ///   "saved": { "files", "bytes" },              // held by the store afterwards
    ///   "classes": { "project_data": {..}, "vcs_tracked": {..} },
    ///   "ignored": { "files", "bytes", "roots", "largest": [..],     // freed, not rescued
    ///                "paths": [ { "path", "files", "bytes" } ],       // EVERY root, by path
    ///                "policy_file": "<.ckptignore path>" | null },
    ///   "vcs": { "kind": ..., ... }, "trash": "<path>", "keep_branch": bool,
    ///   "blockers": [ { "code", "message", "cannot_tell" } ] }
    /// ```
    pub fn to_json(&self, dry_run: bool) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("schema", JsonValue::Int(RECLAIM_SCHEMA));
        o.set("action", JsonValue::from("reclaim"));
        o.set("dry_run", JsonValue::Bool(dry_run));
        o.set("executed", JsonValue::Bool(false));
        o.set("verdict", JsonValue::from(self.verdict()));
        o.set("safety", legacy_safety());
        o.set("workspace", JsonValue::Object(public_record(&self.record)));
        o.set("head", JsonValue::from(self.head.as_str()));
        o.set("operation", JsonValue::from(self.op.as_str()));
        o.set("resumed_in_place", JsonValue::Bool(self.resumed_in_place));
        let mut rescue = JsonObject::new();
        match &self.rescue {
            RescueState::Already { checkpoint } => {
                rescue.set("state", JsonValue::from("already_saved"));
                rescue.set("checkpoint", JsonValue::from(checkpoint.as_str()));
            }
            RescueState::New {
                added,
                modified,
                removed,
                sample,
            } => {
                rescue.set("state", JsonValue::from("new_checkpoint"));
                rescue.set("added", count(*added));
                rescue.set("modified", count(*modified));
                rescue.set("removed", count(*removed));
                rescue.set(
                    "sample",
                    JsonValue::Array(sample.iter().map(|p| JsonValue::from(p.as_str())).collect()),
                );
            }
            RescueState::First => rescue.set("state", JsonValue::from("first_save")),
            RescueState::Unknown { reason } => {
                rescue.set("state", JsonValue::from("unknown"));
                rescue.set("reason", JsonValue::from(reason.as_str()));
            }
        }
        o.set("rescue", JsonValue::Object(rescue));
        let (files, bytes) = self.saved_totals();
        o.set("saved", totals(files, bytes));
        if let Some(status) = &self.status {
            let c = &status.classification;
            o.set("policy", status.policy.to_json());
            o.set(
                "classes",
                JsonValue::Object(JsonObject::from([
                    (
                        "project_data",
                        totals(c.project_data.files, c.project_data.bytes),
                    ),
                    (
                        "vcs_tracked",
                        totals(c.vcs_tracked.files, c.vcs_tracked.bytes),
                    ),
                ])),
            );
            o.set(
                "ignored",
                JsonValue::Object(JsonObject::from([
                    ("files", count(c.ignored.files)),
                    ("bytes", count(c.ignored.bytes)),
                    ("roots", count(c.ignored_roots.len() as u64)),
                    (
                        "paths",
                        JsonValue::Array(
                            self.ignored_by_path()
                                .into_iter()
                                .map(|row| {
                                    JsonValue::Object(JsonObject::from([
                                        ("path", JsonValue::from(row.path.as_str())),
                                        ("files", count(row.files)),
                                        ("bytes", count(row.bytes)),
                                    ]))
                                })
                                .collect(),
                        ),
                    ),
                    ("policy_file", text_or_null(self.policy_file().as_deref())),
                    (
                        "largest",
                        JsonValue::Array(
                            c.ignored_roots
                                .iter()
                                .take(5)
                                .map(|row| {
                                    JsonValue::Object(JsonObject::from([
                                        ("path", JsonValue::from(row.path.as_str())),
                                        ("files", count(row.files)),
                                        ("bytes", count(row.bytes)),
                                    ]))
                                })
                                .collect(),
                        ),
                    ),
                ])),
            );
        }
        o.set("vcs", vcs_json(&self.vcs, self.keep_branch));
        o.set(
            "trash",
            JsonValue::from(self.trash_path.to_string_lossy().as_ref()),
        );
        o.set("keep_branch", JsonValue::Bool(self.keep_branch));
        o.set(
            "blockers",
            JsonValue::Array(
                self.blockers
                    .iter()
                    .map(|b| {
                        JsonValue::Object(JsonObject::from([
                            ("code", JsonValue::from(b.code)),
                            ("message", JsonValue::from(b.message.as_str())),
                            ("cannot_tell", JsonValue::Bool(b.cannot_tell)),
                        ]))
                    })
                    .collect(),
            ),
        );
        JsonValue::Object(o)
    }
}

impl ResumePlan {
    pub fn to_json(&self, dry_run: bool) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("schema", JsonValue::Int(RECLAIM_SCHEMA)),
            ("action", JsonValue::from("resume")),
            ("dry_run", JsonValue::Bool(dry_run)),
            ("executed", JsonValue::Bool(false)),
            ("verdict", JsonValue::from("ok")),
            ("safety", legacy_safety()),
            ("workspace", JsonValue::Object(public_record(&self.record))),
            (
                "location",
                JsonValue::from(match self.location {
                    Location::InTrash => "in_trash",
                    Location::Gone => "gone",
                }),
            ),
            ("note", JsonValue::from(self.note.as_str())),
            ("blockers", JsonValue::Array(Vec::new())),
        ]))
    }
}

/// The record as shown to users: everything but the marker nonce.
pub fn public_record(record: &Record) -> JsonObject {
    let mut object = record.to_json().into_object().unwrap_or_default();
    object.remove("marker_nonce");
    object
}

fn vcs_json(vcs: &VcsReclaim, keep_branch: bool) -> JsonValue {
    let mut o = JsonObject::new();
    match vcs {
        VcsReclaim::None => o.set("kind", JsonValue::from("none")),
        VcsReclaim::Unsupported { kind, reason } => {
            o.set("kind", JsonValue::from("unsupported"));
            o.set("system", JsonValue::from(kind.as_str()));
            o.set("reason", JsonValue::from(reason.as_str()));
        }
        VcsReclaim::Unknown { reason } => {
            o.set("kind", JsonValue::from("unknown"));
            o.set("reason", JsonValue::from(reason.as_str()));
        }
        VcsReclaim::Git(git) => {
            o.set("kind", JsonValue::from("git"));
            o.set(
                "layout",
                JsonValue::from(match (git.storage, git.linked) {
                    (Storage::InsideTree, _) => "standalone_clone",
                    (Storage::Outside, true) => "linked_worktree",
                    (Storage::Outside, false) => "external_repository",
                }),
            );
            o.set("branch", text_or_null(git.branch.as_deref()));
            o.set("detached", JsonValue::Bool(git.detached));
            o.set("head", text_or_null(git.head.as_deref()));
            o.set("unpushed", count(git.unpushed_head));
            o.set("unpushed_all", count(git.unpushed_all));
            o.set("unheld", count(git.unheld_head));
            o.set("stashes", count(git.stashes));
            o.set("in_progress", text_or_null(git.in_progress));
            o.set(
                "repository",
                JsonValue::from(git.common_dir.to_string_lossy().as_ref()),
            );
            o.set(
                "commits_kept_in_repository",
                JsonValue::Bool(git.storage == Storage::Outside && git.unpushed_head > 0),
            );
            o.set("keep_branch", JsonValue::Bool(keep_branch));
            o.set(
                "removes_worktree_registration",
                JsonValue::Bool(git.storage == Storage::Outside && git.linked),
            );
        }
    }
    JsonValue::Object(o)
}

/// What `reclaim` is told about the store it works in.
pub fn identity_from(project_id: Option<&str>, root_id: Option<&str>) -> StoreIdentity {
    StoreIdentity {
        project_id: project_id.unwrap_or("").to_string(),
        root_id: root_id.unwrap_or("").to_string(),
    }
}

/// Is this record's state `ready` (savable, reclaimable from scratch)?
pub fn is_ready(record: &Record) -> bool {
    record.state == STATE_READY
}

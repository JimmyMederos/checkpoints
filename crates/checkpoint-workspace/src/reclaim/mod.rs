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

pub(crate) mod advice;
pub mod cleanup;
pub mod delete;
mod engine;
pub mod mounts;
pub mod progress;
mod quarantine_status;
mod rescue;
mod restore_record;
mod tree_checks;
pub mod vcs;

use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_store::{random_bytes_from, GetrandomSource};

pub use advice::{
    describe_forget, forget_command, keep_branch_command, move_back_command, named_command,
    new_command, release_command, restore_command, restore_elsewhere, save_command, selector,
    status_command, sweep_command, unfinished_new, unfinished_restore, verify_command,
};
pub use engine::{
    execute, finish_purge, move_back, no_wait_left, purge, purge_not_begun, quarantine,
    undisclosed_streams, MovedBack, ReclaimReport, StaleOptions,
};
pub(crate) use engine::{identity_text, manifest_totals, totals_of, SPLIT_RESCUE_NOTE};
#[cfg(windows)]
pub(crate) use progress::step as progress_step;
#[cfg(windows)]
pub(crate) use quarantine_status::quarantine_pending;
pub(crate) use rescue::{
    check_tree, check_tree_keeping, marker_agrees, require_live, require_project_head,
    save_and_tag_once, verify_objects,
};
pub use rescue::{
    head_name, save_workspace, ObjectsVerified, SaveNotice, SaveOutcome, SaveReceipt, StoreIdentity,
};
/// The programs that use `tree`, or that it cannot be told (Windows; `None`
/// there says that nobody does, and elsewhere nothing: the processes are in
/// [`crate::activity::Activity`]).
pub fn who_uses(tree: &Path) -> Option<Blocker> {
    tree_checks::who_uses(tree)
}
/// May a recycle take `tree` over (Windows)? Less than [`who_uses`]; see
/// [`tree_checks`] for what it leaves out, and why that is enough.
#[cfg(windows)]
pub(crate) fn free_to_recycle(tree: &Path, whole: bool, name_them: bool) -> Option<Blocker> {
    tree_checks::free_to_recycle(tree, whole, name_them)
}
pub use tree_checks::{Holding, InUse, NamedStreams, NoAnswer};
pub use vcs::{
    blockers as vcs_blockers, Blocker, GitReclaim, Storage, VcsReclaim, CANNOT_TELL_CODES,
};

use crate::git::Vcs;
use crate::registry::{
    Record, Registry, STATE_DAMAGED, STATE_READY, STATE_RECLAIMED, STATE_RECLAIMING,
};
use crate::saved::Saved;
use crate::status::{workspace_status_against, WorkspaceStatus};

mod render;
pub use restore_record::RestoreRecordReader;
pub(crate) use restore_record::{interrupted_restore_blocker, refuse_restore_in};

pub use render::public_record;

/// The trash directory created beside a tree being reclaimed.
pub const TRASH_DIR: &str = ".ckpt-trash";

/// Document schema of the plan and report JSON.
pub const RECLAIM_SCHEMA: i64 = 1;

/// Availability is not a concurrency guarantee. Kept in machine receipts as
/// well as human plans so embeddings cannot confuse this executor with the
/// protected broker (archived, not on main; the JSON still says
/// `implementation: "legacy"`). One line: what to do, what is not proven, and
/// where the residuals are written down (docs/HAZARDS.md H76, H101).
pub const LEGACY_SAFETY_WARNING: &str = "EXPERIMENTAL: stop programs writing in the tree first. A write that lands during the delete can be lost, and neither --dry-run nor the rescue proves none will (H76, H101 in docs/HAZARDS.md).";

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
    /// The plan is a recycle's (`ws new --recycle`): the tree and the
    /// ignored output in it stay where they are, so that output is looked at
    /// by name, not measured (its bytes are reported as zero).
    pub recycle: bool,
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
    /// Entries with named data streams, which are not rescued. `None` where
    /// that is not looked at (every platform but Windows).
    pub named_streams: Option<NamedStreams>,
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

/// Where the store really is, for comparing with a tree's recorded path:
/// resolved through the filesystem, in the plain form (on Windows,
/// `canonicalize` alone answers `\\?\C:\...`, which no recorded path
/// starts with, so a store inside the tree went unseen), else lexically.
pub(crate) fn real_store(store: &Path) -> PathBuf {
    checkpoint_fs::ntfs::real_path(store).unwrap_or_else(|_| checkpoint_fs::lexical_resolve(store))
}

/// Whether the store (its [`real_store`] path) is `tree` or lies inside it
/// (`tree` as the registry records it: real when it was recorded).
pub(crate) fn store_inside(store_real: &Path, tree: &Path) -> bool {
    checkpoint_fs::ntfs::path_within(store_real, tree)
}

fn paths_overlap_inside(tree: &Path, other: &str) -> bool {
    let other = Path::new(other);
    !checkpoint_fs::ntfs::same_path(other, tree) && checkpoint_fs::ntfs::path_within(other, tree)
}

/// `ws/contains-workspace` when another live record (a `creating` one
/// included: `ws new` may be building its tree there) has its path inside
/// `tree`, the tree of `record`.
fn contains_workspace(
    listing: &crate::registry::Listing,
    record: &Record,
    tree: &Path,
) -> Option<Blocker> {
    let inner: Vec<&str> = listing
        .records
        .iter()
        .filter(|r| {
            r.workspace_id != record.workspace_id
                && !crate::registry::is_history(&r.state)
                && paths_overlap_inside(tree, &r.path)
        })
        .map(|r| r.name.as_str())
        .collect();
    (!inner.is_empty()).then(|| {
        Blocker::verdict(
            "ws/contains-workspace",
            format!(
                "registered workspace(s) live inside this tree: {}. Reclaim them first",
                inner.join(", ")
            ),
        )
    })
}

impl Registry {
    /// [`Registry::update`] for the reclaim's intent: the plan's
    /// `ws/contains-workspace` look was taken without the lock, so a
    /// workspace registered inside the tree since (or missed by that read)
    /// refuses here, from the listing under the lock, and nothing is
    /// written.
    pub(crate) fn update_unnested<T>(
        &self,
        workspace_id: &str,
        mut f: impl FnMut(&mut Record) -> Result<T, CheckpointError>,
    ) -> Result<(Record, T), CheckpointError> {
        self.update_seeing("ws-reclaim", workspace_id, |r, listing| {
            self.refuse_unless_ours(r)?;
            if let Some(blocker) = contains_workspace(listing, r, Path::new(&r.path)) {
                return Err(refusal(
                    blocker.code,
                    format!("{}; nothing was written", blocker.message),
                    JsonObject::new(),
                ));
            }
            f(r)
        })
    }
}

/// Look at `record` and say what reclaiming it would do. Writes nothing.
pub fn plan(
    registry: &Registry,
    record: Record,
    options: &ReclaimOptions,
) -> Result<Plan, CheckpointError> {
    // Written by the linked-worktree prototype (archived at tag
    // `archive/prototypes-2026-11-02` in the private archive, not on main). Its operations are only resolvable
    // by that prototype's own tools; ordinary reclaim must never plan or
    // resume one. Keep this guard: users may have registries it wrote.
    if record.backend == "broker-linked-prototype" {
        return Err(refusal(
            "ws/vcs-unsupported",
            "this workspace belongs to the explicit linked broker prototype",
            JsonObject::new(),
        ));
    }
    // What is already reclaimed is only reported.
    if !crate::registry::is_history(&record.state) {
        registry.refuse_unless_ours(&record)?;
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
        crate::registry::STATE_QUARANTINED => {
            return Err(quarantine_status::quarantine_pending(
                registry.store(),
                &record,
            ))
        }
        crate::registry::STATE_HELD => {
            return Err(refusal(
                "ws/stale-held",
                format!(
                    "{} is held in the trash area ({}); nothing deletes it. {} returns it",
                    record.name,
                    record
                        .reclaim
                        .as_ref()
                        .and_then(|i| i.note.as_deref())
                        .unwrap_or("no reason was recorded"),
                    advice::move_back_command(registry.store(), advice::selector(&record))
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
                    "{} is still being created (`ckpt ws new`); {}",
                    record.name,
                    advice::unfinished_new_first(registry.store(), &record)
                ),
                JsonObject::from([(
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                )]),
            ))
        }
        crate::registry::STATE_RECYCLING | crate::registry::STATE_RECYCLED => {
            let told = advice::recycled(registry.store(), &record);
            let (code, why) = told.expect("a recycle's states have their words");
            return Err(refusal(
                code,
                why,
                JsonObject::from([(
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                )]),
            ));
        }
        crate::registry::STATE_RESTORING => {
            return Err(refusal(
                "ws/restoring",
                format!(
                    "{} is being restored (`ckpt ws restore`); finish it with {} before \
                     reclaiming it again",
                    record.name,
                    restore_command(registry.store(), &record, &["--yes"])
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
                return Err(quarantine_status::quarantine_pending(
                    registry.store(),
                    &record,
                ));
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
        named_streams: None,
        trash_path,
        blockers: Vec::new(),
        op,
        record: record.clone(),
    };

    if let Err(err) = rescue::require_live(registry.store(), &record) {
        blockers.push(Blocker::from_code(err.code, err.message));
        plan.blockers = blockers;
        return Ok(Plan::Fresh(Box::new(plan)));
    }
    // A `ws run` session that runs, or may: its agent may be writing, and
    // may have left the tree without a handle in it, so only a session shown
    // to have ended lets the reclaim on (as `ws restore` and `ws new
    // --recycle`). The engine looks again under the store lock before it
    // writes anything. A stale reclaim judges sessions itself
    // (`stale/in-session`, `stale/session-unknown`).
    if let Some(session) = record.session.as_ref().filter(|_| !options.stale) {
        use crate::session::{processes_in, session_state, ScopeState};
        match session_state(session) {
            ScopeState::Ended => {}
            ScopeState::Running { processes } => blockers.push(Blocker::verdict(
                "ws/session-active",
                format!(
                    "{}'s `ws run` session is still running ({}); end it first, then reclaim",
                    record.name,
                    processes_in(processes, &session.unit)
                ),
            )),
            ScopeState::CannotTell(why) => blockers.push(Blocker::cannot_tell(
                "ws/cannot-tell",
                format!(
                    "whether {}'s `ws run` session ({}) ended cannot be told: {why}",
                    record.name, session.unit
                ),
            )),
        }
    }
    let store = registry.store();
    let looking = progress::step("looking at the tree and its repository");
    let status = if options.recycle {
        crate::status::workspace_status_names(&tree, store, Some(&head))?
    } else {
        workspace_status_against(&tree, store, Some(&head))?
    };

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

    // The rescue is a save, and a store whose project was never saved takes
    // none of a workspace. Say it here, not once the owner has said yes.
    if !blockers.iter().any(|b| b.code == "ws/no-store") {
        if let Err(err) = require_project_head(store) {
            blockers.push(if err.code == "ws/no-project-head" {
                Blocker::verdict(err.code, err.message)
            } else {
                Blocker::cannot_tell(err.code, err.message)
            });
        }
    }

    // The store must not be inside what is about to be deleted.
    let store_real = real_store(store);
    if store_inside(&store_real, &tree) {
        blockers.push(Blocker::verdict(
            "ws/store-inside-tree",
            format!(
                "the checkpoint store {} is inside this tree: reclaiming it would delete the \
                 rescue with it",
                store_real.display()
            ),
        ));
    }
    if let Some(blocker) = interrupted_restore_blocker(registry, &tree) {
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
                && !checkpoint_fs::ntfs::path_within(&store_real, &tree.join(p))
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
    // Another registered workspace living inside this one. Judged again
    // under the store lock as the intent is written (`update_unnested`).
    blockers.extend(contains_workspace(&registry.list()?, &record, &tree));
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
    let (history, vcs_facts) =
        history_blockers(&tree, &status, options.keep_branch, options.recycle);
    plan.vcs = vcs_facts;
    blockers.extend(history);
    drop(looking);
    // Windows: what the removal would refuse part way, and who uses the tree.
    let ignored = &status.classification.ignored_roots;
    // real-path: both are relative to the tree, in the spelling its folders list.
    let is_root = |path: &str| ignored.iter().any(|root| root.path == path);
    let checks = tree_checks::plan_checks(&tree, &is_root);
    plan.named_streams = checks.streams;
    blockers.extend(checks.blockers);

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
/// Returns the blockers and the version-control facts behind them. A
/// recycle's plan (`recycle`, which keeps the branch) does not ask how many
/// commits no remote has: no blocker of a kept branch reads it, and it is
/// reported as 0.
pub(crate) fn history_blockers(
    tree: &Path,
    status: &WorkspaceStatus,
    keep_branch: bool,
    recycle: bool,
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
                 does: {}. The ignore policy ignores the directory above it, so it is neither \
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
            // real-path: both repo-relative, as git spells them.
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
                     the ignore policy keeps them out of the rescue: {}. Clear the flag \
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
                     and the ignore policy keeps them out of the rescue, so deleting the tree \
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
                     the ignore policy keeps them out of the rescue, so deleting the tree would \
                     lose them: {}. A `.ckptignore` line matches a name in any directory, not only \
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
    let vcs_facts = if recycle && keep_branch {
        vcs::probe_last_look(tree)
    } else {
        vcs::probe(tree)
    };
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

/// Under the store lock, before a reclaim writes its intent: what it planned
/// on must still stand. A `ws run` session begun since stops it, plain
/// (review B2) or stale (PR #37 review, finding 4), and so does a release
/// taken back since a `--released-only` stale reclaim judged it (`stale` is
/// `Some(released_only)` for a stale reclaim). A session cleared meanwhile is
/// not one that began.
///
/// The only session a plan lets through is one it judged ended; still on the
/// record, it is cleared here, in the update that moves the record on. A
/// reclaimed or quarantined record must not keep a Windows session: after a
/// restart it would read as cannot-tell, and `ws restore` would refuse a
/// record that `ws release` cannot touch (re-check of 99e087ee, finding 1).
pub(crate) fn hold_to_plan(
    now: &mut Record,
    planned: &Record,
    stale: Option<bool>,
) -> Result<(), CheckpointError> {
    let began = now.session.is_some() && now.session != planned.session;
    let changed = match stale {
        None if began => {
            return Err(refusal(
                "ws/session-active",
                format!(
                    "a `ws run` session of {} began after this reclaim looked at it; nothing \
                     was written. End it first, then reclaim",
                    now.name
                ),
                JsonObject::new(),
            ))
        }
        None => None,
        Some(_) if began => Some("a `ws run` session began"),
        Some(true) if now.released_at.is_none() => Some("its release was taken back"),
        Some(_) => None,
    };
    if let Some(changed) = changed {
        return Err(refusal(
            "ws/stale-changed",
            format!(
                "{} changed after it was judged ({changed}); nothing was written",
                now.name
            ),
            JsonObject::new(),
        ));
    }
    now.session = None;
    Ok(())
}

/// The reclaim's last update: `reclaimed`, with no session (a record that an
/// older build left `reclaiming` may still name one).
pub(crate) fn mark_reclaimed(record: &mut Record) {
    record.state = STATE_RECLAIMED.to_string();
    record.session = None;
}

/// Does `tree` or any directory above it hold a `.git`? (Used only to decide
/// whether git being unavailable matters.)
fn inside_a_repository(tree: &Path) -> bool {
    tree.ancestors()
        .any(|dir| !crate::staging::gone(&dir.join(".git")))
}

/// `Err`, unless `error` says that nothing is at `path`.
fn unless_gone(record: &Record, path: &str, error: &std::io::Error) -> Result<(), CheckpointError> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    if matches!(error.kind(), NotFound | NotADirectory) {
        return Ok(());
    }
    Err(cannot_find(record, path, &error.to_string()))
}

fn cannot_find(record: &Record, path: &str, why: &str) -> CheckpointError {
    refusal(
        "ws/cannot-tell",
        format!(
            "whether the tree of {} is at {path} could not be found out ({why}); nothing was \
             changed",
            record.name
        ),
        JsonObject::new(),
    )
}

/// For a `reclaiming` record: where the tree is. `None` means it is still at
/// its own path (resume as a fresh reclaim, re-planned).
fn resume_location(record: &Record) -> Result<Option<ResumePlan>, CheckpointError> {
    let Some(info) = &record.reclaim else {
        return Ok(None);
    };
    let looked = std::fs::symlink_metadata(&info.trash_path);
    // "It is there and I may not look" is not "it is gone", which would finish
    // the record over a tree nobody deleted.
    if let Err(error) = &looked {
        unless_gone(record, &info.trash_path, error)?;
    }
    let in_trash = looked.is_ok();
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
    let looked = std::fs::symlink_metadata(original);
    if let Err(error) = &looked {
        unless_gone(record, &record.path, error)?;
    }
    if let Ok(meta) = looked {
        if meta.is_dir() {
            let opened = PlatformRootedDir::open(original);
            if let Err(error) = &opened {
                if error.code != "ENOENT" {
                    return Err(cannot_find(record, &record.path, &error.message));
                }
            }
            let same = match (&info.dir_identity, opened) {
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

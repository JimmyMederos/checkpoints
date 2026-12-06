//! The reclaim state machine: rescue, verify, record the intent, move the
//! tree to the trash area, verify again, delete, witness, clean up, record.
//!
//! Every step either leaves the tree where it was or leaves the tree in the
//! trash area with the registry record saying `reclaiming` and naming the
//! operation, so a crash (or a failure) at any point is finished or
//! reported by the next `ckpt ws reclaim <ws> --yes`. The order, with the
//! crash seam that follows each step:
//!
//! 1. Open the tree through a handle, check the marker against the record,
//!    witness the directory identity, check the trash area is on the same
//!    volume. Nothing is written yet except an empty trash directory.
//! 2. **Rescue**: save the tree onto the workspace head and verify it by
//!    reading every object back and re-comparing the tree with the head
//!    (`ws-reclaim:rescue-saved-unverified`, then
//!    `ws-reclaim:rescue-verified-intent-unwritten`).
//! 3. **Intent**: write `state: reclaiming, phase: intent` with the op id,
//!    trash path and directory identity (`...:intent-recorded-tree-in-place`).
//! 4. **Rename** the tree into `<parent>/.ckpt-trash/<op>`: the path is free
//!    at once (`...:renamed-to-trash-unverified`).
//! 5. **Verify again in the trash**: whatever a still-running process wrote
//!    between the first check and the rename is saved by a delta rescue; a
//!    tree that will not hold still is moved back and nothing is deleted
//!    (`...:trash-verified-rescue-unstamped`). The walk that proves the
//!    rescue also becomes the delete's accounting (see [`super::delete`]):
//!    the delete removes only the files this walk saw, unchanged, and what
//!    is ignored on purpose.
//! 6. **Stamp** the head as the workspace's rescue (`rescue: true`, with
//!    `reclaimed_at`), the moment GC retention starts
//!    (`...:rescue-stamped-deleting-unrecorded`).
//! 7. Record `phase: deleting` (`...:deleting-recorded-nothing-deleted`).
//!    From here the rescue is final and a resume only deletes. A stale
//!    purge stays `purging` here and records `deleting` with
//!    `delete_started`, after the last look, so a purge stopped before its
//!    first unlink is purged again with every check (H116).
//! 8. **Delete** through the open handle (`...:mid-delete`,
//!    `...:contents-deleted-root-standing`), remove the root, and witness
//!    its absence (`...:tree-gone-record-unfinished`). A file the delete finds
//!    that the rescue does not hold, or one that changed, stops it with
//!    `ws/changed-after-verify`: the tree stays in the trash under the
//!    `reclaiming` record and the next run saves what changed first.
//! 9. Remove the git worktree registration, if any
//!    (`...:vcs-cleaned-record-unfinished`).
//! 10. Record `state: reclaimed` with the bytes freed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use checkpoint_capture::WalkEntryKind;
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{HandleIdentity, PlatformRootedDir};
use checkpoint_history::StoreReader;
use checkpoint_reconcile::manifest::ManifestEntry;
use checkpoint_store::seam::{crash_point, pause_point};
use checkpoint_store::{HeadStore, Publisher};

use super::delete::{remove_known_gated, Known, Removed};
use super::quarantine_status::quarantine_pending;
use super::rescue::{check_tree, marker_agrees, save_and_tag, verify_objects, StoreIdentity};
use super::vcs::{Storage, VcsReclaim};
use super::{Plan, ReclaimPlan, ResumePlan, TRASH_DIR};
use crate::observe::Walked;
use crate::policy::{self, ResolvedPolicy};
use crate::registry::{
    canonical_tree, now_iso, ReclaimInfo, Record, Registry, VcsCleanup, PHASE_DELETING, PHASE_DONE,
    PHASE_INTENT, STATE_DAMAGED, STATE_HELD, STATE_QUARANTINED, STATE_READY, STATE_RECLAIMED,
    STATE_RECLAIMING,
};
use crate::saved::{load_manifest, Saved};
use crate::status::workspace_status_under;

/// How many times a rescue is repeated for a tree that keeps changing under
/// it before the reclaim gives up (and, once the tree is in the trash,
/// moves it back).
const MAX_ROUNDS: u32 = 3;

/// What a reclaim did.
#[derive(Debug, Clone)]
pub struct ReclaimReport {
    pub record: Record,
    /// The workspace had already been reclaimed; nothing was done.
    pub already_reclaimed: bool,
    /// This run finished a reclaim an earlier run began.
    pub resumed: bool,
    pub rescue_head: String,
    pub rescue_checkpoint: Option<String>,
    /// A rescue checkpoint was written by this run (false: the head already
    /// held the tree).
    pub wrote_checkpoint: bool,
    /// Delta rescues made after the tree was in the trash.
    pub delta_rescues: u32,
    pub objects_verified: u64,
    pub bytes_verified: u64,
    pub bytes_freed: u64,
}

fn count(value: u64) -> JsonValue {
    JsonValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

impl ReclaimReport {
    /// The `ws reclaim --json` document body for a completed reclaim.
    pub fn to_json(&self) -> JsonValue {
        let info = self.record.reclaim.as_ref();
        let mut o = JsonObject::new();
        o.set("safety", super::legacy_safety());
        o.set("rescue_head", JsonValue::from(self.rescue_head.as_str()));
        o.set(
            "rescue_checkpoint",
            self.rescue_checkpoint
                .as_deref()
                .map_or(JsonValue::Null, JsonValue::from),
        );
        o.set("wrote_checkpoint", JsonValue::Bool(self.wrote_checkpoint));
        o.set("delta_rescues", count(u64::from(self.delta_rescues)));
        o.set("objects_verified", count(self.objects_verified));
        o.set("bytes_verified", count(self.bytes_verified));
        o.set("bytes_freed", count(self.bytes_freed));
        o.set("resumed", JsonValue::Bool(self.resumed));
        o.set("already_reclaimed", JsonValue::Bool(self.already_reclaimed));
        o.set(
            "note",
            info.and_then(|i| i.note.as_deref())
                .map_or(JsonValue::Null, JsonValue::from),
        );
        o.set(
            "saved",
            JsonValue::Object(JsonObject::from([
                ("files", count(info.map_or(0, |i| i.saved_files))),
                ("bytes", count(info.map_or(0, |i| i.saved_bytes))),
            ])),
        );
        o.set(
            "ignored_freed",
            JsonValue::Object(JsonObject::from([
                ("files", count(info.map_or(0, |i| i.ignored_files))),
                ("bytes", count(info.map_or(0, |i| i.ignored_bytes))),
            ])),
        );
        o.set(
            "vcs_cleanup",
            info.and_then(|i| i.vcs_cleanup.as_ref())
                .map_or(JsonValue::Null, VcsCleanup::to_json),
        );
        JsonValue::Object(o)
    }
}

pub(crate) fn identity_text(identity: HandleIdentity) -> String {
    format!("{}:{}", identity.device, identity.inode)
}

/// Run a reclaim. The plan must have no blockers (the caller refuses first).
pub fn execute(
    registry: &Registry,
    ident: &StoreIdentity,
    plan: Plan,
) -> Result<ReclaimReport, CheckpointError> {
    let record = match &plan {
        Plan::AlreadyReclaimed(record) => record.as_ref(),
        Plan::Fresh(plan) => &plan.record,
        Plan::Resume(plan) => &plan.record,
    };
    // Written by the linked-worktree prototype (archived at tag `archive/prototypes-2026-11-02`,
    // not on main); only its own tools resolve its operations, so ordinary reclaim never plans
    // or resumes one. Keep this guard: users may have registries it wrote.
    if record.backend == "broker-linked-prototype" {
        return Err(refusal(
            "ws/vcs-unsupported",
            "this workspace belongs to the explicit linked broker prototype",
            JsonObject::new(),
        ));
    }
    match plan {
        Plan::AlreadyReclaimed(record) => Ok(already(*record)),
        Plan::Fresh(plan) => {
            if let Some(blocker) = plan.blockers.first() {
                return Err(refusal(
                    blocker.code,
                    blocker.message.clone(),
                    JsonObject::new(),
                ));
            }
            let _ = crate::restore::git::clear_own_ready_lock(&plan.record);
            Run::new(registry, ident, &plan.record, &plan.op).fresh(&plan)
        }
        Plan::Resume(plan) => {
            let op = plan
                .record
                .reclaim
                .as_ref()
                .map(|i| i.op.clone())
                .unwrap_or_default();
            Run::new(registry, ident, &plan.record, &op).resume(&plan)
        }
    }
}

fn already(record: Record) -> ReclaimReport {
    let info = record.reclaim.clone();
    ReclaimReport {
        rescue_head: record.rescue_head.clone().unwrap_or_default(),
        rescue_checkpoint: info.as_ref().and_then(|i| i.rescue_checkpoint.clone()),
        bytes_freed: info.as_ref().and_then(|i| i.bytes_freed).unwrap_or(0),
        record,
        already_reclaimed: true,
        resumed: false,
        wrote_checkpoint: false,
        delta_rescues: 0,
        objects_verified: 0,
        bytes_verified: 0,
    }
}

struct Run<'a> {
    registry: &'a Registry,
    ident: &'a StoreIdentity,
    store: PathBuf,
    record: Record,
    head: String,
    op: String,
    proven: HashSet<String>,
    objects_verified: u64,
    bytes_verified: u64,
    wrote_checkpoint: bool,
    delta_rescues: u32,
    /// The identity of the tree's root directory, witnessed through a handle.
    identity: Option<HandleIdentity>,
    /// The `.ckptignore` this run rescues, verifies and measures under:
    /// resolved once, when the run begins.
    policy: Option<ResolvedPolicy>,
    /// The owner's `--keep-branch`, for the history check after the move.
    keep_branch: bool,
    /// A stale reclaim (`ws reclaim --stale`): quarantine instead of delete.
    stale: Option<StaleOptions>,
    /// A purge that has passed its checks and goes on to the delete.
    purging: bool,
}

/// How a stale reclaim runs (docs/HAZARDS.md, Agent-box reclaim).
#[derive(Debug, Clone)]
pub struct StaleOptions {
    /// How long a quarantined tree waits before a purge may delete it.
    pub grace: std::time::Duration,
    /// Read the user's uninspectable processes through `sudo -n`.
    pub sudo_scan: bool,
    /// Only released workspaces are taken (`--released-only`).
    pub released_only: bool,
}

/// Phases of a stale reclaim, in `reclaim.phase` (the record's state says
/// the same: [`STATE_QUARANTINED`], [`STATE_HELD`]).
const PHASE_QUARANTINED: &str = "quarantined";
const PHASE_HELD: &str = "held";
/// A purge passed its checks and goes on to the delete. Its own phase, so a
/// purge under way is never read as an interrupted quarantine; a crash here
/// is purged again (every check repeated), never resumed by an ordinary run.
pub(crate) const PHASE_PURGING: &str = "purging";

/// The tree proven against its rescue: the tip it was proven against and what
/// the delete may remove.
struct Settled {
    tip: String,
    known: Known,
}

/// Where the tree is while it is being reclaimed.
struct Trash {
    /// The tree's original parent directory (it holds `.ckpt-trash`).
    parent: PlatformRootedDir,
    /// The directory entry name the tree had.
    name: String,
    /// `<parent>/.ckpt-trash`, as an authority.
    root: PlatformRootedDir,
    op: String,
    path: PathBuf,
}

impl Trash {
    fn rel(&self) -> String {
        format!("{TRASH_DIR}/{}", self.op)
    }
}

impl<'a> Run<'a> {
    fn stopped(&self, why: impl Into<String>, code: &'static str) -> CheckpointError {
        use checkpoint_reconcile::restore_command::{render, with_recovery_store, Destination};
        let name = &self.record.name;
        let retry = with_recovery_store(&self.store, || {
            render(
                "ws reclaim",
                Some(name),
                None,
                &["--yes"],
                Destination::default(),
            )
            .describe(|command| format!("Run {command} to finish or report it."))
        });
        refusal(
            code,
            format!(
                "{} (the reclaim of {name} stopped here and its record says `reclaiming`). {retry}",
                why.into()
            ),
            JsonObject::from([(
                "workspace_id",
                JsonValue::from(self.record.workspace_id.as_str()),
            )]),
        )
    }

    fn new(registry: &'a Registry, ident: &'a StoreIdentity, record: &Record, op: &str) -> Run<'a> {
        Run {
            registry,
            ident,
            store: registry.store().to_path_buf(),
            head: super::rescue::head_name(&record.workspace_id).to_string(),
            record: record.clone(),
            op: op.to_string(),
            proven: HashSet::new(),
            objects_verified: 0,
            bytes_verified: 0,
            wrote_checkpoint: false,
            delta_rescues: 0,
            identity: None,
            policy: None,
            keep_branch: record.reclaim.as_ref().is_some_and(|i| i.keep_branch),
            stale: None,
            purging: false,
        }
    }

    /// The policy this run began with.
    fn policy(&self) -> Result<&ResolvedPolicy, CheckpointError> {
        self.policy.as_ref().ok_or_else(|| {
            refusal(
                "ws/policy-unresolved",
                "the reclaim has no resolved ignore policy to work under; nothing was deleted",
                JsonObject::new(),
            )
        })
    }

    /// The policy for checking the tree in the trash area: the one this run
    /// began with, or, for a resumed run, the one resolved now, which must be
    /// the one recorded when the reclaim began.
    fn trash_policy(&self, tree: &Path) -> Result<ResolvedPolicy, CheckpointError> {
        if let Some(policy) = &self.policy {
            return Ok(policy.clone());
        }
        let policy = policy::resolve(tree, &self.store)?;
        if policy.hash != self.record.policy_hash {
            let trash = self
                .record
                .reclaim
                .as_ref()
                .map_or("", |info| info.trash_path.as_str());
            let began = self
                .record
                .policy_hash
                .as_deref()
                .map_or("no ignore file".to_string(), |h| format!("sha256 {h}"));
            return Err(refusal(
                "ws/policy-changed",
                format!(
                    "the ignore policy changed since this reclaim of {} began ({}), so the rescue cannot be verified against what was shown; nothing more was deleted",
                    self.record.name,
                    policy.describe()
                ),
                JsonObject::from([(
                    "recover",
                    JsonValue::from(format!(
                        "put the .ckptignore it began under back ({began}) and run the same command again; or abandon this attempt with `mv {trash} {}` and run `ckpt ws reclaim {} --dry-run` to plan afresh under the policy now in force",
                        self.record.path, self.record.name
                    )),
                )]),
            ));
        }
        Ok(policy)
    }

    /// The policy a delete that is already under way must keep judging by:
    /// the one the rescue was made under, read back from the rescue (the
    /// tree's own `.ckptignore` may already be deleted).
    fn rescue_policy(&self, checkpoint: &str) -> Result<ResolvedPolicy, CheckpointError> {
        let ignore = crate::saved::load_ignore(&StoreReader::new(&self.store), checkpoint)
            .map_err(|why| {
                refusal(
                    "ws/rescue-unverified",
                    format!("the policy the rescue was made under could not be read back: {why}"),
                    JsonObject::new(),
                )
            })?;
        // The rescue must carry the policy the record says it began under.
        // Otherwise a later run cannot judge the delete against that rescue.
        let want = self
            .record
            .reclaim
            .as_ref()
            .and_then(|info| info.ignore_digest.as_deref());
        if want.is_none() {
            let trash = self
                .record
                .reclaim
                .as_ref()
                .map_or("the trash area", |i| i.trash_path.as_str());
            return Err(refusal(
                "ws/cannot-tell",
                format!(
                    "the record of {} predates the ignore-policy digest, so the policy the \
                     rescue was made under cannot be checked against it; nothing more was \
                     deleted. To finish by hand: confirm the rescue restores \
                     ({}), then remove `{trash}` yourself",
                    self.record.name,
                    checkpoint_reconcile::restore_command::preview_in_store_empty_dir(
                        &self.store,
                        self.record.rescue_head.as_deref().unwrap_or("<head>")
                    )
                ),
                JsonObject::new(),
            ));
        }
        if let Some(want) = want {
            let found = crate::saved::ignore_digest(&ignore);
            if found != want {
                return Err(refusal(
                    "ws/cannot-tell",
                    format!(
                        "the ignore policy recorded inside the rescue checkpoint (digest {found}) \
                         is not the one the reclaim record says it began under (digest {want}), so \
                         what may be deleted cannot be decided; nothing more was deleted"
                    ),
                    JsonObject::new(),
                ));
            }
        }
        Ok(ResolvedPolicy {
            ignore,
            source: policy::PolicySource::None,
            file: None,
            hash: self.record.policy_hash.clone(),
            note: Some("read back from the rescue checkpoint".to_string()),
            warning: None,
        })
    }

    // ---- step 1 to 3 ------------------------------------------------

    fn fresh(mut self, plan: &ReclaimPlan) -> Result<ReclaimReport, CheckpointError> {
        self.keep_branch = plan.keep_branch;
        let record = plan.record.clone();
        let canonical = canonical_tree(Path::new(&record.path))?;
        if canonical.to_str() != Some(record.path.as_str()) {
            return Err(refusal(
                "ws/path-moved",
                format!(
                    "{} now resolves to {}, not the registered {}; `ckpt ws adopt` the new \
                     location first",
                    record.path,
                    canonical.display(),
                    record.path
                ),
                JsonObject::new(),
            ));
        }
        let tree = PlatformRootedDir::open(&canonical)?;
        if !marker_agrees(&tree, &record) {
            return Err(refusal(
                "ws/marker-mismatch",
                format!(
                    "the marker in {} does not match the registry record for {}",
                    record.path, record.workspace_id
                ),
                JsonObject::new(),
            ));
        }
        let identity = tree.identity();
        self.identity = Some(identity);
        // The policy the plan showed is the policy that rescues.
        let policy = policy::resolve_in(&tree, &canonical, &self.store)?;
        // No status means no policy was shown, so there is nothing to compare
        // with: refuse rather than assume.
        let Some(shown) = plan.status.as_ref().map(|s| &s.policy) else {
            return Err(refusal(
                "ws/policy-unconfirmed",
                "the plan carries no look at the tree, so the ignore policy it would rescue under was never shown; nothing was written or deleted, plan again",
                JsonObject::new(),
            ));
        };
        if !shown.same_as(&policy) {
            return Err(refusal(
                "ws/policy-changed",
                format!(
                    "the ignore policy changed after the plan was made ({}); nothing was written or deleted, run the reclaim again",
                    policy.describe()
                ),
                JsonObject::new(),
            ));
        }
        self.policy = Some(policy);
        let trash = self.open_trash_area(&canonical, identity)?;

        // 2. rescue in place, verified.
        let (tip, files, bytes) = self.rescue(&canonical)?;
        crash_point("ws-reclaim:rescue-verified-intent-unwritten");

        // 3. intent.
        let totals = plan.status.as_ref().map(|s| s.classification.ignored);
        let info = ReclaimInfo {
            op: self.op.clone(),
            phase: PHASE_INTENT.to_string(),
            trash_path: trash.path.to_string_lossy().into_owned(),
            dir_identity: Some(identity_text(identity)),
            ignore_digest: self
                .policy
                .as_ref()
                .map(|p| crate::saved::ignore_digest(&p.ignore)),
            delete_started: false,
            history_snapshot: None,
            gate_passed: false,
            rescue_checkpoint: Some(tip.clone()),
            started_at: now_iso(),
            reclaimed_at: None,
            keep_branch: plan.keep_branch,
            saved_files: files,
            saved_bytes: bytes,
            ignored_files: totals.map_or(0, |t| t.files),
            ignored_bytes: totals.map_or(0, |t| t.bytes),
            bytes_freed: None,
            vcs_cleanup: cleanup_for(&plan.vcs, &canonical),
            note: None,
            // Recorded BEFORE the tree moves, so a run that resumes this
            // reclaim after a crash quarantines it and never deletes early.
            due_at: self.stale.as_ref().map(|stale| iso_after(stale.grace)),
            git: git_record_for(&plan.vcs, &canonical),
            rescue_checkpoints: vec![tip.clone()],
            // With its birth time where the filesystem has one: a directory
            // made later can be handed the same inode number (review N4).
            parent_identity: canonical
                .parent()
                .and_then(crate::restore::dir_identity)
                .or_else(|| Some(identity_text(trash.parent.identity()))),
            inside_workspace: self.outer_workspace(&canonical),
        };
        self.write_intent(info)?;
        crash_point("ws-reclaim:intent-recorded-tree-in-place");

        // 4. rename. One more look at the restore record first: a restore
        // into this tree may have been interrupted since the plan was made
        // (the rescue above can take long).
        pause_point("ws-reclaim:intent-recorded-before-rename");
        super::refuse_restore_in(self.registry, Path::new(&record.path), |b| {
            let _ = self.rollback_intent();
            refusal(b.code, b.message, JsonObject::new())
        })?;
        // A stale reclaim locks a linked worktree's registration BEFORE the
        // move, so git never sees it prunable while it waits (H114).
        if self.stale.is_some() {
            if let Some(cleanup) = self.current().reclaim.and_then(|i| i.vcs_cleanup) {
                if let Err(why) =
                    super::cleanup::quarantine_lock(&cleanup, &record.workspace_id, &self.op)
                {
                    let _ = self.rollback_intent();
                    return Err(refusal(
                        "ws/worktree-locked",
                        format!(
                            "the git worktree registration could not be locked for the quarantine \
                             ({why}); the tree was left in place"
                        ),
                        JsonObject::new(),
                    ));
                }
            }
        }
        drop(tree);
        if let Err(err) = trash.parent.rename_noreplace(&trash.name, &trash.rel()) {
            // The tree that was checked may no longer be at its path (moved,
            // removed, or taken by another run). Then the record is not put
            // back to `ready`: a ready record with no tree has no way out, and
            // the message says what is there (H170).
            // A mount point cannot be renamed, and is still there.
            let is_mount = checkpoint_fs::mounts::is_mount_point(&canonical).unwrap_or(false);
            let in_place = is_mount
                || trash
                    .parent
                    .open_child_root(&trash.name)
                    .is_ok_and(|dir| dir.identity() == identity);
            if !in_place {
                let state = self.current().state;
                return Err(refusal(
                    "ws/trash-rename-failed",
                    format!(
                        "could not move {} into the trash area: {}. The tree that was checked is \
                         no longer at {}, so its record was not put back to ready (it says {state}). \
                         Look with `ckpt ws list`; a reclaiming record is finished or reported by \
                         `ckpt ws reclaim {} --yes`",
                        record.path, err.message, record.path, record.name
                    ),
                    JsonObject::from([("code", JsonValue::from(err.code))]),
                ));
            }
            let rolled = self.rollback_intent();
            if is_mount {
                return Err(refusal(
                    "ws/tree-is-mount",
                    format!(
                        "{} is a mount point, so it cannot be moved into the trash area; \
                         unmount it first. The tree was left in place",
                        record.path
                    ),
                    JsonObject::new(),
                ));
            }
            return Err(refusal(
                "ws/trash-rename-failed",
                format!(
                    "could not move {} into the trash area: {}. The tree was left in place{}. \
                     (On Windows a process holding files open in the tree is the usual cause: \
                     close it and retry.)",
                    record.path,
                    err.message,
                    if rolled.is_ok() {
                        ""
                    } else {
                        "; its record could not be reset. Retry ws reclaim with --yes and the original absolute --store"
                    }
                ),
                JsonObject::from([("code", JsonValue::from(err.code))]),
            ));
        }
        let in_trash = match trash.root.open_child_root(&trash.op) {
            Ok(dir) if dir.identity() == identity => dir,
            Ok(_) => {
                return Err(self.undo_rename(
                    &trash,
                    "the directory in the trash area is not the one that was checked",
                ));
            }
            Err(err) => {
                return Err(self.undo_rename(
                    &trash,
                    &format!("the moved tree could not be reopened: {}", err.message),
                ));
            }
        };
        crash_point("ws-reclaim:renamed-to-trash-unverified");
        let mut report = self.in_trash(trash, in_trash, PHASE_INTENT, tip)?;
        report.resumed = plan.resumed_in_place;
        Ok(report)
    }

    // ---- the rescue -------------------------------------------------

    /// Save `tree` onto the head, prove it, and repeat for a tree that
    /// changed in between. Returns the tip and what it covers.
    fn rescue(&mut self, tree: &Path) -> Result<(String, u64, u64), CheckpointError> {
        let policy = self.policy()?.clone();
        for round in 0..MAX_ROUNDS {
            let receipt = save_and_tag(
                self.registry,
                self.ident,
                &self.record.workspace_id,
                tree,
                &policy,
            )?;
            if round == 0 {
                crash_point("ws-reclaim:rescue-saved-unverified");
            }
            if !receipt.unchanged {
                self.wrote_checkpoint = true;
            }
            let proven = verify_objects(&self.store, &receipt.checkpoint_id, &mut self.proven)?;
            self.objects_verified += proven.objects;
            self.bytes_verified += proven.bytes;
            let check = check_tree(&self.store, tree, &self.head, self.identity, &policy)?;
            match check.saved {
                Saved::Saved { checkpoint, .. } if checkpoint == receipt.checkpoint_id => {
                    let files = check.walked.entries.len() as u64;
                    let bytes = check
                        .walked
                        .files()
                        .iter()
                        .map(|f| f.bytes)
                        .fold(0_u64, u64::saturating_add);
                    return Ok((receipt.checkpoint_id, files, bytes));
                }
                Saved::CannotTell { reason } => {
                    return Err(refusal(
                        "ws/cannot-tell",
                        format!("the rescue cannot be verified: {reason}"),
                        JsonObject::new(),
                    ));
                }
                // The tree changed between the save and the check: save again.
                _ => {}
            }
        }
        Err(refusal(
            "ws/tree-changing",
            format!(
                "{} kept changing while it was being saved ({MAX_ROUNDS} attempts); stop \
                 whatever is writing in it and retry. Nothing was deleted",
                self.record.path
            ),
            JsonObject::new(),
        ))
    }

    fn write_intent(&self, info: ReclaimInfo) -> Result<(), CheckpointError> {
        let op = self.op.clone();
        let policy_hash = self.policy()?.hash.clone();
        self.registry
            .update_unnested(&self.record.workspace_id, |r| {
                let mine =
                    r.state == STATE_RECLAIMING && r.reclaim.as_ref().is_some_and(|i| i.op == op);
                if r.state != STATE_READY && !mine {
                    return Err(refusal(
                        "ws/busy",
                        format!(
                            "{} is {}; another reclaim has it. Run `ckpt ws list`",
                            r.name, r.state
                        ),
                        JsonObject::new(),
                    ));
                }
                // A record with another marker nonce is another incarnation
                // of the workspace (reclaimed and restored since this run
                // planned): what was judged is not what stands there now.
                if r.marker_nonce != self.record.marker_nonce {
                    return Err(refusal(
                        "ws/busy",
                        format!(
                            "{} was reclaimed and restored after this reclaim looked at it; \
                             nothing was written. Run it again",
                            r.name
                        ),
                        JsonObject::new(),
                    ));
                }
                // A stale reclaim acts on what it judged: a session begun, or
                // a release taken back, since then stops it here, under the
                // lock, before anything is written (PR #37 review, finding 4).
                if let Some(stale) = &self.stale {
                    let changed = if r.session != self.record.session {
                        Some("a `ws run` session began")
                    } else if stale.released_only && r.released_at.is_none() {
                        Some("its release was taken back")
                    } else {
                        None
                    };
                    if let Some(what) = changed {
                        return Err(refusal(
                            "ws/stale-changed",
                            format!(
                                "{} changed after it was judged ({what}); nothing was written",
                                r.name
                            ),
                            JsonObject::new(),
                        ));
                    }
                }
                r.state = STATE_RECLAIMING.to_string();
                r.rescue_head = Some(self.head.clone());
                r.policy_hash = policy_hash.clone();
                r.last_seen_at = now_iso();
                r.reclaim = Some(info.clone());
                Ok(())
            })
            .map(|_| ())
    }

    /// Put the record back to `ready` after a rename that did not happen, or
    /// one undone. Only while this run's own intent stands and nothing has
    /// been deleted ([`may_roll_back`]): a record another run moved on
    /// (`deleting`, `reclaimed`, quarantined, held, ready again) is left as
    /// it is and the answer is `ws/busy` (H170).
    fn rollback_intent(&self) -> Result<(), CheckpointError> {
        let op = self.op.clone();
        let stale = self.stale.is_some();
        let (_, cleanup) = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                if !may_roll_back(r, &op) {
                    return Err(changed_under_run(
                        r,
                        PHASE_INTENT,
                        "it was not put back to ready",
                    ));
                }
                let cleanup = r.reclaim.as_ref().and_then(|i| i.vcs_cleanup.clone());
                r.state = STATE_READY.to_string();
                r.reclaim = None;
                // A stale reclaim stopped because the tree is in use or
                // changed: it is not done with, whatever its release said.
                if stale {
                    r.released_at = None;
                }
                Ok(cleanup)
            })?;
        // The tree is back at its path: a quarantine lock of this operation
        // goes (only that one; H114).
        if let Some(cleanup) = cleanup {
            super::cleanup::quarantine_unlock(&cleanup, &self.record.workspace_id, &op);
        }
        Ok(())
    }

    /// The record as it stands now, read again (never the plan's copy, and
    /// never a fallback to it when the registry cannot be read).
    fn reread(&self) -> Result<Option<Record>, CheckpointError> {
        Ok(self
            .registry
            .list()?
            .records
            .into_iter()
            .find(|r| r.workspace_id == self.record.workspace_id))
    }

    fn open_trash_area(
        &self,
        canonical: &Path,
        identity: HandleIdentity,
    ) -> Result<Trash, CheckpointError> {
        let parent_path = canonical.parent().ok_or_else(|| {
            refusal(
                "ws/trash-unavailable",
                format!(
                    "{} has no parent directory to hold a trash area",
                    canonical.display()
                ),
                JsonObject::new(),
            )
        })?;
        let name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                refusal(
                    "ws/path-not-utf8",
                    "the tree's name is not UTF-8",
                    JsonObject::new(),
                )
            })?
            .to_string();
        let parent = PlatformRootedDir::open(parent_path)?;
        // The name must still denote the inode that was checked.
        let bound = parent.open_child_root(&name)?;
        if bound.identity() != identity {
            return Err(refusal(
                "ws/identity-changed",
                format!(
                    "{} was replaced while it was being opened",
                    canonical.display()
                ),
                JsonObject::new(),
            ));
        }
        drop(bound);
        if parent.identity().device != identity.device {
            return Err(refusal(
                "ws/trash-cross-volume",
                format!(
                    "{} is a separate volume from its parent directory, so the tree cannot be \
                     renamed into a trash area beside it; nothing was changed",
                    canonical.display()
                ),
                JsonObject::new(),
            ));
        }
        parent.ensure_dir_all(TRASH_DIR).map_err(|err| {
            refusal(
                "ws/trash-unavailable",
                format!(
                    "cannot create {TRASH_DIR} in {}: {}",
                    parent_path.display(),
                    err.message
                ),
                JsonObject::new(),
            )
        })?;
        let root = parent.open_child_root(TRASH_DIR)?;
        let trash = Trash {
            path: parent_path.join(TRASH_DIR).join(&self.op),
            parent,
            name,
            root,
            op: self.op.clone(),
        };
        if trash.root.metadata(&trash.op)?.is_some() {
            return Err(refusal(
                "ws/trash-occupied",
                format!("{} already exists", trash.path.display()),
                JsonObject::new(),
            ));
        }
        Ok(trash)
    }

    // ---- steps 5 to 10 -----------------------------------------------

    /// With the tree in the trash area: verify, stamp, delete, clean up,
    /// record. `phase` is where the record stands (`intent`: verification
    /// still to do; `deleting`: the rescue is final).
    fn in_trash(
        mut self,
        trash: Trash,
        tree: PlatformRootedDir,
        phase: &str,
        recorded_tip: String,
    ) -> Result<ReclaimReport, CheckpointError> {
        let resumed_deleting = phase == PHASE_DELETING;
        // The record as it stands now, not as the plan saw it: it must still
        // be this run's operation at the phase the run planned with. Anything
        // else is another run's doing, and this one stops with the tree where
        // it is and nothing deleted (H170).
        let now = match self.reread()? {
            Some(now) if still_at(&now, &self.op, phase) => now,
            other => {
                let why = format!(
                    "the tree was left at {} and nothing was deleted",
                    trash.path.display()
                );
                return Err(match other {
                    Some(now) => changed_under_run(&now, phase, &why),
                    None => refusal(
                        "ws/busy",
                        format!(
                            "the record of {} is gone from the registry; {why}",
                            self.record.name
                        ),
                        JsonObject::new(),
                    ),
                });
            }
        };
        // A stale reclaim quarantines; it deletes only through a purge. An
        // ordinary resume of one never deletes before its time. This run's
        // own mode decides first: `self.record` is the record as the run
        // began, before its intent (and `due_at`) was written.
        let quarantine = self.stale.is_some()
            || now
                .reclaim
                .as_ref()
                .is_some_and(|info| info.due_at.is_some());
        // A purge that has not begun to delete (`purging`, or an older
        // binary's `deleting` without `delete_started`) is purged again, never
        // finished here (H116).
        let purge_pending = phase == PHASE_PURGING
            || (resumed_deleting && now.reclaim.as_ref().is_some_and(purge_not_begun));
        if quarantine && !self.purging && (phase == PHASE_INTENT || purge_pending) {
            if self.stale.is_none() || purge_pending {
                return Err(quarantine_pending(&self.record));
            }
            self.check_trash_restore(&trash)?;
            return self.quarantine(trash, tree, recorded_tip);
        }
        // The history checks the plan made were made BEFORE the tree moved
        // and BEFORE the rescue was written; a commit or an edit can have
        // landed since. Ask again, on the tree where it now stands. Not once
        // a delete is under way: files already gone would read as edits.
        if !resumed_deleting {
            self.recheck_history(&trash)?;
        }
        // Prove the tree against the rescue, saving what a still-running
        // process added. The walk that proves it is the delete's accounting.
        let settled = self.settle(&trash, resumed_deleting, &recorded_tip)?;
        let (tip, known) = (settled.tip, settled.known);
        if !resumed_deleting {
            crash_point("ws-reclaim:trash-verified-rescue-unstamped");
        }
        self.stamp()?;
        crash_point("ws-reclaim:rescue-stamped-deleting-unrecorded");
        let planned_bytes = self
            .record
            .reclaim
            .as_ref()
            .map_or(0, |i| i.saved_bytes.saturating_add(i.ignored_bytes));
        // Record the final rescue. A delete under way that had to save files
        // written during it moves the tip: say so, because that tip holds
        // only what was left in the tree then.
        let note = (resumed_deleting && tip != recorded_tip).then(|| {
            format!(
                "{SPLIT_RESCUE_NOTE} a delete was already under \
                 way, so a second checkpoint {tip} saved what was still in the tree then; \
                 checkpoint {recorded_tip} holds the tree as it was first verified (restore \
                 both to get everything)"
            )
        });
        // A purge stays `purging` until its first unlink, and writes
        // `deleting` with `delete_started` (below). Stopped before then it
        // is purged again: activity and content are looked at again, and a
        // change holds the tree. Read as `deleting`, it would be finished as
        // an ordinary reclaim, which saves a change and deletes (H116).
        if !self.purging && (!resumed_deleting || note.is_some()) {
            let tip_now = tip.clone();
            let totals = (!resumed_deleting && tip != recorded_tip)
                .then(|| manifest_totals(&self.store, &tip))
                .flatten();
            let (updated, ()) =
                self.registry
                    .update("ws-reclaim", &self.record.workspace_id, |r| {
                        // Only from the phase this run planned with: a
                        // record another run moved on is not taken (H170).
                        if !still_at(r, &self.op, phase) {
                            return Err(changed_under_run(r, phase, "nothing was deleted"));
                        }
                        match r.reclaim.as_mut() {
                            Some(info) => {
                                info.phase = PHASE_DELETING.to_string();
                                // Resumed: what was deleted before is only in
                                // the earlier parts (kept). Fresh: nothing is
                                // deleted yet, this tip is the whole tree.
                                info.record_rescue_tip(&tip_now, !resumed_deleting, totals);
                                if let Some(note) = &note {
                                    info.add_note(note);
                                }
                                Ok(())
                            }
                            _ => Err(refusal(
                                "ws/busy",
                                "the reclaim record changed under this run",
                                JsonObject::new(),
                            )),
                        }
                    })?;
            self.record = updated;
        }
        crash_point("ws-reclaim:deleting-recorded-nothing-deleted");
        pause_point("ws-reclaim:deleting-recorded-before-delete");
        // An interrupted restore into the tree where it NOW stands (`--root`
        // at its trash path) stops every delete: purge, resume, fresh (R20).
        self.check_trash_restore(&trash)?;

        // THE LAST LOOK, immediately before the first unlink (everything
        // above, the walk, the hashing, the rescue, the stamp, the record,
        // takes time in which a commit, a stash or an edit can land). Once the
        // delete has begun (`delete_started`) files are gone and their
        // absence must not be read as edits, so the look is made only before.
        let began = self
            .record
            .reclaim
            .as_ref()
            .is_some_and(|info| info.delete_started);
        let snapshot = if began {
            // A resume compares against what the record holds: the snapshot
            // of the last look, renewed at every stop of the gate.
            self.record
                .reclaim
                .as_ref()
                .and_then(|info| info.history_snapshot.clone())
        } else {
            // INVARIANT: a stale reclaim reaches the delete only through a
            // purge that compared the tree with its rescue after its grace.
            if self.stale.is_some() && !self.purging {
                return Err(self.stopped(
                    "internal: a stale reclaim reached the delete without its purge; nothing was \
                     deleted",
                    "ws/stale-invariant",
                ));
            }
            let snapshot = self.last_look(&trash)?;
            let purged_tip = self.purging.then_some(tip.as_str());
            self.mark_delete_started(snapshot.as_deref(), purged_tip)?;
            snapshot
        };

        let removed = self.delete(&trash, tree, &known, snapshot)?;
        crash_point("ws-reclaim:tree-gone-record-unfinished");

        // A resumed deletion only saw what was left; the figure measured
        // before it began is the honest one.
        let measured = if resumed_deleting {
            planned_bytes
        } else {
            removed.bytes
        };
        self.finish(measured)
    }

    /// The live workspace `tree` lies inside, if any (`ws adopt` allows
    /// nesting): recorded so a restore may put it back there and nowhere
    /// else inside a workspace.
    fn outer_workspace(&self, tree: &Path) -> Option<String> {
        self.registry
            .list()
            .ok()?
            .records
            .into_iter()
            .filter(|r| {
                r.workspace_id != self.record.workspace_id
                    && !crate::registry::is_history(&r.state)
                    && Path::new(&r.path) != tree
                    && tree.starts_with(&r.path)
            })
            .max_by_key(|r| r.path.len())
            .map(|r| r.workspace_id)
    }

    fn current(&self) -> Record {
        self.registry
            .list()
            .ok()
            .and_then(|l| {
                l.records
                    .into_iter()
                    .find(|r| r.workspace_id == self.record.workspace_id)
            })
            .unwrap_or_else(|| self.record.clone())
    }

    /// Compare the tree in the trash with the rescue; save what a still
    /// running process added; give up for one that will not hold still (the
    /// tree is moved back when nothing has been deleted from it yet).
    ///
    /// Returns the final tip and the accounting the delete is held to, built
    /// from the very walk that proved the tree against that tip. Where a
    /// delete is already under way (`deleting`) files the rescue holds are
    /// legitimately gone, so that is the one difference allowed; anything
    /// added or changed is saved first, as a second checkpoint.
    fn settle(
        &mut self,
        trash: &Trash,
        deleting: bool,
        recorded: &str,
    ) -> Result<Settled, CheckpointError> {
        // The RESOLVED policy (possibly inherited from the project), not
        // whatever `.ckptignore` the tree itself holds: it decides what is
        // ignored, so it decides what the delete may remove unaccounted.
        let policy = if deleting {
            self.rescue_policy(recorded)?
        } else {
            self.trash_policy(&trash.path)?
        };
        for _ in 0..MAX_ROUNDS {
            let check = check_tree(&self.store, &trash.path, &self.head, self.identity, &policy)?;
            // A file left at a private name by a removal or a restore that
            // stopped: neither ignored output nor project data to save under
            // that name (H136). Nothing is saved or deleted while one is there.
            // Inside the ignored paths too, which this walk does not list: a
            // fresh run's history check has just measured them, and its last
            // look measures them again immediately before the first unlink
            // (both refuse through `history_blockers`); a resumed delete,
            // which makes neither, looks now.
            let aside = crate::observe::aside_names(&trash.path, &check.walked, deleting);
            if !aside.is_empty() {
                let why = super::delete::aside_message(&aside, &trash.path);
                return Err(self.give_up_as(trash, deleting, &why, "ws/aside-entry"));
            }
            let proven = match &check.saved {
                Saved::Saved { checkpoint, .. } => Some(checkpoint.clone()),
                Saved::Unsaved(unsaved)
                    if deleting && unsaved.added == 0 && unsaved.modified == 0 =>
                {
                    Some(unsaved.checkpoint.clone())
                }
                Saved::CannotTell { reason } => {
                    return Err(self.give_up_as(
                        trash,
                        deleting,
                        &format!("the tree in the trash area cannot be verified: {reason}"),
                        "ws/cannot-tell",
                    ));
                }
                _ => None,
            };
            if let Some(tip) = proven {
                // The tree matches the tip; the store must still be able to
                // serve it. A resumed run is a new process that has proven
                // nothing, and the store can have lost objects since (a
                // fresh run's `proven` set makes this a no-op for what it
                // already read back). Nothing is deleted on a rescue the
                // store cannot serve.
                let proven_now = verify_objects(&self.store, &tip, &mut self.proven)?;
                self.objects_verified += proven_now.objects;
                self.bytes_verified += proven_now.bytes;
                let known = self.known_from(&check.walked, &tip)?;
                return Ok(Settled { tip, known });
            }
            // A purge compared the tree with its rescue a moment ago: a change
            // since is activity, and holds the tree (never saved and deleted).
            if self.purging {
                return Err(self.hold("it changed after the purge compared it with its rescue"));
            }
            // Written to after the rescue: a delta rescue from here.
            let receipt = save_and_tag(
                self.registry,
                self.ident,
                &self.record.workspace_id,
                &trash.path,
                &policy,
            )?;
            self.delta_rescues += 1;
            if !receipt.unchanged {
                self.wrote_checkpoint = true;
            }
            let proven = verify_objects(&self.store, &receipt.checkpoint_id, &mut self.proven)?;
            self.objects_verified += proven.objects;
            self.bytes_verified += proven.bytes;
        }
        Err(self.give_up(
            trash,
            deleting,
            &format!(
                "the tree kept changing after it was moved ({MAX_ROUNDS} delta rescues); a \
                 process is still writing in it"
            ),
        ))
    }

    /// What the delete may remove, from the walk that proved `tip`. Files the
    /// platform gives no stat identity for are recognised by the digest the
    /// rescue manifest holds for them.
    fn known_from(&self, walked: &Walked, tip: &str) -> Result<Known, CheckpointError> {
        // The digests are the re-check for files a stamp cannot settle (hard
        // links, the racy margin), so they are read for every tree that has a
        // file.
        let needs_digests = walked
            .entries
            .iter()
            .any(|e| matches!(e.kind, WalkEntryKind::File { .. }));
        let mut hashes = HashMap::new();
        if needs_digests {
            let manifest = load_manifest(&StoreReader::new(&self.store), tip).map_err(|why| {
                refusal(
                    "ws/rescue-unverified",
                    format!("the rescue checkpoint's manifest could not be read: {why}"),
                    JsonObject::new(),
                )
            })?;
            for entry in manifest.entries() {
                if let ManifestEntry::File {
                    path,
                    hash: Some(hash),
                    ..
                } = entry
                {
                    hashes.insert(path.clone(), hash.clone());
                }
            }
        }
        Ok(Known::from_walk(walked, &hashes))
    }

    /// The tree cannot be proven or will not hold still. Before any delete it
    /// is moved back; with one under way it stays in the trash, reported.
    fn give_up(&self, trash: &Trash, deleting: bool, why: &str) -> CheckpointError {
        self.give_up_as(trash, deleting, why, "ws/tree-changing")
    }

    /// [`Self::give_up`] with the refusal code that fits (a verification that
    /// could not be made is `ws/cannot-tell`, exit 3, not a changing tree).
    fn give_up_as(
        &self,
        trash: &Trash,
        deleting: bool,
        why: &str,
        code: &'static str,
    ) -> CheckpointError {
        if deleting {
            self.stopped(why, code)
        } else {
            self.undo_rename_as(trash, why, code)
        }
    }

    /// Version-control state that gates the reclaim, asked of the tree in the
    /// trash: anything the plan would now refuse on moves the tree back and
    /// refuses with the plan's own code.
    fn recheck_history(&self, trash: &Trash) -> Result<(), CheckpointError> {
        // Under the policy this run began with (possibly inherited from the
        // project), never one re-derived from the trashed tree's own files.
        // A changed policy is the policy-changed refusal as it stands (the
        // tree stays in the trash, with its way out); not a reason to move it.
        let policy = self.trash_policy(&trash.path)?;
        let status =
            match workspace_status_under(&trash.path, &self.store, Some(&self.head), Some(&policy))
            {
                Ok(status) => status,
                Err(err) => {
                    return Err(self.undo_rename_as(
                        trash,
                        &format!(
                            "the tree in the trash area could not be looked at again: {}",
                            err.message
                        ),
                        "ws/cannot-tell",
                    ))
                }
            };
        let (blockers, _) = super::history_blockers(&trash.path, &status, self.keep_branch);
        // A "could not find out" outranks a verdict for the exit code (it is
        // the less certain answer); every code that fired is in the message.
        let Some(primary) = blockers
            .iter()
            .find(|b| b.cannot_tell)
            .or_else(|| blockers.first())
        else {
            return Ok(());
        };
        let all: Vec<&str> = blockers.iter().map(|b| b.code).collect();
        Err(self.undo_rename_as(
            trash,
            &format!(
                "{} (this appeared after the plan was made, while the tree was being saved \
                 and moved; everything that now refuses: {})",
                primary.message,
                all.join(", ")
            ),
            primary.code,
        ))
    }

    /// Move the tree back to its own path and set the record to `ready`, or
    /// say exactly where things stand. Always returns the refusal to give.
    fn undo_rename(&self, trash: &Trash, why: &str) -> CheckpointError {
        self.undo_rename_as(trash, why, "ws/tree-changing")
    }

    fn check_trash_restore(&self, trash: &Trash) -> Result<(), CheckpointError> {
        super::refuse_restore_in(self.registry, &trash.path, |b| {
            self.stopped(b.message, b.code)
        })
    }

    /// [`Self::undo_rename`] refusing with `code`.
    fn undo_rename_as(&self, trash: &Trash, why: &str, code: &'static str) -> CheckpointError {
        // A purge never moves the tree back on its own: whatever stops it
        // (a check that cannot be completed, a refusing history, a change)
        // holds the tree in quarantine, where `--move-back` returns it.
        if self.purging {
            return self.hold(why);
        }
        if let Err(err) = self.check_trash_restore(trash) {
            return err;
        }
        let back = trash.parent.rename_noreplace(&trash.rel(), &trash.name);
        match back {
            Ok(()) => match self.rollback_intent() {
                Ok(()) => refusal(
                    code,
                    format!(
                        "{why}. The tree was moved back to {} and nothing was deleted",
                        self.record.path
                    ),
                    JsonObject::new(),
                ),
                Err(err) => self.stopped(
                    format!(
                        "{why}; the tree is back in place but its record could not be reset: {}",
                        err.message
                    ),
                    code,
                ),
            },
            Err(err) => self.stopped(
                format!(
                    "{why}; moving the tree back to {} failed ({}), so it stays at {}",
                    self.record.path,
                    err.message,
                    trash.path.display()
                ),
                code,
            ),
        }
    }

    /// The delete stopped at something a mount explains. Rerunning is refused
    /// by the mount (`ws/nested-mount`), so the way forward is to unmount.
    fn stopped_by_mount(
        &self,
        what: &str,
        mounts: &[String],
        code: &'static str,
    ) -> CheckpointError {
        let list = mounts
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let note = format!("the delete stopped at a mount point ({list}): {what}");
        let op = self.op.clone();
        let _ = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                if let Some(info) = r.reclaim.as_mut() {
                    if info.op == op {
                        info.add_note(&note);
                    }
                }
                Ok(())
            });
        self.stopped(
            format!(
                "{what}. A mount point is in the tree ({list}); nothing in it was touched and \
                 nothing further was deleted. Unmount it, then run the command below to finish \
                 (it is refused while the mount is there)"
            ),
            code,
        )
    }

    /// The last look before the first unlink: the full history questions (the
    /// plan's, under the policy this run began with) asked of the tree as it
    /// stands, plus a snapshot of its refs, stash and HEAD for the gate before
    /// `.git`. A refusal here leaves the tree in the trash under the
    /// reclaiming record (the rescue is already final) and says so.
    fn last_look(&self, trash: &Trash) -> Result<Option<String>, CheckpointError> {
        let policy = self.trash_policy(&trash.path)?;
        let status =
            workspace_status_under(&trash.path, &self.store, Some(&self.head), Some(&policy))
                .map_err(|err| {
                    self.stopped_history(&refusal(
                        "ws/cannot-tell",
                        format!("the tree could not be looked at again: {}", err.message),
                        JsonObject::new(),
                    ))
                })?;
        let (blockers, _) = super::history_blockers(&trash.path, &status, self.keep_branch);
        if let Some(primary) = blockers
            .iter()
            .find(|b| b.cannot_tell)
            .or_else(|| blockers.first())
        {
            let all: Vec<&str> = blockers.iter().map(|b| b.code).collect();
            return Err(self.stopped_history(&refusal(
                primary.code,
                format!(
                    "{} (everything that now refuses: {})",
                    primary.message,
                    all.join(", ")
                ),
                JsonObject::new(),
            )));
        }
        crate::git::history_snapshot(&trash.path).map_err(|why| {
            self.stopped_history(&refusal(
                "ws/cannot-tell",
                format!("the repository's history could not be read: {why}"),
                JsonObject::new(),
            ))
        })
    }

    /// The gate in front of the root `.git`: the history is what it was at the
    /// last look, and the repository still passes the plan's own questions
    /// (unpushed commits, stashes, an operation in progress...). Asked on the
    /// repository alone, so it works with the rest of the tree already gone.
    fn git_gate(&self, tree: &Path, snapshot: Option<&str>) -> Result<(), CheckpointError> {
        // WHENEVER the repository cannot be read and compared, for any reason,
        // the answer is "cannot tell" and `.git` stays. Nothing in the record,
        // `gate_passed` included, authorises deleting a repository that was not
        // just looked at: an interrupted deletion is finished by hand (see
        // `stopped_history`), never on a guess that it is a remnant.
        if let Some(then) = snapshot {
            match crate::git::history_snapshot(tree) {
                Ok(Some(now)) if now == then => {}
                Ok(Some(now)) => {
                    // The change is reported once; the snapshot is renewed so
                    // that a later resume notices what happens AFTER this stop
                    // (never renewed from an unreadable state: see the Err arm).
                    // Unpushed commits and stashes keep refusing below.
                    self.renew_snapshot(&now);
                    return Err(refusal(
                        "ws/history-changed",
                        "the repository's refs, stash or HEAD changed while the rest of the tree \
                         was being deleted (a commit, a stash or a branch move); this state is now \
                         the baseline, and unpushed commits and stashes still refuse. Commits \
                         reachable only from reflogs (after a branch reset, say) are NOT counted \
                         and are deleted with `.git` if you finish: check `git --git-dir \
                         <trash>/.git reflog` first",
                        JsonObject::new(),
                    ));
                }
                Ok(None) => {}
                Err(why) => {
                    return Err(refusal(
                        "ws/cannot-tell",
                        format!("the repository's history could not be read: {why}"),
                        JsonObject::new(),
                    ))
                }
            }
        }
        let facts = super::vcs::probe(tree);
        let blockers = super::vcs::blockers(&facts, self.keep_branch);
        if let Some(primary) = blockers
            .iter()
            .find(|b| b.cannot_tell)
            .or_else(|| blockers.first())
        {
            return Err(refusal(
                primary.code,
                primary.message.clone(),
                JsonObject::new(),
            ));
        }
        // Recorded for the message of a later stop (information only: it
        // never authorises anything).
        self.mark_gate_passed();
        Ok(())
    }

    fn renew_snapshot(&self, now: &str) {
        let op = self.op.clone();
        let _ = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                if let Some(info) = r.reclaim.as_mut() {
                    if info.op == op {
                        info.history_snapshot = Some(now.to_string());
                    }
                }
                Ok(())
            });
    }

    fn mark_gate_passed(&self) {
        let op = self.op.clone();
        let _ = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                if let Some(info) = r.reclaim.as_mut() {
                    if info.op == op {
                        info.gate_passed = true;
                    }
                }
                Ok(())
            });
    }

    /// Record that the first unlink is about to happen (see `last_look`).
    /// A purge's `purged_tip` also records `phase: deleting` and its final
    /// rescue here, in the same write (see [`Self::in_trash`]).
    fn mark_delete_started(
        &mut self,
        snapshot: Option<&str>,
        purged_tip: Option<&str>,
    ) -> Result<(), CheckpointError> {
        let op = self.op.clone();
        let purged_totals = purged_tip.and_then(|tip| manifest_totals(&self.store, tip));
        let (updated, ()) = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                let state = r.state.clone();
                match r.reclaim.as_mut() {
                    Some(info) if info.op == op => {
                        if let Some(tip) = purged_tip {
                            if state != STATE_RECLAIMING || info.phase != PHASE_PURGING {
                                return Err(refusal(
                                    "ws/busy",
                                    "the reclaim record changed under this run",
                                    JsonObject::new(),
                                ));
                            }
                            info.phase = PHASE_DELETING.to_string();
                            // Nothing is deleted yet: the purge's tip is the
                            // whole tree the delete is verified against.
                            info.record_rescue_tip(tip, true, purged_totals);
                        } else if state != STATE_RECLAIMING || info.phase != PHASE_DELETING {
                            // The first unlink is recorded only from the
                            // `deleting` this run wrote or resumed (H170).
                            return Err(refusal(
                                "ws/busy",
                                "the reclaim record changed under this run",
                                JsonObject::new(),
                            ));
                        }
                        info.delete_started = true;
                        info.history_snapshot = snapshot.map(str::to_string);
                        Ok(())
                    }
                    _ => Err(refusal(
                        "ws/busy",
                        "the reclaim record changed under this run",
                        JsonObject::new(),
                    )),
                }
            })?;
        self.record = updated;
        Ok(())
    }

    /// The history changed (or could not be read) between the rescue and the
    /// delete. The tree stays in the trash, whole or with only its `.git`
    /// left, and the record says why.
    fn stopped_history(&self, err: &CheckpointError) -> CheckpointError {
        let note = format!("the delete stopped: {}", err.message);
        let op = self.op.clone();
        let _ = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                if let Some(info) = r.reclaim.as_mut() {
                    if info.op == op {
                        info.add_note(&note);
                    }
                }
                Ok(())
            });
        let trash = self
            .record
            .reclaim
            .as_ref()
            .map_or("the trash area", |i| i.trash_path.as_str());
        let name = &self.record.name;
        let began_removal = self.record.reclaim.as_ref().is_some_and(|i| i.gate_passed);
        // "Nothing in the repository was deleted" only where it is true: the
        // repository (a `.git` directory with a HEAD, or a `.git` file) stands.
        let git = Path::new(trash).join(".git");
        let intact = git.join("HEAD").is_file()
            || std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_file());
        let cannot_read = super::CANNOT_TELL_CODES.contains(&err.code);
        let qgit = crate::restore::git::q(&git.to_string_lossy());
        let state = if cannot_read || !intact {
            // A repository that cannot be read and compared is NEVER removed
            // on a guess, whatever an earlier run recorded.
            format!(
                "The repository in the trash could not be read and compared, so it was NOT \
                 deleted{}. At risk is any commit, stash or ref in it that exists nowhere \
                 else. Look first: `git --git-dir {qgit} log --all --oneline` (or move the tree \
                 back: `mv {} {}`). When you have saved what you need, remove it by hand \
                 (`rm -rf -- {qgit}`) and retry the reclaim of {name} with --yes and the original absolute --store, which then finishes \
                 the record (there is nothing left to delete)",
                if began_removal {
                    " (an earlier run had started to remove it)"
                } else {
                    ""
                },
                crate::restore::git::q(trash),
                crate::restore::git::q(&self.record.path),
            )
        } else {
            "Nothing in the repository was deleted. Deal with it (push or save what is in \
             it), then run the command below to finish"
                .to_string()
        };
        self.stopped(format!("{}. {state}", err.message), err.code)
    }

    /// The delete found a file the rescue does not account for. Record why in
    /// the reclaiming record (best effort: the tree and the rescue are what
    /// matter) and say what to do.
    fn stopped_changed(&self, what: &str) -> CheckpointError {
        let note = format!("the delete stopped: {what}");
        let op = self.op.clone();
        let _ = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                if let Some(info) = r.reclaim.as_mut() {
                    if info.op == op {
                        info.add_note(&note);
                    }
                }
                Ok(())
            });
        self.stopped(
            format!(
                "{what}. The tree changed after the rescue was verified (something is still \
                 writing in it), so nothing further was deleted and nothing that changed was \
                 lost. Stop whatever is writing in it; running the command below saves what \
                 changed and then finishes the delete"
            ),
            "ws/changed-after-verify",
        )
    }

    /// A reclaim whose tree is gone may only be called `reclaimed` if the
    /// rescue it was meant to leave behind is whole: the head exists and every
    /// object its tip (and the recorded checkpoint) names reads back intact.
    /// Otherwise the record says `damaged`, with what is wrong, and this
    /// returns the refusal to report.
    fn require_rescue_whole(&mut self, info: &ReclaimInfo) -> Result<(), CheckpointError> {
        let Some(problem) = self.rescue_problem(info) else {
            return Ok(());
        };
        let op = self.op.clone();
        let note = format!("the tree is gone and the rescue is not whole: {problem}");
        let recorded = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                if let Some(info) = r.reclaim.as_mut() {
                    if info.op == op {
                        info.add_note(&note);
                        r.state = STATE_DAMAGED.to_string();
                    }
                }
                Ok(())
            });
        Err(refusal(
            "ws/reclaim-damaged",
            format!(
                "{}'s tree is gone but its rescue is not whole: {problem}. It was NOT marked \
                 reclaimed{}",
                self.record.name,
                if recorded.is_ok() {
                    "; its record now says `damaged`"
                } else {
                    " (and its record could not be updated)"
                }
            ),
            JsonObject::from([(
                "workspace_id",
                JsonValue::from(self.record.workspace_id.as_str()),
            )]),
        ))
    }

    fn rescue_problem(&mut self, info: &ReclaimInfo) -> Option<String> {
        let reader = StoreReader::new(&self.store);
        let tip = match reader.resolve(Some(self.head.as_str())) {
            Ok(resolved) => resolved.id,
            Err(err) => {
                return Some(format!(
                    "the rescue head {} cannot be read ({})",
                    self.head,
                    err.code_string()
                ))
            }
        };
        let mut checkpoints = vec![tip];
        if let Some(recorded) = &info.rescue_checkpoint {
            if !checkpoints.contains(recorded) {
                checkpoints.push(recorded.clone());
            }
        }
        for checkpoint in checkpoints {
            if let Err(err) = verify_objects(&self.store, &checkpoint, &mut self.proven) {
                return Some(format!("checkpoint {checkpoint}: {}", err.message));
            }
        }
        None
    }

    fn stamp(&self) -> Result<(), CheckpointError> {
        let workspace = self.record.workspace_id.clone();
        let head = self.head.clone();
        self.registry.locked("ws-reclaim", || {
            let publisher = Publisher::open(&self.store)?;
            HeadStore::new(&publisher).stamp_workspace_rescue(&head, &workspace)?;
            Ok(())
        })
    }

    /// Delete the tree's contents and root, and witness that it is gone.
    ///
    /// The root `.git` is removed LAST. Everything else goes first; then the
    /// history is looked at once more (`git_gate`) against the snapshot taken
    /// at the last look, and only if nothing changed does `.git` go. A commit
    /// or stash made while the rest was being deleted is in a `.git` that is
    /// still whole, and stops the delete there.
    ///
    /// THE RESIDUAL WINDOW, stated plainly: a commit made after `git_gate`
    /// and before (or while) `.git` itself is removed is lost with it. Nothing
    /// here can close that, because the repository is the only place the
    /// commit exists and unlinking it is the delete. It is the length of one
    /// directory removal, not of the reclaim.
    fn delete(
        &self,
        trash: &Trash,
        tree: PlatformRootedDir,
        known: &Known,
        snapshot: Option<String>,
    ) -> Result<Removed, CheckpointError> {
        let mut before_git = || -> Result<(), CheckpointError> {
            pause_point("ws-reclaim:contents-deleted-git-standing");
            self.git_gate(&trash.path, snapshot.as_deref())
        };
        let removed = remove_known_gated(
            &tree,
            known,
            &mut |n| {
                if n == 1 {
                    crash_point("ws-reclaim:mid-delete");
                }
            },
            &mut before_git,
        )
        .map_err(|err| {
            // The history gate's own refusals pass through unchanged: they
            // name what changed, and the tree (with its `.git`) stays.
            if err.code.starts_with("ws/")
                && !matches!(err.code, "ws/delete-failed" | "ws/changed-after-verify")
            {
                return self.stopped_history(&err);
            }
            // A mount in the tree cannot be saved away or waited out: a rerun
            // is refused by the same mount. Say to unmount it.
            let mounts = super::mounts::scan_tree(&trash.path);
            if !mounts.mounts.is_empty() && err.code != "ws/delete-failed" {
                return self.stopped_by_mount(
                    &err.message,
                    &mounts.mounts,
                    "ws/changed-after-verify",
                );
            }
            if err.code == "ws/changed-after-verify" {
                return self.stopped_changed(&err.message);
            }
            if err.code == "ws/delete-failed" && !mounts.mounts.is_empty() {
                return self.stopped_by_mount(&err.message, &mounts.mounts, "ws/delete-failed");
            }
            self.stopped(
                format!("deleting the tree failed: {}", err.message),
                "ws/delete-failed",
            )
        })?;
        crash_point("ws-reclaim:contents-deleted-root-standing");
        drop(tree);
        // Another run finishing the same reclaim may have removed the
        // root first: absence is the goal either way.
        if let Err(err) = trash.root.remove_empty_dir(&trash.op) {
            if trash.root.metadata(&trash.op)?.is_some() {
                return Err(self.stopped(
                    format!("removing the emptied tree failed: {}", err.message),
                    "ws/delete-failed",
                ));
            }
        }
        if trash.root.metadata(&trash.op)?.is_some() {
            return Err(self.stopped(
                format!("{} is still there after its removal", trash.path.display()),
                "ws/delete-failed",
            ));
        }
        Ok(removed)
    }

    /// Steps 9 and 10: the VCS bookkeeping and the final record.
    fn finish(self, measured_freed: u64) -> Result<ReclaimReport, CheckpointError> {
        // The stamp is idempotent; a run resumed after the tree is gone
        // still owes it.
        self.stamp()?;
        let current = self.current();
        let cleanup = current
            .reclaim
            .as_ref()
            .and_then(|i| i.vcs_cleanup.clone())
            .map(|c| super::cleanup::run(&c));
        crash_point("ws-reclaim:vcs-cleaned-record-unfinished");
        let now = now_iso();
        let freed = measured_freed;
        let (record, ()) = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                match r.reclaim.as_mut() {
                    Some(info) if info.op == self.op && r.state == STATE_RECLAIMING => {
                        info.phase = PHASE_DONE.to_string();
                        info.reclaimed_at = Some(now.clone());
                        info.bytes_freed = Some(freed);
                        info.vcs_cleanup = cleanup.clone();
                        r.state = STATE_RECLAIMED.to_string();
                        r.last_seen_at = now.clone();
                        Ok(())
                    }
                    _ => Err(refusal(
                        "ws/busy",
                        "the reclaim record changed under this run",
                        JsonObject::new(),
                    )),
                }
            })?;
        if let Some(parent) = Path::new(&record.path).parent() {
            super::restore_record::tidy(self.registry, parent);
        }
        let info = record.reclaim.clone();
        Ok(ReclaimReport {
            rescue_head: self.head.clone(),
            rescue_checkpoint: info.as_ref().and_then(|i| i.rescue_checkpoint.clone()),
            bytes_freed: freed,
            record,
            already_reclaimed: false,
            resumed: false,
            wrote_checkpoint: self.wrote_checkpoint,
            delta_rescues: self.delta_rescues,
            objects_verified: self.objects_verified,
            bytes_verified: self.bytes_verified,
        })
    }

    // ---- resume ------------------------------------------------------

    fn resume(mut self, plan: &ResumePlan) -> Result<ReclaimReport, CheckpointError> {
        let record = plan.record.clone();
        let Some(info) = record.reclaim.clone() else {
            return Err(refusal(
                "ws/reclaim-record-damaged",
                format!(
                    "{} is reclaiming but its record names no operation",
                    record.name
                ),
                JsonObject::new(),
            ));
        };
        self.op = info.op.clone();
        let mut report = if plan.location == super::Location::InTrash {
            let trash = self.reopen_trash(&record, &info)?;
            if trash.root.metadata(&trash.op)?.is_none() {
                // Another run finished the deletion between the plan and
                // now: only the record is left. (Or the tree was removed by
                // hand: the rescue must be whole before this is `reclaimed`.)
                self.require_rescue_whole(&info)?;
                let measured = info.saved_bytes.saturating_add(info.ignored_bytes);
                let mut report = self.finish(measured)?;
                report.resumed = true;
                return Ok(report);
            }
            let in_trash = trash.root.open_child_root(&trash.op)?;
            // The plan-time scans, again, on the tree where it stands now:
            // a mount can have appeared since the run that stopped.
            let findings = super::mounts::scan_tree(&trash.path);
            if let Some(blocker) = findings.blockers(false).into_iter().next() {
                return Err(self.stopped(blocker.message, blocker.code));
            }
            // The directory in the trash must be shown to be the one this
            // reclaim moved there. A record that names no identity cannot
            // show it, so that is "cannot tell", never "skip the check".
            let Some(want) = &info.dir_identity else {
                return Err(refusal(
                    "ws/cannot-tell",
                    format!(
                        "the record of {} names no directory identity for the tree in the trash \
                         area, so {} cannot be shown to be the tree this reclaim moved there; it \
                         was not touched",
                        record.name,
                        trash.path.display()
                    ),
                    JsonObject::new(),
                ));
            };
            if &identity_text(in_trash.identity()) != want {
                return Err(refusal(
                    "ws/trash-mismatch",
                    format!(
                        "{} is not the directory this reclaim moved there (identity {} \
                         recorded, {} found); it was not touched",
                        trash.path.display(),
                        want,
                        identity_text(in_trash.identity())
                    ),
                    JsonObject::new(),
                ));
            }
            if info.phase == PHASE_INTENT && !marker_agrees(&in_trash, &record) {
                return Err(refusal(
                    "ws/marker-mismatch",
                    format!(
                        "the marker in {} does not match the registry record for {}; it was \
                         not touched",
                        trash.path.display(),
                        record.workspace_id
                    ),
                    JsonObject::new(),
                ));
            }
            let tip = info.rescue_checkpoint.clone().unwrap_or_default();
            self.identity = Some(in_trash.identity());
            let phase = info.phase.clone();
            self.in_trash(trash, in_trash, &phase, tip)?
        } else {
            // The tree is gone from the trash area and from its path (the
            // deletion finished, or something else removed it): what is
            // left is the stamp, the VCS cleanup and the record. But `gone`
            // can also mean a tree removed by hand before the rescue was
            // complete, or a different directory now standing at the path:
            // only a rescue that reads back whole earns `reclaimed`.
            self.require_rescue_whole(&info)?;
            let measured = info.saved_bytes.saturating_add(info.ignored_bytes);
            self.finish(measured)?
        };
        report.resumed = true;
        Ok(report)
    }

    // ---- stale reclaim: quarantine, purge, hold --------------------

    /// Steps 2-4 of a stale reclaim, with the tree just moved into the trash
    /// area: prove it against the rescue, look for anything still using it
    /// (moving it back if something is), free its ignored output, and record
    /// it quarantined until `due_at`.
    fn quarantine(
        mut self,
        trash: Trash,
        tree: PlatformRootedDir,
        recorded_tip: String,
    ) -> Result<ReclaimReport, CheckpointError> {
        let stale = self.stale.clone().unwrap_or(StaleOptions {
            grace: std::time::Duration::from_secs(24 * 60 * 60),
            sudo_scan: false,
            released_only: false,
        });
        self.recheck_history(&trash)?;
        let settled = self.settle(&trash, false, &recorded_tip)?;
        if settled.tip != recorded_tip {
            // Written to between the rescue and the move: that is activity.
            // The delta rescue keeps what was written; the tree goes back.
            return Err(self.undo_rename_as(
                &trash,
                "the tree changed while it was being moved into quarantine (the change is saved \
                 on the rescue head)",
                "ws/stale-changed",
            ));
        }
        // Step 3: look again, now that no new process can open the tree by
        // its old path. (Its change time is not looked at: the move itself
        // changed it.)
        if let Some((why, code)) = crate::activity::stale_blocker(&trash.path, stale.sudo_scan) {
            return Err(self.undo_rename_as(&trash, &why, code));
        }
        // Step 4: free only what `.ckptignore` designates disposable.
        let freed =
            match super::delete::remove_known(&tree, &settled.known.ignored_only(), &mut |_| {}) {
                Ok(removed) => removed,
                Err(err) => {
                    return Err(self.hold(&format!(
                    "freeing its ignored output stopped ({}); the rest of the tree is untouched",
                    err.message
                )));
                }
            };
        drop(tree);
        let tip = settled.tip;
        let quarantined_totals = manifest_totals(&self.store, &tip);
        let now = now_iso();
        let (record, ()) = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                match r.reclaim.as_mut() {
                    Some(info)
                        if info.op == self.op
                            && r.state == STATE_RECLAIMING
                            && info.phase == PHASE_INTENT =>
                    {
                        info.phase = PHASE_QUARANTINED.to_string();
                        info.record_rescue_tip(&tip, true, quarantined_totals);
                        info.bytes_freed = Some(freed.bytes);
                        r.state = STATE_QUARANTINED.to_string();
                        r.last_seen_at = now.clone();
                        Ok(())
                    }
                    _ => Err(refusal(
                        "ws/busy",
                        "the reclaim record changed under this run",
                        JsonObject::new(),
                    )),
                }
            })?;
        Ok(ReclaimReport {
            rescue_head: self.head.clone(),
            rescue_checkpoint: Some(tip),
            bytes_freed: freed.bytes,
            record,
            already_reclaimed: false,
            resumed: false,
            wrote_checkpoint: self.wrote_checkpoint,
            delta_rescues: self.delta_rescues,
            objects_verified: self.objects_verified,
            bytes_verified: self.bytes_verified,
        })
    }

    /// Keep the tree where it is in the trash area and mark the workspace
    /// held: nothing deletes it, `--move-back` returns it.
    fn hold(&self, why: &str) -> CheckpointError {
        let op = self.op.clone();
        let note = why.to_string();
        let written = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                let holdable = r.state == STATE_RECLAIMING || r.state == STATE_QUARANTINED;
                if let Some(info) = r
                    .reclaim
                    .as_mut()
                    .filter(|i| i.op == op && holdable && !i.delete_started)
                {
                    info.phase = PHASE_HELD.to_string();
                    info.add_note(&note);
                    r.state = STATE_HELD.to_string();
                }
                Ok(())
            });
        let trash = self
            .current()
            .reclaim
            .as_ref()
            .map_or(String::new(), |i| i.trash_path.clone());
        refusal(
            "ws/stale-held",
            format!(
                "{why}. {} is held at {trash}: nothing will delete it; `ckpt ws reclaim {} \
                 --move-back` returns it{}",
                self.record.name,
                self.record.name,
                if written.is_ok() {
                    ""
                } else {
                    " (its record could not be updated)"
                }
            ),
            JsonObject::from([(
                "workspace_id",
                JsonValue::from(self.record.workspace_id.as_str()),
            )]),
        )
    }

    fn reopen_trash(&self, record: &Record, info: &ReclaimInfo) -> Result<Trash, CheckpointError> {
        let path = PathBuf::from(&info.trash_path);
        let parent_path = Path::new(&record.path).parent().ok_or_else(|| {
            refusal(
                "ws/trash-mismatch",
                "the recorded path has no parent",
                JsonObject::new(),
            )
        })?;
        let expect = parent_path.join(TRASH_DIR).join(&info.op);
        if path != expect {
            return Err(refusal(
                "ws/trash-mismatch",
                format!(
                    "the recorded trash path {} is not {}",
                    path.display(),
                    expect.display()
                ),
                JsonObject::new(),
            ));
        }
        let name = Path::new(&record.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let parent = PlatformRootedDir::open(parent_path)?;
        let root = parent.open_child_root(TRASH_DIR)?;
        Ok(Trash {
            parent,
            name,
            root,
            op: info.op.clone(),
            path,
        })
    }
}

/// `now` plus `after`, as the registry writes times.
fn iso_after(after: std::time::Duration) -> String {
    let ms = std::time::SystemTime::now()
        .checked_add(after)
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(i64::MAX, |d| {
            i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
        });
    checkpoint_store::iso_ms_utc(ms)
}

/// Run a stale reclaim: quarantine a fresh candidate, or finish the
/// quarantine of one a crashed run began. Never deletes project data.
pub fn quarantine(
    registry: &Registry,
    ident: &StoreIdentity,
    plan: Plan,
    stale: &StaleOptions,
) -> Result<ReclaimReport, CheckpointError> {
    match plan {
        Plan::Fresh(plan) => {
            if let Some(blocker) = plan.blockers.first() {
                return Err(refusal(
                    blocker.code,
                    blocker.message.clone(),
                    JsonObject::new(),
                ));
            }
            let mut run = Run::new(registry, ident, &plan.record, &plan.op);
            run.stale = Some(stale.clone());
            run.fresh(&plan)
        }
        Plan::Resume(resume)
            if resume
                .record
                .reclaim
                .as_ref()
                .is_some_and(|i| i.due_at.is_some() && i.phase == PHASE_INTENT) =>
        {
            let op = resume
                .record
                .reclaim
                .as_ref()
                .map(|i| i.op.clone())
                .unwrap_or_default();
            let mut run = Run::new(registry, ident, &resume.record, &op);
            run.stale = Some(stale.clone());
            run.resume(&resume)
        }
        _ => Err(refusal(
            "ws/not-ready",
            "only a ready workspace, or one whose quarantine was interrupted, can be quarantined",
            JsonObject::new(),
        )),
    }
}

/// Steps 5-6 of a stale reclaim, for a quarantined workspace whose
/// `due_at` has passed: look for activity again, compare every remaining
/// file's CONTENT with the rescue, and delete only a tree that matches
/// exactly. Something using it, a difference, or a tree that cannot be shown
/// to be the one quarantined holds it (`ws/stale-held`); a look that cannot
/// be completed leaves it quarantined (`ws/cannot-tell`).
pub fn purge(
    registry: &Registry,
    ident: &StoreIdentity,
    record: Record,
    stale: &StaleOptions,
) -> Result<ReclaimReport, CheckpointError> {
    let crashed_purge =
        record.state == STATE_RECLAIMING && record.reclaim.as_ref().is_some_and(purge_not_begun);
    if record.state != STATE_QUARANTINED && !crashed_purge {
        return Err(refusal(
            "ws/not-quarantined",
            format!("{} is {}, not quarantined", record.name, record.state),
            JsonObject::new(),
        ));
    }
    let Some(info) = record.reclaim.clone() else {
        return Err(refusal(
            "ws/reclaim-record-damaged",
            format!(
                "{} is quarantined but its record names no operation",
                record.name
            ),
            JsonObject::new(),
        ));
    };
    let due = info
        .due_at
        .as_deref()
        .and_then(checkpoint_format::parse_iso_ms_utc);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    match due {
        Some(due) if due <= now_ms => {}
        _ => return Err(quarantine_pending(&record)),
    }
    let mut run = Run::new(registry, ident, &record, &info.op);
    run.stale = Some(stale.clone());
    let trash = run.reopen_trash(&record, &info)?;
    let in_trash = match trash.root.open_child_root(&trash.op) {
        Ok(dir) => dir,
        Err(err) => {
            return Err(run.hold(&format!(
                "its quarantined tree at {} could not be opened ({})",
                trash.path.display(),
                err.message
            )))
        }
    };
    if info.dir_identity.as_deref() != Some(identity_text(in_trash.identity()).as_str()) {
        return Err(run.hold(&format!(
            "{} is not the directory that was quarantined (its identity changed)",
            trash.path.display()
        )));
    }
    run.identity = Some(in_trash.identity());
    super::refuse_restore_in(registry, &trash.path, |b| {
        refusal(
            b.code,
            format!("{} It stays quarantined.", b.message),
            JsonObject::new(),
        )
    })?;
    if let Some((why, code)) = crate::activity::stale_blocker(&trash.path, stale.sudo_scan) {
        if code == "ws/cannot-tell" {
            return Err(refusal(
                code,
                format!("{why}; it stays quarantined"),
                JsonObject::new(),
            ));
        }
        return Err(run.hold(&why));
    }
    let tip = info.rescue_checkpoint.clone().unwrap_or_default();
    let policy = run.trash_policy(&trash.path)?;
    let check = check_tree(&run.store, &trash.path, &run.head, run.identity, &policy)?;
    match &check.saved {
        Saved::Saved { checkpoint, .. } if *checkpoint == tip => {}
        Saved::CannotTell { reason } => {
            return Err(refusal(
                "ws/cannot-tell",
                format!("its quarantined tree could not be compared with its rescue ({reason}); it stays quarantined"),
                JsonObject::new(),
            ));
        }
        Saved::Unsaved(unsaved) => {
            return Err(run.hold(&format!(
                "it no longer matches its rescue ({} added, {} changed, {} removed: {})",
                unsaved.added,
                unsaved.modified,
                unsaved.removed,
                unsaved
                    .sample
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        other => {
            return Err(run.hold(&format!(
                "its rescue head no longer holds the quarantined checkpoint ({other:?})"
            )));
        }
    }
    // Matches: from here on it is an ordinary reclaim finishing in the trash
    // (history re-checked, proven, stamped, last look, delete). A change in
    // the instant since the comparison is the accepted H108 window.
    let now = now_iso();
    let (updated, ()) = registry.update("ws-reclaim", &record.workspace_id, |r| {
        match r.reclaim.as_mut() {
            Some(i)
                if i.op == info.op
                    && (r.state == STATE_QUARANTINED
                        || (r.state == STATE_RECLAIMING && purge_not_begun(i))) =>
            {
                i.phase = PHASE_PURGING.to_string();
                r.state = STATE_RECLAIMING.to_string();
                r.last_seen_at = now.clone();
                Ok(())
            }
            _ => Err(refusal(
                "ws/busy",
                "the record changed while the purge was checking it",
                JsonObject::new(),
            )),
        }
    })?;
    run.record = updated;
    run.purging = true;
    let mut report = run.in_trash(trash, in_trash, PHASE_PURGING, tip)?;
    report.resumed = true;
    Ok(report)
}

/// May a run of operation `op` put this record back to `ready`? Only while
/// its intent stands as it wrote it: `reclaiming`, phase `intent`, nothing
/// deleted. A second run that resumed the same operation and moved it on
/// must not be undone by the first (H170).
pub(crate) fn may_roll_back(record: &Record, op: &str) -> bool {
    record.state == STATE_RECLAIMING
        && record
            .reclaim
            .as_ref()
            .is_some_and(|i| i.op == op && i.phase == PHASE_INTENT && !i.delete_started)
}

/// Does the record still stand where a run of operation `op` planned from:
/// `reclaiming`, this operation, at `phase`? (H170)
pub(crate) fn still_at(record: &Record, op: &str, phase: &str) -> bool {
    record.state == STATE_RECLAIMING
        && record
            .reclaim
            .as_ref()
            .is_some_and(|i| i.op == op && i.phase == phase)
}

/// `ws/busy` for a record that is no longer where this run left it.
fn changed_under_run(record: &Record, expected_phase: &str, what: &str) -> CheckpointError {
    let phase = record.reclaim.as_ref().map_or("none", |i| i.phase.as_str());
    refusal(
        "ws/busy",
        format!(
            "the reclaim record of {} changed under this run (it says {}, phase {phase}, not \
             reclaiming, phase {expected_phase}): another run acted on it; {what}. Look with \
             `ckpt ws list`",
            record.name, record.state
        ),
        JsonObject::from([(
            "workspace_id",
            JsonValue::from(record.workspace_id.as_str()),
        )]),
    )
}

/// A stale purge that stopped before its delete began: `purging`, or the
/// `deleting` an older binary recorded before its last look, with
/// `delete_started` still false. It is purged again with every check, or
/// moved back; never finished as an ordinary reclaim (H116).
pub fn purge_not_begun(info: &ReclaimInfo) -> bool {
    info.due_at.is_some()
        && !info.delete_started
        && (info.phase == PHASE_PURGING || info.phase == PHASE_DELETING)
}

/// Return a quarantined or held tree to its own path, as a ready workspace.
/// Its ignored output, freed when it was quarantined, does not come back.
pub fn move_back(registry: &Registry, record: Record) -> Result<Record, CheckpointError> {
    let interrupted = record.state == STATE_RECLAIMING
        && record
            .reclaim
            .as_ref()
            .is_some_and(|i| i.due_at.is_some() && (i.phase == PHASE_INTENT || purge_not_begun(i)));
    if record.state != STATE_QUARANTINED && record.state != STATE_HELD && !interrupted {
        return Err(refusal(
            "ws/not-quarantined",
            format!(
                "{} is {}: only a quarantined or held workspace can be moved back",
                record.name, record.state
            ),
            JsonObject::new(),
        ));
    }
    let Some(info) = record.reclaim.clone() else {
        return Err(refusal(
            "ws/reclaim-record-damaged",
            format!("{} names no reclaim operation", record.name),
            JsonObject::new(),
        ));
    };
    // The identity is only used to save; moving back saves nothing.
    let ident = StoreIdentity {
        project_id: String::new(),
        root_id: String::new(),
    };
    let run = Run::new(registry, &ident, &record, &info.op);
    let trash = run.reopen_trash(&record, &info)?;
    let in_trash_now = trash.root.metadata(&trash.op)?.is_some();
    if in_trash_now {
        let in_trash = trash.root.open_child_root(&trash.op)?;
        if info.dir_identity.as_deref() != Some(identity_text(in_trash.identity()).as_str()) {
            return Err(refusal(
                "ws/trash-mismatch",
                format!(
                    "{} is not the directory that was quarantined; it was not moved",
                    trash.path.display()
                ),
                JsonObject::new(),
            ));
        }
        super::refuse_restore_in(registry, &trash.path, |b| {
            refusal(b.code, b.message, JsonObject::new())
        })?;
        drop(in_trash);
        trash
            .parent
            .rename_noreplace(&trash.rel(), &trash.name)
            .map_err(|err| {
                refusal(
                    "ws/move-back-failed",
                    format!(
                        "could not move {} back to {}: {} (is something at that path now?)",
                        trash.path.display(),
                        record.path,
                        err.message
                    ),
                    JsonObject::new(),
                )
            })?;
    } else {
        // A stale reclaim interrupted before its move: the tree must still
        // be at its path, and be the one the reclaim began with.
        let here = PlatformRootedDir::open(Path::new(&record.path)).map_err(|err| {
            refusal(
                "ws/move-back-failed",
                format!(
                    "{} is neither in the trash area nor at {} ({})",
                    record.name, record.path, err.message
                ),
                JsonObject::new(),
            )
        })?;
        if !interrupted
            || info.dir_identity.as_deref() != Some(identity_text(here.identity()).as_str())
        {
            return Err(refusal(
                "ws/move-back-failed",
                format!(
                    "{} is not in the trash area, and {} is not the tree that was quarantined",
                    record.name, record.path
                ),
                JsonObject::new(),
            ));
        }
    }
    if let Some(cleanup) = &info.vcs_cleanup {
        super::cleanup::quarantine_unlock(cleanup, &record.workspace_id, &info.op);
    }
    let now = now_iso();
    let (record, ()) = registry.update("ws-reclaim", &record.workspace_id, |r| {
        if r.reclaim.as_ref().is_some_and(|i| i.op == info.op) {
            r.state = STATE_READY.to_string();
            r.reclaim = None;
            // Taken back: no longer released, or a later run would take it
            // again as soon as it is idle.
            r.released_at = None;
            r.last_seen_at = now.clone();
        }
        Ok(())
    })?;
    Ok(record)
}

/// Files and bytes the manifest of `checkpoint` holds (what `saved_files`
/// and `saved_bytes` count).
pub(crate) fn manifest_totals(store: &Path, checkpoint: &str) -> Option<(u64, u64)> {
    let manifest = load_manifest(&StoreReader::new(store), checkpoint).ok()?;
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    for entry in manifest.entries() {
        files += 1;
        if let ManifestEntry::File { size, .. } = entry {
            bytes = bytes.saturating_add(size.unwrap_or(0));
        }
    }
    Some((files, bytes))
}

/// How the note on a reclaim whose rescue is split over two checkpoints
/// begins (`ws restore` refuses such a rescue rather than restore half).
pub(crate) const SPLIT_RESCUE_NOTE: &str = "files changed after the rescue was verified and";

/// The git facts `ws restore` needs to put version control back: the
/// layout, the branch and commit, the shared repository, and for a
/// standalone clone the URL of `origin` (best effort).
fn git_record_for(vcs: &VcsReclaim, root: &Path) -> Option<crate::registry::GitRecord> {
    let VcsReclaim::Git(git) = vcs else {
        return None;
    };
    let layout = match (git.storage, git.linked) {
        (Storage::InsideTree, _) => "standalone_clone",
        (Storage::Outside, true) => "linked_worktree",
        (Storage::Outside, false) => "external_repository",
    };
    let remote = (git.storage == Storage::InsideTree)
        .then(|| crate::git::run(root, &["config", "--get", "remote.origin.url"]).ok())
        .flatten()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .filter(|url| !url.is_empty());
    Some(crate::registry::GitRecord {
        layout: layout.to_string(),
        branch: git.branch.clone(),
        head: git.head.clone(),
        common_dir: Some(git.common_dir.to_string_lossy().into_owned()),
        remote,
    })
}

fn cleanup_for(vcs: &VcsReclaim, root: &Path) -> Option<VcsCleanup> {
    let VcsReclaim::Git(git) = vcs else {
        return None;
    };
    if git.storage != Storage::Outside || !git.linked {
        return None;
    }
    Some(VcsCleanup {
        kind: "git-worktree".to_string(),
        admin_dir: git.git_dir.to_string_lossy().into_owned(),
        common_dir: git.common_dir.to_string_lossy().into_owned(),
        gitdir_expect: root.join(".git").to_string_lossy().into_owned(),
        state: "pending".to_string(),
        detail: None,
    })
}

#[cfg(test)]
#[path = "engine/tests.rs"]
mod tests;

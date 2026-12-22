//! The workspace registry: which working trees exist, under what identity.
//!
//! One JSON document per workspace under the store's `workspaces/` directory
//! (`.checkpoints/workspaces/<workspace_id>.json`), plus a marker file
//! [`MARKER_FILE`] in the root of each registered tree. The registry answers
//! "what working trees does this store know about"; the marker answers "is
//! the tree standing at this path the one the registry means". A later
//! reclaim deletes only when the record, the marker and the live directory
//! agree (docs/STORE-FORMAT.md §12), so every operation here is built to make
//! disagreement visible rather than to hide it.
//!
//! # Guarantees
//!
//! - Registering never moves or deletes anything, and writes exactly one
//!   file into the tree (the marker) plus, for a git tree, one line in the
//!   repository's local `info/exclude` so git does not offer the marker for
//!   commit.
//! - Every write is atomic and durable (stage beside the destination, fsync,
//!   rename, fsync the directory) through the store's rooted authority, and
//!   every mutation runs under the store lock with a bounded wait, so
//!   concurrent adopters serialize instead of failing.
//! - Reads take no lock and never write. A record that cannot be read is
//!   reported as damaged, never dropped.
//! - Paths are stored canonicalized (symlinks resolved), so the same tree
//!   reached through different links is one workspace.
//!
//! # Record (schema 1)
//!
//! ```text
//! { "schema": 1, "workspace_id": "ws-<16 hex>", "name": "<unique name>",
//!   "path": "<canonical absolute path>", "project_id": "<id>" | null,
//!   "base": { "checkpoint": "<id>" | null, "vcs_rev": "<rev>" | null },
//!   "policy_hash": "<sha256 of the effective .ckptignore>" | null,
//!   "backend": "adopted", "state": "ready",
//!   "created_at": "<iso>", "last_seen_at": "<iso>",
//!   "rescue_head": "<head>"?, "marker_nonce": "<32 hex>",
//!   "reclaim": { ... }? }
//! ```
//!
//! # Lifecycle (`state`)
//!
//! `ready -> reclaiming -> reclaimed`. A `ready` record may carry a
//! `rescue_head` once `ws save` has run. `reclaiming` is the durable
//! statement "a reclaim was started": its `reclaim` object names the
//! operation id, the phase (`intent`: the tree may still be at `path`;
//! `deleting`: it is in the trash area, verified rescued, and being removed),
//! the trash path and the directory identity the tree had, so the next
//! `ws reclaim --yes` finishes the job or reports exactly what it found.
//! `reclaimed` keeps the record (with the rescue head and the bytes freed)
//! so the rescue can be found and restored. See `reclaim` for the protocol.
//!
//! `reclaimed -> restoring -> ready` is the way back (`ws restore`, see
//! [`crate::restore`]): `restoring` is the durable statement "a restore of
//! this rescue was started", its `restore` object names the operation, the
//! target, the checkpoint, the fresh marker nonce the restored tree carries
//! and every staging directory an attempt made. The workspace keeps its id;
//! the fresh nonce makes the restored tree a new incarnation that nothing
//! planned against the old one can mistake for it.
//!
//! # Marker (schema 1)
//!
//! ```text
//! { "schema": 1, "workspace_id": "...", "marker_nonce": "...", "store": "<store dir>" }
//! ```

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{
    canonical_bytes, parse_json_bytes, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, PlatformRootedDir, PublishOptions};
use checkpoint_store::seam::crash_point;
use checkpoint_store::{iso_ms_utc, random_bytes_from, with_lock_waiting, GetrandomSource};

mod adopt;
#[cfg(windows)]
mod adopt_windows;
#[cfg(windows)]
pub(crate) use adopt_windows::{a_place_for_a_restore, resolved};
pub(crate) mod expiry;
mod forget;
mod git_exclude;
mod live;
mod ops;
#[cfg(target_os = "macos")]
pub(crate) use git_exclude::append_marker_at;
pub(crate) use git_exclude::exclude_marker_from_git;
pub use git_exclude::{exclude_store, git_ignores, StoreExclusion};
pub use live::liveness;
mod own;
pub(crate) mod owner;
mod reclaim_lock;
mod records;
mod release;
mod session;
mod state;
mod streams;
pub(crate) mod worktree;

pub use expiry::Expiring;
pub use forget::{split_rescue, KeptHead, SplitRescue};
pub use owner::Owner;
pub use session::{Session, SessionEnd};
pub use state::RecordState;
pub use streams::{StreamRecord, StreamsFound};
pub use worktree::{is_linked, WorktreeInfo};

use records::*;

/// Registry directory inside the store.
pub const REGISTRY_DIR: &str = "workspaces";
/// The in-tree marker file.
pub const MARKER_FILE: &str = checkpoint_format::layout::WORKSPACE_MARKER;
pub const REGISTRY_SCHEMA: i64 = 1;
/// The schema a `restoring` record is written with. A binary that predates
/// `ws restore` reads only schema 1, so it lists such a record as damaged and
/// refuses to act on or rewrite it (it would otherwise drop the `restore`
/// object and strand the restore, H141). Every other state is written as
/// schema 1, readable by every binary.
pub const RESTORING_SCHEMA: i64 = 2;
/// The schema a record is written with while it names a Windows `ws run`
/// session (`session.boot` set). A binary that predates Windows sessions
/// reads only schemas 1 and 2: it would take the session's `job:` name for a
/// systemd scope that does not exist (ended) on Linux, or drop its boot when
/// rewriting the record on Windows. It lists such a record as damaged
/// instead and never acts on it. The record is written as schema 1 again
/// once the session is cleared.
pub const JOB_SESSION_SCHEMA: i64 = 3;
/// The backend recorded for a tree that was registered rather than created.
pub const BACKEND_ADOPTED: &str = "adopted";
// Every `STATE_*` constant below needs a `RecordState` variant
// (`registry/state.rs`): a state without one parses to `None` and `ws list`
// shows the live path's health word for it instead of the state.
pub const STATE_READY: &str = "ready";
pub const STATE_RECLAIMING: &str = "reclaiming";
pub const STATE_RECLAIMED: &str = "reclaimed";
/// Terminal linked preservation: archives remain pinned, physical remnants
/// are retained, and this identity cannot be reactivated by ordinary adoption.
pub const STATE_PRESERVED: &str = "preserved";
/// A stale reclaim (`ws reclaim --stale`) moved the tree into the trash area,
/// rescued and verified, and freed its disposable output; it waits there until
/// `reclaim.due_at`, when a purge compares it with the rescue again before
/// deleting it (docs/HAZARDS.md, Agent-box reclaim). A state of its own, not
/// `reclaiming`: a binary that predates it plans a fresh reclaim of a path
/// that is gone, and refuses, instead of resuming the delete early.
pub const STATE_QUARANTINED: &str = "quarantined";
/// A quarantined tree that did not match its rescue when the purge looked,
/// or that something was using: it stays in the trash area and nothing
/// deletes it. `reclaim.note` says why; `ws reclaim <ws> --move-back` returns
/// it to its path.
pub const STATE_HELD: &str = "held";
/// A reclaim whose tree is gone and whose rescue could not be verified: the
/// record says so instead of `reclaimed`, and `ws reclaim` will not retry it.
pub const STATE_DAMAGED: &str = "damaged";
/// A restore (`ws restore`) of a reclaimed workspace was started and has not
/// finished: the record's `restore` object says where it stands. Nothing but
/// `ws restore` acts on it.
pub const STATE_RESTORING: &str = "restoring";
/// `ws new` began making this workspace and has not finished: its
/// `create` object says how far it got. Written with [`RESTORING_SCHEMA`], so
/// a binary that predates `ws new` lists it as damaged and never acts on it.
/// Nothing but `ws new --continue` / `--abandon` acts on it.
pub const STATE_CREATING: &str = "creating";
/// The backend recorded for a tree `ws new` made.
pub const BACKEND_CREATED: &str = "created";
/// The backend recorded for a workspace `ws new --recycle` made out of a
/// released tree, in place.
pub const BACKEND_RECYCLED: &str = "recycled";
/// `ws new --recycle` is turning this released workspace's tree into another
/// workspace, in place: its `recycle` object says how far it got. Written
/// with [`RESTORING_SCHEMA`], so a binary that predates recycling lists it
/// as damaged and never acts on it. Nothing but `ws new <new> --continue` /
/// `--abandon` acts on it (see [`crate::recycle`]).
pub const STATE_RECYCLING: &str = "recycling";
/// History, like [`STATE_RECLAIMED`]: the tree now belongs to the workspace
/// `recycle.into_id` names; this record keeps the verified rescue of what the
/// tree held (`reclaim.rescue_checkpoints`), so `ws restore <ws> --to <dir>`
/// brings it back elsewhere. Schema 2.
pub const STATE_RECYCLED: &str = "recycled";
/// `recycle.phase`: the rescue is proven and recorded; the tree is untouched.
pub const RECYCLE_INTENT: &str = "intent";
/// Recorded before the first removal: files the rescue holds are being
/// removed from the tree.
pub const RECYCLE_CLEARING: &str = "clearing";
/// Recorded once every removal is durable: the staged files are being moved
/// into the tree.
pub const RECYCLE_PLACING: &str = "placing";
/// Every file is in place and durable: git (branch, HEAD, index), the marker
/// and the records are left.
pub const RECYCLE_ATTACHING: &str = "attaching";
/// Finished: this record is `recycled`.
pub const RECYCLE_DONE: &str = "done";
/// Let go of before the tree changed (the record went back to `ready`), or,
/// after it changed, with the tree left standing unregistered.
pub const RECYCLE_ABANDONED: &str = "abandoned";

/// The admin directory of a READY workspace's worktree registration that
/// still carries the `ckpt <nonce>` lock of the run that made it (stopped
/// between its ready record and its unlock). Reads only: the verbs that
/// write (`ws run`, `ws release` outside macOS, `ws reclaim`, `ws new --recycle`)
/// remove it before they act; read-only views can report it (review round 9).
pub fn leftover_lock(record: &Record) -> Option<PathBuf> {
    crate::restore::git::own_ready_lock(record)
}

/// History, like [`STATE_RECLAIMED`]: Git no longer has the worktree
/// (`git worktree remove`, by whatever program). What was saved of it stays on
/// its head, and `worktree` says how it was found out. Schema 1: an older
/// ckpt acts on no state that it does not know.
pub const STATE_REMOVED: &str = "removed";

/// A record that is history: its tree was reclaimed, removed by Git, or
/// handed to another workspace by a recycle. It claims no path and holds no name.
pub fn is_history(state: &str) -> bool {
    [STATE_RECLAIMED, STATE_RECYCLED, STATE_REMOVED].contains(&state)
}
/// `create.phase` while the tree is not yet in place.
pub const CREATE_INTENT: &str = "intent";
/// `create.phase` / `restore.phase` of the atomic registration (H148,
/// H155): the branch is being made (`git update-ref`, create-only).
pub const PHASE_BRANCHING: &str = "branching";
/// The private admin directory is about to be published (its final
/// manifest and id are recorded).
pub const PHASE_REGISTERING: &str = "registering";
/// The sentinel is written and the tree is being renamed to the target:
/// from here it may have been public (R3.1).
pub const PHASE_PLACING: &str = "placing";
/// The tree is at the target; the sentinel and staging go next.
pub const PHASE_PLACED: &str = "placed";
/// `create.phase` once the record is ready.
pub const CREATE_DONE: &str = "done";

/// Phases of a restore, in `restore.phase`.
pub const RESTORE_INTENT: &str = "intent";
/// The tree is staged, verified and marked; its identity is recorded.
pub const RESTORE_STAGED: &str = "staged";
/// The tree is at the target; version control and the record are left.
pub const RESTORE_PLACED: &str = "placed";
/// `git worktree add` is about to run or ran (`restore.git_temp` names its
/// scratch directory); see `crate::restore`.
pub const RESTORE_ATTACHING: &str = "attaching";
/// Finished: the record is `ready` and keeps this as the last restore.
pub const RESTORE_DONE: &str = "done";
/// Stopped before anything was placed; the record went back to `reclaimed`.
pub const RESTORE_ABANDONED: &str = "abandoned";

/// How many times [`Registry::list`] reads the registry directory, at most,
/// waiting for two reads that agree.
const LIST_READS: usize = 8;

pub(crate) const RECORD_BUDGET: ByteBudget = ByteBudget {
    role: "workspace-record",
    bytes: 256 * 1024,
};
const MARKER_BUDGET: ByteBudget = ByteBudget {
    role: "workspace-marker",
    bytes: 16 * 1024,
};
const MAX_NAME_BYTES: usize = 128;

/// One registered workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub workspace_id: String,
    pub name: String,
    /// Canonical absolute path, as UTF-8.
    pub path: String,
    pub project_id: Option<String>,
    pub base_checkpoint: Option<String>,
    pub base_vcs_rev: Option<String>,
    pub policy_hash: Option<String>,
    pub backend: String,
    pub state: String,
    pub created_at: String,
    pub last_seen_at: String,
    pub rescue_head: Option<String>,
    /// When the agent or person that owns the tree said it is done with it
    /// (`ws release`): the strongest activity evidence `ws reclaim --stale`
    /// has (docs/HAZARDS.md, Agent-box reclaim). `None` until then, and
    /// after `ws release --undo`. A binary that predates the field drops it
    /// when it rewrites the record, which reads as "not released".
    pub released_at: Option<String>,
    /// The `ws run` session using the tree (docs/HAZARDS.md, Agent
    /// sessions): its systemd user scope and when it began. `None` when no
    /// session was started, or the last one was seen to end.
    pub session: Option<Session>,
    pub marker_nonce: String,
    /// Present from the moment a reclaim starts.
    pub reclaim: Option<ReclaimInfo>,
    /// Present from the moment a restore starts; kept (`phase: done`) on the
    /// ready record as the last restore. A binary that predates it drops it
    /// when it rewrites the record.
    pub restore: Option<RestoreInfo>,
    /// Present from the moment `ws new` starts; kept (`phase: done`) on the
    /// ready record it ends with.
    pub create: Option<CreateInfo>,
    /// Present from the moment a recycle of this workspace's tree starts
    /// (`recycling`), kept on the `recycled` record (`phase: done`).
    pub recycle: Option<RecycleInfo>,
    /// On a workspace `ws new --recycle` made: the released workspace whose
    /// tree it took over.
    pub recycled_from: Option<RecycledFrom>,
    /// Which of Git's worktrees it is, once that was written down.
    pub worktree: Option<WorktreeInfo>,
    /// The real path of the store this record was last written in: a record
    /// that names another one, which is there and has it, is a copy
    /// ([`Registry::owner`]). `None` in a record of ckpt 0.1.0, and after that
    /// ckpt rewrote it: the marker in the tree names the store too.
    pub store: Option<String>,
}

/// Which workspace a recycled one took its tree from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycledFrom {
    pub workspace_id: String,
    pub name: String,
    /// The recycle operation (the same `op` on both records).
    pub op: String,
}

/// What a recycle is doing (or did) to this workspace's tree, durable in
/// the OLD workspace's record (see [`crate::recycle`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycleInfo {
    pub op: String,
    /// [`RECYCLE_INTENT`] ... [`RECYCLE_DONE`], or [`RECYCLE_ABANDONED`].
    pub phase: String,
    /// The workspace the tree becomes.
    pub into_id: String,
    pub into_name: String,
    /// The revision as given, the commit, and the checkpoint holding its tree.
    pub rev: String,
    pub commit: String,
    pub checkpoint: String,
    pub branch: Option<String>,
    pub new_branch: bool,
    pub common_dir: String,
    /// The private container beside the tree the new files are staged in
    /// (named BEFORE it is made).
    pub staging: String,
    /// The nonce the tree's marker carries once it is the new workspace's.
    pub marker_nonce: String,
    /// The verified rescue, oldest first: one checkpoint, unless files
    /// changed after the proof and a `--continue` saved them (then the later
    /// ones hold what was left in the tree when each was taken).
    pub rescue_checkpoints: Vec<String>,
    /// Files and bytes the first rescue checkpoint holds.
    pub saved_files: u64,
    pub saved_bytes: u64,
    /// sha256 of the ignore patterns the rescue was made under.
    pub ignore_digest: String,
    /// The tree's git layout, branch and commit before the recycle.
    pub git: Option<GitRecord>,
    /// `device:inode[:birth ns]` of the tree's root and of its parent.
    pub dir_identity: String,
    pub parent_identity: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// What the recycle did to the tree: entries removed, written, kept.
    pub removed: u64,
    pub written: u64,
    pub kept: u64,
    pub note: Option<String>,
    /// The umask the checkout's modes were judged under (a resumed run in
    /// another shell uses the same).
    pub umask: Option<u32>,
    /// How far switching git got, each written BEFORE its step:
    /// `branch-made` (the new branch is this operation's to make or to find
    /// at the commit), `head-moved` (HEAD may now be the new commit's).
    pub git_step: Option<String>,
    /// The recycle was asked not to sync the tree's bytes (`--no-sync`): a
    /// resume may then find a file it placed torn by a power loss.
    pub no_sync: bool,
    /// Files the tree had as the commit has them, staged all the same for
    /// another name they had (W59): ckpt's in the staging folder, and placed.
    pub rewritten: Vec<String>,
}

/// What `ws new` is doing (or did), durable in the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateInfo {
    pub op: String,
    /// [`CREATE_INTENT`] or [`CREATE_DONE`].
    pub phase: String,
    /// `fast` (materialized from the store) or `git` (`git worktree add`).
    pub method: String,
    /// The revision as given, and the commit it resolved to.
    pub rev: String,
    pub commit: String,
    /// The branch the worktree is on (`None`: detached), and whether this
    /// operation creates it.
    pub branch: Option<String>,
    pub new_branch: bool,
    /// The repository's common directory.
    pub common_dir: String,
    /// The checkpoint the files come from (`fast`).
    pub checkpoint: Option<String>,
    /// The staging container (named BEFORE it is made) and the scratch
    /// directory the worktree is registered in before its `.git` moves.
    pub staging: Option<String>,
    pub git_temp: Option<String>,
    /// The nonce the new tree's marker carries.
    pub marker_nonce: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// The registration this operation is publishing.
    pub register: Option<RegisterInfo>,
    /// Whether the tree is synced with one filesystem barrier before
    /// anything is published from it (`ws new --sync`). `Some(false)`: it
    /// never is (the default since 2026-11-28: a new tree holds nothing git
    /// does not). `None`: a record from before this field, or a recycle's
    /// (whose own `no_sync` says how it placed its files): not second-guessed.
    pub tree_synced: Option<bool>,
    /// The boot ([`current_boot_id`]) the staged tree was last written in. With
    /// `tree_synced: Some(false)`, a different boot now means a power loss
    /// may have torn the tree ([`CreateInfo::tree_possibly_torn`]).
    pub boot_id: Option<String>,
    /// When `ckpt ws verify` found every file git calls unmodified to hold
    /// git's bytes and made them durable, so a power loss since `ws new` can
    /// no longer have torn one unseen ([`Record::torn_risk`]). `None` until
    /// then. A binary that predates the field drops it when it rewrites the
    /// record, which only brings the flag back.
    pub tree_verified_at: Option<String>,
    /// The store that began the operation, by its real path: a copy of the
    /// project has the record, but not the run. `None`: a record from before
    /// this field, or one that a ckpt without it wrote again.
    pub store: Option<String>,
}

/// Why `ws list` and `ws status` flag a ready workspace as possibly torn
/// (HAZARDS H168 (c)): `ws new` did not sync its tree, nothing verified it
/// since, and a power loss may have come in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TornRisk {
    /// The machine has restarted since the tree was written.
    Restarted,
    /// Whether it restarted cannot be told: this platform has no boot id,
    /// or the record holds none.
    RestartUnknown,
}

impl TornRisk {
    /// The word `--json` documents carry.
    pub fn word(self) -> &'static str {
        match self {
            TornRisk::Restarted => "restarted",
            TornRisk::RestartUnknown => "restart_unknown",
        }
    }

    /// One line for the text views; `selector` names the workspace in `store`.
    pub fn line(self, store: &Path, selector: &str) -> String {
        let why = match self {
            TornRisk::Restarted if cfg!(windows) => {
                "the machine has restarted since (or its clock was set)"
            }
            TornRisk::Restarted => "the machine has restarted since",
            TornRisk::RestartUnknown => "whether the machine restarted since cannot be told here",
        };
        format!(
            "POSSIBLY TORN: `ws new` did not sync this tree and {why}; a file torn by a power loss can look unmodified to git. {} checks every file",
            crate::reclaim::verify_command(store, selector)
        )
    }
}

impl Record {
    /// Whether this ready workspace may hold a file torn by a power loss
    /// that git calls unmodified (HAZARDS H168 (c)): `ws new` wrote its tree
    /// without a sync, `ckpt ws verify` has not checked it since, and the
    /// boot it was written in is not this one (or either cannot be read).
    /// The same boot means no power loss came in between; `None` then.
    pub fn torn_risk(&self) -> Option<TornRisk> {
        if self.state != STATE_READY {
            return None;
        }
        let create = self.create.as_ref()?;
        if create.tree_synced != Some(false) || create.tree_verified_at.is_some() {
            return None;
        }
        match (&create.boot_id, current_boot_id()) {
            (Some(then), Some(now)) if *then == now => None,
            (Some(_), Some(_)) => Some(TornRisk::Restarted),
            _ => Some(TornRisk::RestartUnknown),
        }
    }
}

impl CreateInfo {
    /// The tree this operation wrote was never synced and the machine has
    /// restarted since it was written (or either boot cannot be read): a
    /// power loss in between may have left files of it empty or torn while
    /// their names, and the stat data the index holds, survived. Nothing may
    /// take such a tree for the commit's checkout: `ws new --continue` builds
    /// a staged one again while it was never public (HAZARDS H168).
    pub fn tree_possibly_torn(&self) -> bool {
        if self.tree_synced != Some(false) {
            return false;
        }
        match (&self.boot_id, current_boot_id()) {
            (Some(then), Some(now)) => *then != now,
            _ => true,
        }
    }
}

/// This boot's id (Linux `/proc/sys/kernel/random/boot_id`; on Windows the
/// moment the kernel says it started, which a clock that is set moves too, so
/// that counts as another boot: the safe side), or `None`.
/// In `test-seams` builds with crash seams armed (`CHECKPOINT_ALLOW_CRASH_POINTS=1`),
/// `CHECKPOINT_TEST_BOOT_ID` stands in for it, so a test can show a run
/// what a restart looks like.
pub fn current_boot_id() -> Option<String> {
    if let Some(fake) = checkpoint_format::seam::test_boot_id() {
        return Some(fake);
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    }
    #[cfg(windows)]
    {
        checkpoint_fs::windows_boot_time().map(|ticks| format!("windows-{ticks}"))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

/// The atomic registration an operation is making (H155): where its private
/// admin directory is, the worktree id it publishes under, and, recorded
/// immediately before the publishing rename, that directory's final
/// manifest (each file's name and SHA-256: R3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterInfo {
    pub private: String,
    pub wid: String,
    pub manifest: Vec<(String, String)>,
}

/// What a restore has done and is about to do, durable in the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreInfo {
    /// The operation id.
    pub op: String,
    /// [`RESTORE_INTENT`] ... [`RESTORE_DONE`], or [`RESTORE_ABANDONED`].
    pub phase: String,
    /// Where the tree goes (canonical parent joined with the name).
    pub target: String,
    /// The name the workspace will carry.
    pub name: String,
    /// The checkpoint the files come from (the last of `checkpoints`).
    pub checkpoint: String,
    /// Every checkpoint combined, oldest first (a split rescue: the later
    /// one wins where both hold a path).
    pub checkpoints: Vec<String>,
    /// The reclaim this restore undid, kept on the ready record.
    pub from_reclaim: Option<ReclaimInfo>,
    /// The nonce of the marker written into the restored tree; the record
    /// takes it when the restore finishes.
    pub marker_nonce: String,
    /// Every staging directory an attempt of this operation created (written
    /// BEFORE the directory is made), so one a crash left is always named.
    pub staging: Vec<String>,
    /// Those of earlier operations, and of attempts of this one that went
    /// another way, that were still there: named to the owner, and never taken
    /// for this operation's (H195). An older ckpt does not know the field.
    pub staging_left: Vec<String>,
    /// `device:inode[:birth ns]` of the staged tree's root, recorded before
    /// it is renamed into place: how a later run knows the tree at the
    /// target is the one this operation placed.
    pub tree_identity: Option<String>,
    /// The scratch directory `git worktree add` registers into before the
    /// worktree's `.git` is moved into the restored tree.
    pub git_temp: Option<String>,
    /// The reclaim this restore undoes.
    pub reclaim_op: Option<String>,
    pub started_at: String,
    pub restored_at: Option<String>,
    /// How version control came back (`attached`, `files_only`, ...).
    pub git: Option<String>,
    pub note: Option<String>,
    /// The registration this restore is publishing (a linked worktree).
    pub register: Option<RegisterInfo>,
}

/// Version-control facts a reclaim records so a restore can put git back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRecord {
    /// `linked_worktree`, `standalone_clone` or `external_repository`.
    pub layout: String,
    pub branch: Option<String>,
    /// The commit HEAD named.
    pub head: Option<String>,
    /// The shared repository's git directory.
    pub common_dir: Option<String>,
    /// Standalone clone: the URL of `origin`, when there is one.
    pub remote: Option<String>,
}

/// What a reclaim has done and is about to do, durable in the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReclaimInfo {
    /// The operation id (also the name of the tree in the trash area).
    pub op: String,
    /// [`PHASE_INTENT`], [`PHASE_DELETING`] or [`PHASE_DONE`].
    pub phase: String,
    /// Where the tree is moved to, and stays until it is deleted.
    pub trash_path: String,
    /// `device:inode` of the tree's root directory, witnessed through the
    /// open handle before anything moved.
    pub dir_identity: Option<String>,
    /// sha256 of the ignore patterns the rescue was made under, so a delete
    /// that resumes can check the rescue's own record of its policy against
    /// what this record says (`None` in records written before it existed).
    pub ignore_digest: Option<String>,
    /// Set immediately before the first unlink, after the last look at the
    /// history: once true, files are gone from the tree and a resume must not
    /// read their absence as edits.
    pub delete_started: bool,
    /// Set immediately before a quarantine frees the ignored output: from
    /// then on, output detected by its fingerprints is gone or going.
    pub freeing_started: bool,
    /// The history snapshot (refs, stash, HEAD) taken at the last look, and
    /// renewed whenever the gate in front of `.git` stops on a change: what a
    /// resume compares the repository against before `.git` may go.
    pub history_snapshot: Option<String>,
    /// Set just before the root `.git` starts to be removed, after the gate
    /// passed. A `.git` left half-removed by a crash is then a remnant that
    /// finishing may remove, instead of an unreadable repository to refuse.
    pub gate_passed: bool,
    /// The checkpoint the verified rescue ended at.
    pub rescue_checkpoint: Option<String>,
    pub started_at: String,
    pub reclaimed_at: Option<String>,
    pub keep_branch: bool,
    /// What the rescue holds: every non-ignored file.
    pub saved_files: u64,
    pub saved_bytes: u64,
    /// What `.ckptignore` named, freed without rescue.
    pub ignored_files: u64,
    pub ignored_bytes: u64,
    /// Bytes the deletion freed (set when done; after a crash-resume it is
    /// the figure measured just before the deletion began).
    pub bytes_freed: Option<u64>,
    pub vcs_cleanup: Option<VcsCleanup>,
    pub note: Option<String>,
    /// The named data streams the user was told go with the tree, and how
    /// many were deleted (Windows; `None` elsewhere).
    pub streams: Option<StreamRecord>,
    /// Set for a stale reclaim, BEFORE the tree moves: when its quarantine
    /// ends. A run that resumes this reclaim finishes the quarantine and
    /// never deletes before this time (`None` for an ordinary reclaim).
    pub due_at: Option<String>,
    /// The tree's git layout, branch and commit when the reclaim began, for
    /// `ws restore` (`None` for a tree without git, and in records written
    /// before it existed).
    pub git: Option<GitRecord>,
    /// Every checkpoint the rescue is made of, oldest first: one, unless a
    /// delete under way had to save what changed (then the later ones hold
    /// only what was left in the tree, and only all of them together are
    /// the tree). Never shortened once a delete has begun. Empty in records
    /// written before it existed (then `rescue_checkpoint` alone).
    pub rescue_checkpoints: Vec<String>,
    /// `device:inode[:birth ns]` of the tree's parent directory when the
    /// reclaim began: a restore to the recorded path refuses a parent that is
    /// now another directory (a symlink put in its place).
    pub parent_identity: Option<String>,
    /// The id of the live workspace the tree lay inside when it was
    /// reclaimed (`ws adopt` allows nesting): a restore may put it back
    /// inside that same workspace, at its own path, and nowhere else inside
    /// one.
    pub inside_workspace: Option<String>,
}

/// Reclaim began; the tree may still stand at the record's path.
pub const PHASE_INTENT: &str = "intent";
/// The tree is in the trash area, verified rescued, and being removed.
pub const PHASE_DELETING: &str = "deleting";
pub const PHASE_DONE: &str = "done";

/// The version-control bookkeeping a reclaim removes after the tree: today
/// the registration of a linked git worktree in its shared repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VcsCleanup {
    /// `git-worktree`.
    pub kind: String,
    /// The worktree's administrative directory inside the shared repository.
    pub admin_dir: String,
    /// The shared repository's git directory.
    pub common_dir: String,
    /// What `<admin_dir>/gitdir` must say for the entry to be ours: the
    /// path of the tree's `.git` file at its original place.
    pub gitdir_expect: String,
    /// `pending`, `done` or `skipped`.
    pub state: String,
    pub detail: Option<String>,
}

/// A registry file that could not be read as a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Damaged {
    pub file: String,
    pub reason: String,
}

/// Everything the registry holds, with what could not be read named.
#[derive(Debug, Clone, Default)]
pub struct Listing {
    /// Oldest first (creation time, then id).
    pub records: Vec<Record>,
    pub damaged: Vec<Damaged>,
}

/// What is at the registered path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathState {
    Ok,
    Missing,
    NotDirectory,
    Unreadable(String),
}

/// Whether the in-tree marker agrees with the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerState {
    Ok,
    /// There is none, but the id in Git's folder of the worktree is the
    /// record's: `ckpt protect` writes nothing into a worktree.
    ById,
    Missing,
    /// A marker is there but names another workspace or another nonce.
    Mismatch,
    Unreadable(String),
    /// The path itself is not usable, so the marker was not looked for.
    NotChecked,
}

/// The cheap liveness check `ws list` makes: two stats and one small read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Liveness {
    pub path: PathState,
    pub marker: MarkerState,
}

impl Liveness {
    pub fn is_ok(&self) -> bool {
        self.path == PathState::Ok && matches!(self.marker, MarkerState::Ok | MarkerState::ById)
    }
}

/// The marker as read from a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub workspace_id: String,
    pub marker_nonce: String,
}

impl Marker {
    fn of(record: &Record) -> Marker {
        Marker {
            workspace_id: record.workspace_id.clone(),
            marker_nonce: record.marker_nonce.clone(),
        }
    }

    fn to_bytes(&self, store: &Path) -> Result<Vec<u8>, CheckpointError> {
        let mut bytes = canonical_bytes(&JsonValue::Object(JsonObject::from([
            ("schema", JsonValue::Int(REGISTRY_SCHEMA)),
            ("workspace_id", JsonValue::from(self.workspace_id.as_str())),
            ("marker_nonce", JsonValue::from(self.marker_nonce.as_str())),
            ("store", JsonValue::from(store.to_string_lossy().as_ref())),
        ])))?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    pub(crate) fn parse(bytes: &[u8]) -> Option<Marker> {
        let value = parse_json_bytes(bytes).ok()?;
        let o = value.as_object()?;
        Some(Marker {
            workspace_id: o.get("workspace_id")?.as_str()?.to_owned(),
            marker_nonce: o.get("marker_nonce")?.as_str()?.to_owned(),
        })
    }

    /// The bytes ckpt writes for this marker, with the store that `found` names:
    /// the store of a project that was moved since is not at that path now.
    pub(crate) fn rewritten(&self, found: &[u8]) -> Option<Vec<u8>> {
        let value = parse_json_bytes(found).ok()?;
        let store = value.as_object()?.get("store")?.as_str()?.to_owned();
        (Marker::parse(found).as_ref() == Some(self))
            .then(|| self.to_bytes(Path::new(&store)).ok())
            .flatten()
    }
}

/// What `adopt` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptKind {
    /// A new record and marker.
    Registered,
    /// The tree was already registered and its marker agreed: nothing written.
    AlreadyRegistered,
    /// Registered, but the marker was missing or stale: rewritten from the record.
    MarkerRepaired,
    /// The marker named a workspace whose old path is gone: the record now
    /// points here.
    Moved { from: String },
    /// The marker named a workspace that still exists elsewhere (a copied
    /// tree): this tree got a new identity.
    Copied { of: String },
    /// [`Registry::claim`].
    Claimed,
}

#[derive(Debug, Clone)]
pub struct AdoptOutcome {
    pub record: Record,
    pub kind: AdoptKind,
    /// `Some(true)`: the marker is excluded from git via the repository's
    /// local exclude file. `Some(false)`: the exclusion could not be confirmed.
    /// `None`: not a git tree.
    pub git_excluded: Option<bool>,
    /// `None` where there are none to look for (every platform but Windows).
    pub named_streams: Option<StreamsFound>,
    /// The accounts that may change what is in the folder, besides this user,
    /// the administrators and the system. `None` where it is not looked at
    /// (every platform but Windows).
    pub changeable_by: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy)]
pub struct AdoptRequest<'a> {
    pub tree: &'a Path,
    /// An explicit name; refused when taken. Without one the directory's
    /// name is used, numbered when taken.
    pub name: Option<&'a str>,
    pub project_id: Option<&'a str>,
}

/// The registry of one store.
#[derive(Debug, Clone)]
pub struct Registry {
    store: PathBuf,
    /// How a reclaim reads the store's restore record: through the restore
    /// guard the caller holds (`Registry::with_restore_record`), or, given
    /// none, looked up from the store root without following anything.
    pub(crate) restore_record: Option<crate::reclaim::RestoreRecordReader>,
    /// See [`Registry::leaving_trees_alone`].
    leaves_trees_alone: bool,
}

fn detail(pairs: impl IntoIterator<Item = (&'static str, JsonValue)>) -> JsonObject {
    let mut o = JsonObject::new();
    for (k, v) in pairs {
        o.set(k, v);
    }
    o
}

pub(crate) fn now_iso() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    iso_ms_utc(ms)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn is_record_file(name: &str) -> Option<&str> {
    name.strip_suffix(".json").filter(|id| is_workspace_id(id))
}

pub(crate) fn is_workspace_id(name: &str) -> bool {
    name.strip_prefix("ws-")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Canonical absolute path of an existing tree (symlinks resolved).
pub fn canonical_tree(path: &Path) -> Result<PathBuf, CheckpointError> {
    let canonical = checkpoint_fs::ntfs::real_path(path).map_err(|err| {
        refusal(
            if err.kind() == std::io::ErrorKind::NotFound {
                "ws/no-such-path"
            } else {
                "ws/path-unreadable"
            },
            format!("cannot resolve {}: {err}", path.display()),
            detail([("path", JsonValue::from(path.display().to_string()))]),
        )
    })?;
    Ok(canonical)
}

/// Would the command line take `name` for a flag, wherever it is given? (A
/// flag is `-m`, or begins with `--`.) No command could name the workspace.
fn reads_as_a_flag(name: &str) -> bool {
    name == "-m" || name.starts_with("--")
}

/// `.`, `..` and what has a separator is a path wherever a workspace is given,
/// and never a name.
fn reads_as_a_path(name: &str) -> bool {
    name == "." || name == ".." || name.contains(['/', '\\'])
}

pub(crate) fn validate_name(name: &str) -> Result<(), CheckpointError> {
    let bad = name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || reads_as_a_path(name)
        || name.chars().any(char::is_control);
    if bad {
        return Err(refusal(
            "ws/bad-name",
            "a workspace name is 1-128 characters with no slashes or control characters, and not \
             `.` or `..`",
            detail([("name", JsonValue::from(name))]),
        ));
    }
    if cfg!(windows) && name.contains('"') {
        return Err(refusal(
            "ws/bad-name",
            format!(
                "Windows PowerShell 5.1 passes no double quote on to a program, so no command \
                 could name the workspace {name}; choose a name without one"
            ),
            detail([("name", JsonValue::from(name))]),
        ));
    }
    if reads_as_a_flag(name) {
        return Err(refusal(
            "ws/bad-name",
            format!(
                "`{name}` reads as a flag, so no command could name the workspace; choose one that \
                 is not `-m` and does not begin with `--`"
            ),
            detail([("name", JsonValue::from(name))]),
        ));
    }
    Ok(())
}

fn derived_name(tree: &Path) -> String {
    let base = tree
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let is_bad = |c: char| c.is_control() || c == '/' || c == '\\';
    let mut cleaned = base.replace(is_bad, "_");
    while cleaned.len() > MAX_NAME_BYTES - 8 {
        cleaned.pop();
    }
    let name = if reads_as_a_flag(&cleaned) {
        cleaned.trim_start_matches('-')
    } else {
        &cleaned
    };
    if ["", "-"].contains(&name) || reads_as_a_path(name) {
        "workspace".to_string()
    } else {
        name.to_string()
    }
}

enum MarkerRead {
    Absent,
    Valid(Marker),
    /// Present but not a marker we can read (replaced on adopt).
    Foreign,
}

/// The marker as read through an open tree handle: `Some` only for a valid
/// marker, `None` when it is absent or not one of ours.
pub(crate) fn read_marker_at(tree: &PlatformRootedDir) -> Result<Option<Marker>, CheckpointError> {
    Ok(match read_marker(tree)? {
        MarkerRead::Valid(marker) => Some(marker),
        MarkerRead::Absent | MarkerRead::Foreign => None,
    })
}

/// A marker that is a link, a directory or too large is an error, never
/// followed and never overwritten.
fn read_marker(tree: &PlatformRootedDir) -> Result<MarkerRead, CheckpointError> {
    Ok(match tree.read_file_bounded(MARKER_FILE, MARKER_BUDGET)? {
        None => MarkerRead::Absent,
        Some(bytes) => Marker::parse(&bytes).map_or(MarkerRead::Foreign, MarkerRead::Valid),
    })
}

#[cfg(test)]
#[path = "registry/tests.rs"]
mod tests;

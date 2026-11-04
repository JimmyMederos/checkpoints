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

use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{
    canonical_bytes, parse_json_bytes, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, PlatformRootedDir, PublishOptions};
use checkpoint_store::{iso_ms_utc, random_bytes_from, with_lock_waiting, GetrandomSource};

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
/// The backend recorded for a tree that was registered rather than created.
pub const BACKEND_ADOPTED: &str = "adopted";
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

/// A record that is history: its tree was reclaimed, or handed to another
/// workspace by a recycle. It claims no path and holds no name.
pub fn is_history(state: &str) -> bool {
    state == STATE_RECLAIMED || state == STATE_RECYCLED
}
/// `create.phase` while the tree is not yet in place.
pub const CREATE_INTENT: &str = "intent";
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

const RECORD_BUDGET: ByteBudget = ByteBudget {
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
}

impl RecycleInfo {
    /// The checkpoint the rescue ended at.
    pub fn rescue_tip(&self) -> Option<&str> {
        self.rescue_checkpoints.last().map(String::as_str)
    }

    pub fn add_note(&mut self, note: &str) {
        self.note = Some(match self.note.take() {
            Some(old) if old.contains(note) => old,
            Some(old) => format!("{old}; then: {note}"),
            None => note.to_string(),
        });
    }

    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("op", JsonValue::from(self.op.as_str()));
        o.set("phase", JsonValue::from(self.phase.as_str()));
        o.set("into_id", JsonValue::from(self.into_id.as_str()));
        o.set("into_name", JsonValue::from(self.into_name.as_str()));
        o.set("rev", JsonValue::from(self.rev.as_str()));
        o.set("commit", JsonValue::from(self.commit.as_str()));
        o.set("checkpoint", JsonValue::from(self.checkpoint.as_str()));
        o.set("branch", opt(&self.branch));
        o.set("new_branch", JsonValue::Bool(self.new_branch));
        o.set("common_dir", JsonValue::from(self.common_dir.as_str()));
        o.set("staging", JsonValue::from(self.staging.as_str()));
        o.set("marker_nonce", JsonValue::from(self.marker_nonce.as_str()));
        o.set("rescue_checkpoints", strings_json(&self.rescue_checkpoints));
        o.set("saved_files", count(self.saved_files));
        o.set("saved_bytes", count(self.saved_bytes));
        o.set(
            "ignore_digest",
            JsonValue::from(self.ignore_digest.as_str()),
        );
        o.set(
            "git",
            self.git
                .as_ref()
                .map_or(JsonValue::Null, GitRecord::to_json),
        );
        o.set("dir_identity", JsonValue::from(self.dir_identity.as_str()));
        o.set("parent_identity", opt(&self.parent_identity));
        o.set("started_at", JsonValue::from(self.started_at.as_str()));
        o.set("finished_at", opt(&self.finished_at));
        o.set("removed", count(self.removed));
        o.set("written", count(self.written));
        o.set("kept", count(self.kept));
        o.set("note", opt(&self.note));
        if let Some(umask) = self.umask {
            o.set("umask", JsonValue::Int(i64::from(umask)));
        }
        if let Some(step) = &self.git_step {
            o.set("git_step", JsonValue::from(step.as_str()));
        }
        if self.no_sync {
            o.set("no_sync", JsonValue::Bool(true));
        }
        JsonValue::Object(o)
    }

    pub fn from_json(value: &JsonValue) -> Result<RecycleInfo, String> {
        let o = value.as_object().ok_or("recycle is not a JSON object")?;
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("recycle: missing string field `{key}`"))
        };
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        let number = |key: &str| -> u64 {
            o.get(key)
                .and_then(JsonValue::as_int)
                .and_then(|n| u64::try_from(n).ok())
                .unwrap_or(0)
        };
        let rescue_checkpoints = strings_from(o.get("rescue_checkpoints"), "recycle")?;
        if rescue_checkpoints.is_empty() {
            return Err("recycle: no rescue checkpoint".to_string());
        }
        Ok(RecycleInfo {
            op: req("op")?,
            phase: req("phase")?,
            into_id: req("into_id")?,
            into_name: req("into_name")?,
            rev: req("rev")?,
            commit: req("commit")?,
            checkpoint: req("checkpoint")?,
            branch: maybe("branch"),
            new_branch: o.get("new_branch") == Some(&JsonValue::Bool(true)),
            common_dir: req("common_dir")?,
            staging: req("staging")?,
            marker_nonce: req("marker_nonce")?,
            rescue_checkpoints,
            saved_files: number("saved_files"),
            saved_bytes: number("saved_bytes"),
            ignore_digest: req("ignore_digest")?,
            git: match o.get("git") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(GitRecord::from_json(value)?),
            },
            dir_identity: req("dir_identity")?,
            parent_identity: maybe("parent_identity"),
            started_at: req("started_at")?,
            finished_at: maybe("finished_at"),
            removed: number("removed"),
            written: number("written"),
            kept: number("kept"),
            note: maybe("note"),
            umask: o
                .get("umask")
                .and_then(JsonValue::as_int)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n <= 0o777),
            git_step: maybe("git_step"),
            no_sync: o.get("no_sync") == Some(&JsonValue::Bool(true)),
        })
    }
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

/// A `ws run` session: the systemd user scope its processes live in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// `ckpt-ws-<workspace id>-<random>.scope`.
    pub unit: String,
    pub started_at: String,
    /// `<pid>:<start time>` of the `ckpt ws run` process that started it:
    /// while that process lives the session is live, scope or no scope yet
    /// (H119: the scope is created after the session is recorded).
    pub runner: Option<String>,
    /// `ws release --undo` while the session ran: its end is not a release
    /// (the person keeps the workspace).
    pub keep: bool,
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

impl ReclaimInfo {
    /// The checkpoints a restore must combine, oldest first.
    pub fn rescue_parts(&self) -> Vec<String> {
        if self.rescue_checkpoints.is_empty() {
            self.rescue_checkpoint.iter().cloned().collect()
        } else {
            self.rescue_checkpoints.clone()
        }
    }

    /// THE ONE WRITER of `rescue_checkpoint` once a reclaim is under way
    /// (review N1): record `tip` as the checkpoint the delete is verified
    /// against, keeping `rescue_checkpoints` ending with it. `whole`: nothing
    /// has been deleted yet, so `tip` alone is the rescue, and `totals` (its
    /// manifest's files and bytes, when known) become the saved counts.
    /// Otherwise `tip` is added after the earlier parts, which hold what was
    /// deleted before it was saved.
    pub fn record_rescue_tip(&mut self, tip: &str, whole: bool, totals: Option<(u64, u64)>) {
        let previous = self.rescue_checkpoint.replace(tip.to_string());
        if whole {
            self.rescue_checkpoints = vec![tip.to_string()];
            if let Some((files, bytes)) = totals {
                self.saved_files = files;
                self.saved_bytes = bytes;
            }
            return;
        }
        if self.rescue_checkpoints.is_empty() {
            self.rescue_checkpoints.extend(previous);
        }
        if self.rescue_checkpoints.last().map(String::as_str) != Some(tip) {
            self.rescue_checkpoints.retain(|c| c != tip);
            self.rescue_checkpoints.push(tip.to_string());
        }
    }

    /// Add `note` to what the record says, keeping what it said before
    /// (an earlier note can be the only account of a split rescue).
    pub fn add_note(&mut self, note: &str) {
        self.note = Some(match self.note.take() {
            Some(old) if old.contains(note) => old,
            Some(old) => format!("{old}; then: {note}"),
            None => note.to_string(),
        });
    }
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

fn opt(value: &Option<String>) -> JsonValue {
    value.as_deref().map_or(JsonValue::Null, JsonValue::from)
}

fn strings_json(items: &[String]) -> JsonValue {
    JsonValue::Array(items.iter().map(|p| JsonValue::from(p.as_str())).collect())
}

fn strings_from(value: Option<&JsonValue>, what: &str) -> Result<Vec<String>, String> {
    match value {
        None | Some(JsonValue::Null) => Ok(Vec::new()),
        Some(JsonValue::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<String>>>()
            .ok_or(format!("{what}: a list holds a non-string")),
        Some(_) => Err(format!("{what}: not a list")),
    }
}

impl Record {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set(
            "schema",
            JsonValue::Int(
                if self.state == STATE_RESTORING
                    || self.state == STATE_CREATING
                    || self.state == STATE_RECYCLING
                    || self.state == STATE_RECYCLED
                {
                    RESTORING_SCHEMA
                } else {
                    REGISTRY_SCHEMA
                },
            ),
        );
        o.set("workspace_id", JsonValue::from(self.workspace_id.as_str()));
        o.set("name", JsonValue::from(self.name.as_str()));
        o.set("path", JsonValue::from(self.path.as_str()));
        o.set("project_id", opt(&self.project_id));
        o.set(
            "base",
            JsonValue::Object(JsonObject::from([
                ("checkpoint", opt(&self.base_checkpoint)),
                ("vcs_rev", opt(&self.base_vcs_rev)),
            ])),
        );
        o.set("policy_hash", opt(&self.policy_hash));
        o.set("backend", JsonValue::from(self.backend.as_str()));
        o.set("state", JsonValue::from(self.state.as_str()));
        o.set("created_at", JsonValue::from(self.created_at.as_str()));
        o.set("last_seen_at", JsonValue::from(self.last_seen_at.as_str()));
        if self.rescue_head.is_some() {
            o.set("rescue_head", opt(&self.rescue_head));
        }
        if self.released_at.is_some() {
            o.set("released_at", opt(&self.released_at));
        }
        if let Some(session) = &self.session {
            o.set(
                "session",
                JsonValue::Object(JsonObject::from([
                    ("unit", JsonValue::from(session.unit.as_str())),
                    ("started_at", JsonValue::from(session.started_at.as_str())),
                    ("runner", opt(&session.runner)),
                    ("keep", JsonValue::Bool(session.keep)),
                ])),
            );
        }
        o.set("marker_nonce", JsonValue::from(self.marker_nonce.as_str()));
        if let Some(reclaim) = &self.reclaim {
            o.set("reclaim", reclaim.to_json());
        }
        if let Some(restore) = &self.restore {
            o.set("restore", restore.to_json());
        }
        if let Some(create) = &self.create {
            o.set("create", create.to_json());
        }
        if let Some(recycle) = &self.recycle {
            o.set("recycle", recycle.to_json());
        }
        if let Some(from) = &self.recycled_from {
            o.set(
                "recycled_from",
                JsonValue::Object(JsonObject::from([
                    ("workspace_id", JsonValue::from(from.workspace_id.as_str())),
                    ("name", JsonValue::from(from.name.as_str())),
                    ("op", JsonValue::from(from.op.as_str())),
                ])),
            );
        }
        JsonValue::Object(o)
    }

    /// Strict decode: wrong shape is an error string, not a guess.
    pub fn from_json(value: &JsonValue) -> Result<Record, String> {
        let o = value.as_object().ok_or("not a JSON object")?;
        let schema = o.get("schema").and_then(JsonValue::as_int);
        if schema != Some(REGISTRY_SCHEMA) && schema != Some(RESTORING_SCHEMA) {
            return Err(format!("unsupported schema {schema:?}"));
        }
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("missing string field `{key}`"))
        };
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        let base = o.get("base").and_then(JsonValue::as_object);
        let base_field = |key: &str| {
            base.and_then(|b| b.get(key))
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        };
        Ok(Record {
            workspace_id: req("workspace_id")?,
            name: req("name")?,
            path: req("path")?,
            project_id: maybe("project_id"),
            base_checkpoint: base_field("checkpoint"),
            base_vcs_rev: base_field("vcs_rev"),
            policy_hash: maybe("policy_hash"),
            backend: req("backend")?,
            state: req("state")?,
            created_at: req("created_at")?,
            last_seen_at: req("last_seen_at")?,
            rescue_head: maybe("rescue_head"),
            released_at: maybe("released_at"),
            session: match o.get("session") {
                None | Some(JsonValue::Null) => None,
                Some(value) => {
                    let s = value.as_object().ok_or("session is not a JSON object")?;
                    let field = |key: &str| {
                        s.get(key)
                            .and_then(JsonValue::as_str)
                            .map(str::to_owned)
                            .ok_or(format!("session: missing string field `{key}`"))
                    };
                    Some(Session {
                        unit: field("unit")?,
                        started_at: field("started_at")?,
                        runner: s
                            .get("runner")
                            .and_then(JsonValue::as_str)
                            .map(str::to_owned),
                        keep: s.get("keep") == Some(&JsonValue::Bool(true)),
                    })
                }
            },
            marker_nonce: req("marker_nonce")?,
            reclaim: match o.get("reclaim") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(ReclaimInfo::from_json(value)?),
            },
            restore: match o.get("restore") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(RestoreInfo::from_json(value)?),
            },
            create: match o.get("create") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(CreateInfo::from_json(value)?),
            },
            recycle: match o.get("recycle") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(RecycleInfo::from_json(value)?),
            },
            recycled_from: match o.get("recycled_from") {
                None | Some(JsonValue::Null) => None,
                Some(value) => {
                    let f = value
                        .as_object()
                        .ok_or("recycled_from is not a JSON object")?;
                    let field = |key: &str| {
                        f.get(key)
                            .and_then(JsonValue::as_str)
                            .map(str::to_owned)
                            .ok_or(format!("recycled_from: missing string field `{key}`"))
                    };
                    Some(RecycledFrom {
                        workspace_id: field("workspace_id")?,
                        name: field("name")?,
                        op: field("op")?,
                    })
                }
            },
        })
    }
}

impl CreateInfo {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("op", JsonValue::from(self.op.as_str()));
        o.set("phase", JsonValue::from(self.phase.as_str()));
        o.set("method", JsonValue::from(self.method.as_str()));
        o.set("rev", JsonValue::from(self.rev.as_str()));
        o.set("commit", JsonValue::from(self.commit.as_str()));
        o.set("branch", opt(&self.branch));
        o.set("new_branch", JsonValue::Bool(self.new_branch));
        o.set("common_dir", JsonValue::from(self.common_dir.as_str()));
        o.set("checkpoint", opt(&self.checkpoint));
        o.set("staging", opt(&self.staging));
        o.set("git_temp", opt(&self.git_temp));
        o.set("marker_nonce", JsonValue::from(self.marker_nonce.as_str()));
        o.set("started_at", JsonValue::from(self.started_at.as_str()));
        o.set("finished_at", opt(&self.finished_at));
        JsonValue::Object(o)
    }

    pub fn from_json(value: &JsonValue) -> Result<CreateInfo, String> {
        let o = value.as_object().ok_or("create is not a JSON object")?;
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("create: missing string field `{key}`"))
        };
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        Ok(CreateInfo {
            op: req("op")?,
            phase: req("phase")?,
            method: req("method")?,
            rev: req("rev")?,
            commit: req("commit")?,
            branch: maybe("branch"),
            new_branch: o.get("new_branch") == Some(&JsonValue::Bool(true)),
            common_dir: req("common_dir")?,
            checkpoint: maybe("checkpoint"),
            staging: maybe("staging"),
            git_temp: maybe("git_temp"),
            marker_nonce: req("marker_nonce")?,
            started_at: req("started_at")?,
            finished_at: maybe("finished_at"),
        })
    }
}

impl RestoreInfo {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("op", JsonValue::from(self.op.as_str()));
        o.set("phase", JsonValue::from(self.phase.as_str()));
        o.set("target", JsonValue::from(self.target.as_str()));
        o.set("name", JsonValue::from(self.name.as_str()));
        o.set("checkpoint", JsonValue::from(self.checkpoint.as_str()));
        o.set("checkpoints", strings_json(&self.checkpoints));
        if let Some(reclaim) = &self.from_reclaim {
            o.set("from_reclaim", reclaim.to_json());
        }
        o.set("marker_nonce", JsonValue::from(self.marker_nonce.as_str()));
        o.set("staging", strings_json(&self.staging));
        o.set("tree_identity", opt(&self.tree_identity));
        o.set("git_temp", opt(&self.git_temp));
        o.set("reclaim_op", opt(&self.reclaim_op));
        o.set("started_at", JsonValue::from(self.started_at.as_str()));
        o.set("restored_at", opt(&self.restored_at));
        o.set("git", opt(&self.git));
        o.set("note", opt(&self.note));
        JsonValue::Object(o)
    }

    pub fn from_json(value: &JsonValue) -> Result<RestoreInfo, String> {
        let o = value.as_object().ok_or("restore is not a JSON object")?;
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("restore: missing string field `{key}`"))
        };
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        let staging = strings_from(o.get("staging"), "restore: staging")?;
        Ok(RestoreInfo {
            op: req("op")?,
            phase: req("phase")?,
            target: req("target")?,
            name: req("name")?,
            checkpoint: req("checkpoint")?,
            checkpoints: strings_from(o.get("checkpoints"), "restore: checkpoints")?,
            from_reclaim: match o.get("from_reclaim") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(ReclaimInfo::from_json(value)?),
            },
            marker_nonce: req("marker_nonce")?,
            staging,
            tree_identity: maybe("tree_identity"),
            git_temp: maybe("git_temp"),
            reclaim_op: maybe("reclaim_op"),
            started_at: req("started_at")?,
            restored_at: maybe("restored_at"),
            git: maybe("git"),
            note: maybe("note"),
        })
    }

    /// Is this restore still under way (not finished, not abandoned)?
    pub fn in_progress(&self) -> bool {
        self.phase != RESTORE_DONE && self.phase != RESTORE_ABANDONED
    }
}

impl GitRecord {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("layout", JsonValue::from(self.layout.as_str())),
            ("branch", opt(&self.branch)),
            ("head", opt(&self.head)),
            ("common_dir", opt(&self.common_dir)),
            ("remote", opt(&self.remote)),
        ]))
    }

    pub fn from_json(value: &JsonValue) -> Result<GitRecord, String> {
        let o = value.as_object().ok_or("git is not a JSON object")?;
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        Ok(GitRecord {
            layout: maybe("layout").ok_or("git: missing string field `layout`")?,
            branch: maybe("branch"),
            head: maybe("head"),
            common_dir: maybe("common_dir"),
            remote: maybe("remote"),
        })
    }
}

fn count(value: u64) -> JsonValue {
    JsonValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

impl ReclaimInfo {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("op", JsonValue::from(self.op.as_str()));
        o.set("phase", JsonValue::from(self.phase.as_str()));
        o.set("trash_path", JsonValue::from(self.trash_path.as_str()));
        o.set("dir_identity", opt(&self.dir_identity));
        o.set("ignore_digest", opt(&self.ignore_digest));
        o.set("delete_started", JsonValue::Bool(self.delete_started));
        o.set("history_snapshot", opt(&self.history_snapshot));
        o.set("gate_passed", JsonValue::Bool(self.gate_passed));
        o.set("rescue_checkpoint", opt(&self.rescue_checkpoint));
        o.set("started_at", JsonValue::from(self.started_at.as_str()));
        o.set("reclaimed_at", opt(&self.reclaimed_at));
        o.set("keep_branch", JsonValue::Bool(self.keep_branch));
        o.set("saved_files", count(self.saved_files));
        o.set("saved_bytes", count(self.saved_bytes));
        o.set("ignored_files", count(self.ignored_files));
        o.set("ignored_bytes", count(self.ignored_bytes));
        o.set(
            "bytes_freed",
            self.bytes_freed.map_or(JsonValue::Null, count),
        );
        o.set(
            "vcs_cleanup",
            self.vcs_cleanup
                .as_ref()
                .map_or(JsonValue::Null, VcsCleanup::to_json),
        );
        o.set("note", opt(&self.note));
        if self.due_at.is_some() {
            o.set("due_at", opt(&self.due_at));
        }
        if let Some(git) = &self.git {
            o.set("git", git.to_json());
        }
        if !self.rescue_checkpoints.is_empty() {
            o.set("rescue_checkpoints", strings_json(&self.rescue_checkpoints));
        }
        if self.parent_identity.is_some() {
            o.set("parent_identity", opt(&self.parent_identity));
        }
        if self.inside_workspace.is_some() {
            o.set("inside_workspace", opt(&self.inside_workspace));
        }
        JsonValue::Object(o)
    }

    pub fn from_json(value: &JsonValue) -> Result<ReclaimInfo, String> {
        let o = value.as_object().ok_or("reclaim is not a JSON object")?;
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("reclaim: missing string field `{key}`"))
        };
        let maybe = |key: &str| -> Option<String> {
            o.get(key).and_then(JsonValue::as_str).map(str::to_owned)
        };
        let number = |key: &str| -> Result<u64, String> {
            o.get(key)
                .and_then(JsonValue::as_int)
                .and_then(|n| u64::try_from(n).ok())
                .ok_or(format!("reclaim: missing count field `{key}`"))
        };
        Ok(ReclaimInfo {
            op: req("op")?,
            phase: req("phase")?,
            trash_path: req("trash_path")?,
            dir_identity: maybe("dir_identity"),
            ignore_digest: maybe("ignore_digest"),
            delete_started: o.get("delete_started") == Some(&JsonValue::Bool(true)),
            history_snapshot: maybe("history_snapshot"),
            gate_passed: o.get("gate_passed") == Some(&JsonValue::Bool(true)),
            rescue_checkpoint: maybe("rescue_checkpoint"),
            started_at: req("started_at")?,
            reclaimed_at: maybe("reclaimed_at"),
            keep_branch: o.get("keep_branch") == Some(&JsonValue::Bool(true)),
            saved_files: number("saved_files")?,
            saved_bytes: number("saved_bytes")?,
            ignored_files: number("ignored_files")?,
            ignored_bytes: number("ignored_bytes")?,
            bytes_freed: o
                .get("bytes_freed")
                .and_then(JsonValue::as_int)
                .and_then(|n| u64::try_from(n).ok()),
            vcs_cleanup: match o.get("vcs_cleanup") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(VcsCleanup::from_json(value)?),
            },
            note: maybe("note"),
            due_at: maybe("due_at"),
            git: match o.get("git") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(GitRecord::from_json(value)?),
            },
            rescue_checkpoints: strings_from(o.get("rescue_checkpoints"), "reclaim")?,
            parent_identity: maybe("parent_identity"),
            inside_workspace: maybe("inside_workspace"),
        })
    }
}

impl VcsCleanup {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("kind", JsonValue::from(self.kind.as_str())),
            ("admin_dir", JsonValue::from(self.admin_dir.as_str())),
            ("common_dir", JsonValue::from(self.common_dir.as_str())),
            (
                "gitdir_expect",
                JsonValue::from(self.gitdir_expect.as_str()),
            ),
            ("state", JsonValue::from(self.state.as_str())),
            ("detail", opt(&self.detail)),
        ]))
    }

    pub fn from_json(value: &JsonValue) -> Result<VcsCleanup, String> {
        let o = value
            .as_object()
            .ok_or("vcs_cleanup is not a JSON object")?;
        let req = |key: &str| -> Result<String, String> {
            o.get(key)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or(format!("vcs_cleanup: missing string field `{key}`"))
        };
        Ok(VcsCleanup {
            kind: req("kind")?,
            admin_dir: req("admin_dir")?,
            common_dir: req("common_dir")?,
            gitdir_expect: req("gitdir_expect")?,
            state: req("state")?,
            detail: o
                .get("detail")
                .and_then(JsonValue::as_str)
                .map(str::to_owned),
        })
    }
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
        self.path == PathState::Ok && self.marker == MarkerState::Ok
    }
}

/// The marker as read from a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub workspace_id: String,
    pub marker_nonce: String,
}

impl Marker {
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
}

#[derive(Debug, Clone)]
pub struct AdoptOutcome {
    pub record: Record,
    pub kind: AdoptKind,
    /// `Some(true)`: the marker is excluded from git via the repository's
    /// local exclude file. `Some(false)`: this is a git tree and that failed.
    /// `None`: not a git tree.
    pub git_excluded: Option<bool>,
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

fn is_record_file(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".json")?;
    let digits = stem.strip_prefix("ws-")?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit())).then_some(stem)
}

/// Canonical absolute path of an existing tree (symlinks resolved).
pub fn canonical_tree(path: &Path) -> Result<PathBuf, CheckpointError> {
    let canonical = std::fs::canonicalize(path).map_err(|err| {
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
    Ok(strip_verbatim(canonical))
}

/// Windows `canonicalize` returns `\\?\C:\...`; keep the plain form so paths
/// compare and print like the ones users type.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    if cfg!(windows) {
        if let Some(text) = path.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

pub(crate) fn validate_name(name: &str) -> Result<(), CheckpointError> {
    let bad = name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\');
    if bad {
        return Err(refusal(
            "ws/bad-name",
            "a workspace name is 1-128 characters with no slashes or control characters",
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
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .take(MAX_NAME_BYTES - 8)
        .collect();
    if cleaned.is_empty() {
        "workspace".to_string()
    } else {
        cleaned
    }
}

impl Registry {
    pub fn open(store: impl Into<PathBuf>) -> Registry {
        Registry {
            store: store.into(),
        }
    }

    pub fn store(&self) -> &Path {
        &self.store
    }

    fn rel(id: &str) -> String {
        format!("{REGISTRY_DIR}/{id}.json")
    }

    /// Every record, without taking the lock. A store with no registry is an
    /// empty listing; a file that cannot be read is listed as damaged.
    pub fn list(&self) -> Result<Listing, CheckpointError> {
        let mut listing = Listing::default();
        if std::fs::symlink_metadata(&self.store).is_err() {
            return Ok(listing);
        }
        let authority = PlatformRootedDir::open(&self.store)?;
        let Some(entries) = authority.read_dir(REGISTRY_DIR)? else {
            return Ok(listing);
        };
        let mut names: Vec<String> = entries
            .iter()
            .filter_map(|e| e.name.to_str().map(str::to_owned))
            .collect();
        names.sort();
        for name in names {
            let Some(stem) = is_record_file(&name) else {
                continue;
            };
            let rel = format!("{REGISTRY_DIR}/{name}");
            let outcome = match authority.read_file_bounded(&rel, RECORD_BUDGET) {
                Ok(Some(bytes)) => parse_json_bytes(&bytes)
                    .map_err(|e| e.message)
                    .and_then(|v| Record::from_json(&v))
                    .and_then(|r| {
                        if r.workspace_id == stem {
                            Ok(r)
                        } else {
                            Err(format!(
                                "file is named {stem} but the record says {}",
                                r.workspace_id
                            ))
                        }
                    }),
                // Vanished between listing and reading (a concurrent reclaim).
                Ok(None) => continue,
                Err(err) => Err(err.message),
            };
            match outcome {
                Ok(record) => listing.records.push(record),
                Err(reason) => listing.damaged.push(Damaged { file: rel, reason }),
            }
        }
        listing.records.sort_by(|a, b| {
            (&a.created_at, &a.workspace_id).cmp(&(&b.created_at, &b.workspace_id))
        });
        Ok(listing)
    }

    pub(crate) fn write_record(
        &self,
        authority: &PlatformRootedDir,
        record: &Record,
    ) -> Result<(), CheckpointError> {
        let mut bytes = canonical_bytes(&record.to_json())?;
        bytes.push(b'\n');
        authority.durable_write(
            &Self::rel(&record.workspace_id),
            &bytes,
            PublishOptions::DURABLE,
        )?;
        Ok(())
    }

    /// Run `f` under the store lock, waiting for other holders as long as
    /// the caller's lock-wait policy allows (`--lock-timeout`; a library
    /// caller that set none gets the default).
    pub(crate) fn locked<T>(
        &self,
        command: &str,
        f: impl FnOnce() -> Result<T, CheckpointError>,
    ) -> Result<T, CheckpointError> {
        let wait = checkpoint_store::lock_wait().unwrap_or(checkpoint_store::DEFAULT_LOCK_WAIT);
        with_lock_waiting(&self.store, command, Some(wait), |_| f())
    }

    /// Find one workspace by id, by name, or by the path of its tree. A live
    /// record wins over a reclaimed one of the same name. Refuses
    /// `ws/no-such-workspace` or, when a name is ambiguous among reclaimed
    /// records, `ws/ambiguous` (use the id).
    pub fn resolve(&self, selector: &str) -> Result<Record, CheckpointError> {
        let listing = self.list()?;
        if let Some(record) = listing.records.iter().find(|r| r.workspace_id == selector) {
            return Ok(record.clone());
        }
        let by_name: Vec<&Record> = listing
            .records
            .iter()
            .filter(|r| r.name == selector)
            .collect();
        let live: Vec<&Record> = by_name
            .iter()
            .copied()
            .filter(|r| !is_history(&r.state))
            .collect();
        match (live.len(), by_name.len()) {
            (1, _) => return Ok(live[0].clone()),
            (0, 1) => return Ok(by_name[0].clone()),
            (0, 0) => {}
            _ => {
                return Err(refusal(
                    "ws/ambiguous",
                    format!("more than one workspace is named `{selector}`; use its id"),
                    detail([(
                        "ids",
                        JsonValue::Array(
                            by_name
                                .iter()
                                .map(|r| JsonValue::from(r.workspace_id.as_str()))
                                .collect(),
                        ),
                    )]),
                ));
            }
        }
        let path = match std::fs::canonicalize(selector) {
            Ok(canonical) => strip_verbatim(canonical),
            Err(_) => checkpoint_fs::lexical_resolve(Path::new(selector)),
        };
        if let Some(text) = path.to_str() {
            let mut matches: Vec<&Record> =
                listing.records.iter().filter(|r| r.path == text).collect();
            matches.sort_by_key(|r| is_history(&r.state));
            if let Some(record) = matches.first() {
                return Ok((*record).clone());
            }
        }
        Err(refusal(
            "ws/no-such-workspace",
            format!("no workspace is registered as `{selector}` (by id, name or path)"),
            detail([
                ("selector", JsonValue::from(selector)),
                (
                    "damaged_registry_files",
                    count(listing.damaged.len() as u64),
                ),
            ]),
        ))
    }

    /// Read-modify-write one record under the store lock. `f` sees the
    /// record as it is NOW (not as the caller last read it) and may refuse;
    /// nothing is written then. Refuses `ws/no-such-workspace` when the
    /// record is gone.
    pub fn update<T>(
        &self,
        command: &str,
        workspace_id: &str,
        mut f: impl FnMut(&mut Record) -> Result<T, CheckpointError>,
    ) -> Result<(Record, T), CheckpointError> {
        self.locked(command, || {
            let listing = self.list()?;
            let mut record = listing
                .records
                .into_iter()
                .find(|r| r.workspace_id == workspace_id)
                .ok_or_else(|| {
                    refusal(
                        "ws/no-such-workspace",
                        format!("workspace {workspace_id} is no longer registered"),
                        detail([("workspace_id", JsonValue::from(workspace_id))]),
                    )
                })?;
            let value = f(&mut record)?;
            let authority = PlatformRootedDir::open(&self.store)?;
            self.write_record(&authority, &record)?;
            Ok((record, value))
        })
    }

    /// `ws new`'s intent: write the `creating` record, under the store lock,
    /// unless its name is taken by a live workspace or its path is claimed by
    /// another record (`ws/name-taken`, `ws/new-path-claimed`).
    pub fn begin_create(&self, record: &Record) -> Result<(), CheckpointError> {
        self.locked("ws-new", || self.begin_create_locked(record))
    }

    /// [`Self::begin_create`] for a caller that already holds the store lock.
    pub fn begin_create_locked(&self, record: &Record) -> Result<(), CheckpointError> {
        {
            let listing = self.list()?;
            if let Some(other) = listing.records.iter().find(|r| {
                r.workspace_id != record.workspace_id
                    && r.name == record.name
                    && !is_history(&r.state)
            }) {
                return Err(refusal(
                    "ws/name-taken",
                    format!(
                        "a workspace named `{}` is already registered ({}, {})",
                        record.name, other.workspace_id, other.state
                    ),
                    detail([("name", JsonValue::from(record.name.as_str()))]),
                ));
            }
            if let Some(other) = listing.records.iter().find(|r| {
                r.workspace_id != record.workspace_id
                    && !is_history(&r.state)
                    && (r.path == record.path
                        || r.restore
                            .as_ref()
                            .is_some_and(|op| op.in_progress() && op.target == record.path))
            }) {
                return Err(refusal(
                    "ws/new-path-claimed",
                    format!(
                        "{} is already the path of workspace `{}` ({})",
                        record.path, other.name, other.state
                    ),
                    detail([("workspace_id", JsonValue::from(other.workspace_id.as_str()))]),
                ));
            }
            let authority = PlatformRootedDir::open(&self.store)?;
            self.write_record(&authority, record)
        }
    }

    /// Remove the record of a `ws new` that never placed a tree (it never
    /// was a workspace). Only a `creating` record of operation `op`.
    pub fn discard_create(&self, workspace_id: &str, op: &str) -> Result<(), CheckpointError> {
        self.locked("ws-new", || {
            let listing = self.list()?;
            let Some(record) = listing
                .records
                .iter()
                .find(|r| r.workspace_id == workspace_id)
            else {
                return Ok(());
            };
            if record.state != STATE_CREATING
                || record.create.as_ref().map(|c| c.op.as_str()) != Some(op)
            {
                return Err(refusal(
                    "ws/busy",
                    "the workspace record changed under this run; nothing was removed",
                    detail([("workspace_id", JsonValue::from(workspace_id))]),
                ));
            }
            let authority = PlatformRootedDir::open(&self.store)?;
            authority.remove_entry(&Self::rel(workspace_id))?;
            let _ = authority.sync_directory(REGISTRY_DIR);
            Ok(())
        })
    }

    /// The lock a stale reclaim run (`ws reclaim --stale --yes`) and a
    /// `--move-back` hold for their whole duration, so two of them never act
    /// on the same store at once (a timer overlapping a person's run). Not
    /// the store lock: the reclaim takes that one in short turns while it
    /// works. `ws/stale-busy` when another run holds it.
    pub fn stale_run_lock(&self) -> Result<std::fs::File, CheckpointError> {
        let dir = self.store.join(REGISTRY_DIR);
        let busy = |why: String| {
            refusal(
                "ws/stale-busy",
                format!("another stale reclaim or move-back is running on this store ({why}); nothing was done"),
                JsonObject::new(),
            )
        };
        std::fs::create_dir_all(&dir).map_err(|err| busy(err.to_string()))?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(".stale-run.lock"))
            .map_err(|err| busy(err.to_string()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy("its lock is held".to_string())),
            Err(std::fs::TryLockError::Error(err)) => Err(busy(err.to_string())),
        }
    }

    /// The bytes of a marker naming `workspace_id` with `nonce`, for a tree
    /// of this store (`ws restore` writes one into the tree it stages).
    pub(crate) fn marker_bytes(
        &self,
        workspace_id: &str,
        nonce: &str,
    ) -> Result<Vec<u8>, CheckpointError> {
        let store_real = std::fs::canonicalize(&self.store)
            .map(strip_verbatim)
            .unwrap_or_else(|_| self.store.clone());
        Marker {
            workspace_id: workspace_id.to_string(),
            marker_nonce: nonce.to_string(),
        }
        .to_bytes(&store_real)
    }

    /// The lock one `ws new` of a workspace holds from its intent (or, for
    /// `--continue` / `--abandon`, from before it looks again) until it ends,
    /// so a second run of the same name never removes or rebuilds what the
    /// first is making. `ws/new-busy` when another run holds it. The file
    /// (`workspaces/.new-<id>.lock`, empty) is left in place when the run
    /// ends, as `ws restore`'s is: removing a lock file another process may
    /// have open would let two runs hold "the" lock at once.
    pub fn create_lock(&self, workspace_id: &str) -> Result<std::fs::File, CheckpointError> {
        let dir = self.store.join(REGISTRY_DIR);
        let busy = |why: String| {
            refusal(
                "ws/new-busy",
                format!(
                    "another `ws new` of {workspace_id} is running ({why}); nothing was done. \
                     Wait for it, then look with `ckpt ws list`"
                ),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )
        };
        if is_record_file(&format!("{workspace_id}.json")) != Some(workspace_id) {
            return Err(busy("not a workspace id".to_string()));
        }
        std::fs::create_dir_all(&dir).map_err(|err| busy(err.to_string()))?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(format!(".new-{workspace_id}.lock")))
            .map_err(|err| busy(err.to_string()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy("its lock is held".to_string())),
            Err(std::fs::TryLockError::Error(err)) => Err(busy(err.to_string())),
        }
    }

    /// The lock one recycle of `workspace_id`'s tree holds for its whole run
    /// (`workspaces/.recycle-<id>.lock`), so two runs never act on one tree.
    /// `ws/recycle-busy` when another run holds it. Left in place when the
    /// run ends (see [`Self::create_lock`]).
    pub fn recycle_lock(&self, workspace_id: &str) -> Result<std::fs::File, CheckpointError> {
        let dir = self.store.join(REGISTRY_DIR);
        let busy = |why: String| {
            refusal(
                "ws/recycle-busy",
                format!(
                    "another recycle of {workspace_id}'s tree is running ({why}); nothing was \
                     done. Wait for it, then look with `ckpt ws list`"
                ),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )
        };
        if is_record_file(&format!("{workspace_id}.json")) != Some(workspace_id) {
            return Err(busy("not a workspace id".to_string()));
        }
        std::fs::create_dir_all(&dir).map_err(|err| busy(err.to_string()))?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(format!(".recycle-{workspace_id}.lock")))
            .map_err(|err| busy(err.to_string()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy("its lock is held".to_string())),
            Err(std::fs::TryLockError::Error(err)) => Err(busy(err.to_string())),
        }
    }

    /// The lock one `ws restore` of `workspace_id` holds for its whole run
    /// (`workspaces/.restore-<id>.lock`, an advisory file lock the kernel
    /// releases when the process dies): a second restore of the same
    /// workspace refuses `ws/restore-busy` instead of racing it, and a
    /// `restoring` record whose lock is free is one a crashed run left.
    pub fn restore_lock(&self, workspace_id: &str) -> Result<std::fs::File, CheckpointError> {
        let dir = self.store.join(REGISTRY_DIR);
        let busy = |why: String| {
            refusal(
                "ws/restore-busy",
                format!(
                    "another `ws restore` of {workspace_id} is running ({why}); nothing was done. \
                     Wait for it, then look with `ckpt ws list`"
                ),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )
        };
        if is_record_file(&format!("{workspace_id}.json")) != Some(workspace_id) {
            return Err(busy("not a workspace id".to_string()));
        }
        std::fs::create_dir_all(&dir).map_err(|err| busy(err.to_string()))?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(format!(".restore-{workspace_id}.lock")))
            .map_err(|err| busy(err.to_string()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy("its lock is held".to_string())),
            Err(std::fs::TryLockError::Error(err)) => Err(busy(err.to_string())),
        }
    }

    /// Refuse `ws/restore-busy` when a restore of `workspace_id` holds its
    /// lock now. Creates nothing: a look (`--dry-run`) leaves the store as it
    /// was.
    pub fn restore_running(&self, workspace_id: &str) -> Result<(), CheckpointError> {
        let path = self
            .store
            .join(REGISTRY_DIR)
            .join(format!(".restore-{workspace_id}.lock"));
        let Ok(file) = std::fs::File::open(&path) else {
            return Ok(());
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(()),
            Err(_) => Err(refusal(
                "ws/restore-busy",
                format!(
                    "a `ws restore` of {workspace_id} is running; look again when it has \
                     finished (`ckpt ws list`)"
                ),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )),
        }
    }

    /// Run `f` under the store lock (the registry's own short critical
    /// section, for a caller that must read and write several things in one
    /// turn).
    pub(crate) fn with_store_lock<T>(
        &self,
        command: &str,
        f: impl FnOnce() -> Result<T, CheckpointError>,
    ) -> Result<T, CheckpointError> {
        self.locked(command, f)
    }

    /// Remove the record of `workspace_id` (the caller holds the store lock
    /// and has judged it: a recycle's `creating` record that never became a
    /// workspace).
    pub(crate) fn remove_locked(&self, workspace_id: &str) -> Result<(), CheckpointError> {
        let authority = PlatformRootedDir::open(&self.store)?;
        if authority.metadata(&Self::rel(workspace_id))?.is_some() {
            authority.remove_entry(&Self::rel(workspace_id))?;
            authority.sync_directory(REGISTRY_DIR)?;
        }
        Ok(())
    }

    /// Write `record` as it is (the caller holds the store lock).
    pub(crate) fn write_locked(&self, record: &Record) -> Result<(), CheckpointError> {
        let authority = PlatformRootedDir::open(&self.store)?;
        self.write_record(&authority, record)
    }

    /// Record that a `ws run` session in `unit` is about to start: the
    /// workspace is in use (no longer released). Only a ready workspace with
    /// no session on record; the caller has shown any earlier session ended
    /// and passes `ended` to clear it.
    pub fn begin_session(
        &self,
        workspace_id: &str,
        unit: &str,
        runner: Option<String>,
        ended: Option<&str>,
    ) -> Result<Record, CheckpointError> {
        let (record, ()) = self.update("ws run", workspace_id, |record| {
            if record.state != STATE_READY {
                return Err(refusal(
                    "ws/not-ready",
                    format!(
                        "workspace {} is {}, not ready{}",
                        record.name,
                        record.state,
                        if record.state == STATE_QUARANTINED || record.state == STATE_HELD {
                            format!("; `ckpt ws reclaim {} --move-back` returns it", record.name)
                        } else {
                            String::new()
                        }
                    ),
                    detail([("state", JsonValue::from(record.state.as_str()))]),
                ));
            }
            match (&record.session, ended) {
                (None, _) => {}
                (Some(current), Some(gone)) if current.unit == gone => {}
                (Some(current), _) => {
                    return Err(refusal(
                        "ws/session-active",
                        format!(
                            "workspace {} already has a session ({}); one at a time",
                            record.name, current.unit
                        ),
                        detail([("unit", JsonValue::from(current.unit.as_str()))]),
                    ));
                }
            }
            record.session = Some(Session {
                unit: unit.to_string(),
                started_at: now_iso(),
                runner: runner.clone(),
                keep: false,
            });
            record.released_at = None;
            record.last_seen_at = now_iso();
            Ok(())
        })?;
        Ok(record)
    }

    /// The session in `unit` never started (its scope never ran the
    /// command): clear it and put back the release it replaced. Nothing is
    /// recorded as having happened. A word given during the session is the
    /// latest and stands: after `ws release --undo` the workspace is kept,
    /// after `ws release` it is released.
    pub fn abandon_session(
        &self,
        workspace_id: &str,
        unit: &str,
        released_before: Option<String>,
    ) -> Result<(), CheckpointError> {
        self.update("ws run", workspace_id, |record| {
            if let Some(session) = record.session.take_if(|s| s.unit == unit) {
                if !session.keep && record.released_at.is_none() {
                    record.released_at = released_before.clone();
                }
            }
            Ok(())
        })
        .map(|_| ())
    }

    /// Clear a session shown to have ended WITHOUT recording a release
    /// (`ws release --undo`: the person keeps the workspace).
    pub fn clear_ended_session(
        &self,
        workspace_id: &str,
        unit: &str,
    ) -> Result<(), CheckpointError> {
        self.update("ws release", workspace_id, |record| {
            if record.session.as_ref().is_some_and(|s| s.unit == unit) {
                record.session = None;
            }
            Ok(())
        })
        .map(|_| ())
    }

    /// The session in `unit` was seen to end: clear it and record the
    /// release (if none is recorded). Only when that is still the record's
    /// session; anything else is left alone. Returns whether it wrote.
    pub fn end_session(&self, workspace_id: &str, unit: &str) -> Result<bool, CheckpointError> {
        let (_, wrote) = self.update("ws run", workspace_id, |record| {
            if record.session.as_ref().is_none_or(|s| s.unit != unit) {
                return Ok(false);
            }
            let keep = record.session.as_ref().is_some_and(|s| s.keep);
            record.session = None;
            if record.released_at.is_none() && !keep {
                record.released_at = Some(now_iso());
            }
            Ok(true)
        })?;
        Ok(wrote)
    }

    /// Mark a ready workspace released (`released`) or in use again, under
    /// the store lock. Only a `ready` record can change: a reclaim in
    /// progress or done owns the record's lifecycle. Releasing twice keeps
    /// the first time.
    pub fn set_released(
        &self,
        workspace_id: &str,
        released: bool,
    ) -> Result<Record, CheckpointError> {
        let (record, ()) = self.update("ws release", workspace_id, |record| {
            if record.state != STATE_READY {
                return Err(refusal(
                    "ws/not-ready",
                    format!(
                        "workspace {} is {}, not ready: only a ready workspace can be released or taken back",
                        record.name, record.state
                    ),
                    detail([
                        ("workspace_id", JsonValue::from(record.workspace_id.as_str())),
                        ("state", JsonValue::from(record.state.as_str())),
                    ]),
                ));
            }
            if !released {
                record.released_at = None;
            } else if record.released_at.is_none() {
                record.released_at = Some(now_iso());
            }
            // A running session's end follows the latest word: kept after
            // `--undo`, a release again after `ws release`.
            if let Some(session) = record.session.as_mut() {
                session.keep = !released;
            }
            Ok(())
        })?;
        Ok(record)
    }

    /// Register an existing working tree. See the module docs for what it
    /// writes; it never moves, renames or deletes anything.
    pub fn adopt(&self, request: AdoptRequest<'_>) -> Result<AdoptOutcome, CheckpointError> {
        if let Some(name) = request.name {
            validate_name(name)?;
        }
        let tree = canonical_tree(request.tree)?;
        let tree_text = tree
            .to_str()
            .ok_or_else(|| {
                refusal(
                    "ws/path-not-utf8",
                    "the registry stores paths as UTF-8 text; this path is not",
                    detail([("path", JsonValue::from(tree.to_string_lossy().as_ref()))]),
                )
            })?
            .to_owned();
        let meta = std::fs::metadata(&tree).map_err(|e| {
            refusal(
                "ws/path-unreadable",
                format!("cannot inspect {tree_text}: {e}"),
                detail([("path", JsonValue::from(tree_text.as_str()))]),
            )
        })?;
        if !meta.is_dir() {
            return Err(refusal(
                "ws/not-a-directory",
                format!("{tree_text} is not a directory"),
                detail([("path", JsonValue::from(tree_text.as_str()))]),
            ));
        }
        let store_real = std::fs::canonicalize(&self.store)
            .map(strip_verbatim)
            .unwrap_or_else(|_| self.store.clone());
        if tree.starts_with(&store_real) {
            return Err(refusal(
                "ws/inside-store",
                "a store's own directory cannot be registered as a workspace",
                detail([
                    ("path", JsonValue::from(tree_text.as_str())),
                    (
                        "store",
                        JsonValue::from(store_real.to_string_lossy().as_ref()),
                    ),
                ]),
            ));
        }

        let outcome = self.locked("ws-adopt", || {
            self.adopt_locked(&request, &tree, &tree_text, &store_real)
        })?;
        let git_excluded = exclude_marker_from_git(&tree);
        Ok(AdoptOutcome {
            git_excluded,
            ..outcome
        })
    }

    fn adopt_locked(
        &self,
        request: &AdoptRequest<'_>,
        tree: &Path,
        tree_text: &str,
        store_real: &Path,
    ) -> Result<AdoptOutcome, CheckpointError> {
        let listing = self.list()?;
        let authority = PlatformRootedDir::open(&self.store)?;
        let tree_dir = PlatformRootedDir::open(tree)?;
        let marker = read_marker(&tree_dir)?;
        let outcome = |record: Record, kind: AdoptKind| AdoptOutcome {
            record,
            kind,
            git_excluded: None,
        };

        if let Some(retained) = listing.records.iter().find(|record| {
            record.state == STATE_PRESERVED
                && (record.path == tree_text
                    || matches!(&marker, MarkerRead::Valid(m)
                        if m.workspace_id == record.workspace_id
                            && m.marker_nonce == record.marker_nonce))
        }) {
            return Err(refusal(
                "ws/preserved",
                "this workspace is preserved with retained artifacts; recover into a fresh workspace instead of re-adopting its identity",
                detail([("workspace_id", JsonValue::from(retained.workspace_id.as_str()))]),
            ));
        }

        // A path whose workspace is being reclaimed is not ours to adopt:
        // its tree is (or is about to be) in the trash area.
        if let Some(busy) = listing
            .records
            .iter()
            .find(|r| r.path == tree_text && r.state == STATE_RECLAIMING)
        {
            return Err(refusal(
                "ws/reclaiming",
                format!(
                    "{} is being reclaimed ({}); finish it with `ckpt ws reclaim {} --yes`",
                    tree_text, busy.workspace_id, busy.name
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // A path a restore is bringing a workspace back to belongs to that
        // restore: the tree there (or about to be) is that workspace's, with
        // a marker the record takes only when the restore finishes.
        if let Some(busy) = listing.records.iter().find(|r| {
            r.state == STATE_RESTORING
                && r.restore
                    .as_ref()
                    .is_some_and(|op| op.target == tree_text || r.path == tree_text)
        }) {
            return Err(refusal(
                "ws/restoring",
                format!(
                    "{} is being restored there ({}); finish it with `ckpt ws restore {} --yes`",
                    busy.name, busy.workspace_id, busy.name
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // A path `ws new` is creating a workspace at belongs to that run.
        if let Some(busy) = listing.records.iter().find(|r| {
            r.state == STATE_CREATING
                && (r.path == tree_text
                    || matches!(&marker, MarkerRead::Valid(m) if m.workspace_id == r.workspace_id))
        }) {
            return Err(refusal(
                "ws/creating",
                format!(
                    "{} is being created there by `ckpt ws new` ({}); finish it with `ckpt ws \
                     new {} --continue`",
                    busy.name, busy.workspace_id, busy.name
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // A tree a recycle is turning into another workspace belongs to it.
        if let Some(busy) = listing
            .records
            .iter()
            .find(|r| r.path == tree_text && r.state == STATE_RECYCLING)
        {
            return Err(refusal(
                "ws/recycling",
                format!(
                    "{} is being recycled into workspace `{}` (`ckpt ws new --recycle`); finish it \
                     with `ckpt ws new {} --continue`",
                    tree_text,
                    busy.recycle.as_ref().map_or("?", |r| r.into_name.as_str()),
                    busy.recycle.as_ref().map_or("?", |r| r.into_name.as_str()),
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // 1. Already registered at this path. (A reclaimed record is
        // history: a new tree at the same path is a new workspace.)
        if let Some(existing) = listing
            .records
            .iter()
            .find(|r| r.path == tree_text && r.state == STATE_READY)
        {
            let agrees = matches!(&marker, MarkerRead::Valid(m)
                if m.workspace_id == existing.workspace_id
                    && m.marker_nonce == existing.marker_nonce);
            if agrees {
                return Ok(outcome(existing.clone(), AdoptKind::AlreadyRegistered));
            }
            let bytes = Marker {
                workspace_id: existing.workspace_id.clone(),
                marker_nonce: existing.marker_nonce.clone(),
            }
            .to_bytes(store_real)?;
            tree_dir.durable_write(MARKER_FILE, &bytes, PublishOptions::DURABLE)?;
            let mut touched = existing.clone();
            touched.last_seen_at = now_iso();
            self.write_record(&authority, &touched)?;
            return Ok(outcome(touched, AdoptKind::MarkerRepaired));
        }

        // 2. The marker names a registered workspace that lives elsewhere.
        let mut kind = AdoptKind::Registered;
        if let MarkerRead::Valid(m) = &marker {
            if let Some(old) = listing.records.iter().find(|r| {
                r.workspace_id == m.workspace_id
                    && r.marker_nonce == m.marker_nonce
                    && r.state == STATE_READY
            }) {
                if liveness(old).is_ok() {
                    // The original still stands: this tree is a copy of it
                    // and gets a fresh identity.
                    kind = AdoptKind::Copied {
                        of: old.workspace_id.clone(),
                    };
                } else {
                    let from = old.path.clone();
                    let mut moved = old.clone();
                    moved.path = tree_text.to_owned();
                    moved.last_seen_at = now_iso();
                    self.write_record(&authority, &moved)?;
                    return Ok(outcome(moved, AdoptKind::Moved { from }));
                }
            }
        }

        // 3. New identity.
        self.register_new(
            request, &listing, &authority, &tree_dir, tree_text, store_real, kind,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn register_new(
        &self,
        request: &AdoptRequest<'_>,
        listing: &Listing,
        authority: &PlatformRootedDir,
        tree_dir: &PlatformRootedDir,
        tree_text: &str,
        store_real: &Path,
        kind: AdoptKind,
    ) -> Result<AdoptOutcome, CheckpointError> {
        // A reclaimed workspace gives its name back.
        let taken = |name: &str| {
            listing
                .records
                .iter()
                .any(|r| r.name == name && !is_history(&r.state))
        };
        let name = match request.name {
            Some(name) if taken(name) => {
                return Err(refusal(
                    "ws/name-taken",
                    format!("a workspace named `{name}` is already registered"),
                    detail([("name", JsonValue::from(name))]),
                ));
            }
            Some(name) => name.to_owned(),
            None => {
                let base = derived_name(Path::new(tree_text));
                let mut candidate = base.clone();
                let mut n = 2;
                while taken(&candidate) {
                    candidate = format!("{base}-{n}");
                    n += 1;
                }
                candidate
            }
        };
        let id_bytes = random_bytes_from(&GetrandomSource, 8)?;
        let nonce_bytes = random_bytes_from(&GetrandomSource, 16)?;
        let now = now_iso();
        // The effective policy: the tree's own file, else the project's.
        let policy_hash = crate::policy::effective_hash(Path::new(tree_text), store_real);
        let record = Record {
            workspace_id: format!("ws-{}", hex(&id_bytes)),
            name,
            path: tree_text.to_owned(),
            project_id: request.project_id.map(str::to_owned),
            base_checkpoint: None,
            base_vcs_rev: None,
            policy_hash,
            backend: BACKEND_ADOPTED.to_string(),
            state: STATE_READY.to_string(),
            created_at: now.clone(),
            last_seen_at: now,
            rescue_head: None,
            released_at: None,
            session: None,
            marker_nonce: hex(&nonce_bytes),
            reclaim: None,
            restore: None,
            create: None,
            recycle: None,
            recycled_from: None,
        };
        // Marker first: a crash between the two leaves an unclaimed marker,
        // which a later adopt treats as foreign and replaces. The other
        // order would leave a record whose tree can never agree with it.
        let marker_bytes = Marker {
            workspace_id: record.workspace_id.clone(),
            marker_nonce: record.marker_nonce.clone(),
        }
        .to_bytes(store_real)?;
        tree_dir.durable_write(MARKER_FILE, &marker_bytes, PublishOptions::DURABLE)?;
        self.write_record(authority, &record)?;
        Ok(AdoptOutcome {
            record,
            kind,
            git_excluded: None,
        })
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

/// The cheap check `ws list` makes for one record.
pub fn liveness(record: &Record) -> Liveness {
    let path = Path::new(&record.path);
    let path_state = match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => PathState::Ok,
        Ok(_) => PathState::NotDirectory,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PathState::Missing,
        Err(e) => PathState::Unreadable(e.to_string()),
    };
    if path_state != PathState::Ok {
        return Liveness {
            path: path_state,
            marker: MarkerState::NotChecked,
        };
    }
    let marker = match PlatformRootedDir::open(path).and_then(|dir| read_marker(&dir)) {
        Ok(MarkerRead::Absent) => MarkerState::Missing,
        Ok(MarkerRead::Foreign) => MarkerState::Mismatch,
        Ok(MarkerRead::Valid(m)) => {
            if m.workspace_id == record.workspace_id && m.marker_nonce == record.marker_nonce {
                MarkerState::Ok
            } else {
                MarkerState::Mismatch
            }
        }
        Err(err) => MarkerState::Unreadable(err.message),
    };
    Liveness {
        path: path_state,
        marker,
    }
}

/// Keep the marker out of `git add -A`: append it to the repository's local
/// `info/exclude` (never to a tracked `.gitignore`). Best effort.
pub(crate) fn exclude_marker_from_git(tree: &Path) -> Option<bool> {
    std::fs::symlink_metadata(tree.join(".git")).ok()?;
    let attempt = || -> Option<()> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(tree)
            .args(["rev-parse", "--git-path", "info/exclude"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8(out.stdout).ok()?;
        let path = tree.join(text.trim());
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if current.lines().any(|l| l.trim() == MARKER_FILE) {
            return Some(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok()?;
        let lead = if current.is_empty() || current.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        file.write_all(format!("{lead}{MARKER_FILE}\n").as_bytes())
            .ok()
    };
    Some(attempt().is_some())
}

#[cfg(test)]
#[path = "registry/tests.rs"]
mod tests;

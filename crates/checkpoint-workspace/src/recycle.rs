//! `ckpt ws new <name> --recycle`: turn a RELEASED workspace's tree into the
//! new workspace, in place, so the build output in it (`target/`,
//! `node_modules/`, ...) is warm for the next agent. Build tools tie their
//! output to the tree's absolute path, so the tree never moves.
//!
//! ```text
//! ckpt ws new <name> --recycle [--rev <rev>] [--branch <b> | --detach] [--sudo-scan] [--no-fallback]
//! ckpt ws new <name> --recycle-from <workspace|slot> [...]
//! ckpt ws new <name> --continue | --abandon
//! ```
//!
//! **Which tree.** Only a `ready` workspace of this project that its owner
//! released (`ws release`; never one that merely looks idle), whose tree is
//! at its path with its marker, that is a linked worktree of the project's
//! repository, that no process uses (the holder scan; "cannot tell" refuses
//! unless `--sudo-scan` reads the processes it could not), and that the
//! reclaim plan finds nothing to refuse in (unreadable paths, nested
//! repositories, mounts, an operation in progress, commits a detached HEAD
//! alone holds, ...), with no staged changes. Without a name, the eligible
//! tree whose commit differs least from the new one (fewest paths to
//! rewrite) is taken; when none is, a fresh `ws new` is made instead and the
//! output says why (`--no-fallback` refuses instead). A commit the fast path
//! of `ws new` would not write (a conversion, a filter, `core.symlinks`, ...)
//! is never recycled into: those fall back too.
//!
//! **What happens to the tree** (the old workspace's record carries the
//! operation, `recycling`, from step 2; HAZARDS H150-H154):
//!
//! 1. *Save and prove.* Everything in the tree `.ckptignore` does not name
//!    (tracked, untracked, git-ignored: `.env`, `.claude/`, notes) is saved
//!    onto the old workspace's head, every object read back and re-hashed,
//!    and the tree walked again and compared with the save (the reclaim's
//!    rescue). The walk's stat of every file is the accounting the rest is
//!    held to.
//! 2. *Intent* (one store lock): the new workspace's `creating` record and
//!    the old one's `recycling` record, naming the rescue, the commit, the
//!    branch, the staging container and the new marker nonce
//!    (`ws-recycle:intent-recorded`).
//! 3. *Stage* the files to write (new or different at the new commit) in a
//!    private container beside the tree (`.ckpt-recycle-<ws>-<op>/files`,
//!    mode 700), by `ws new`'s writer, every blob checked against its git id
//!    (`...:staged-tree-untouched`). Not synced: they are copies the store
//!    holds, checked again before they are placed.
//! 4. *Clear*, recorded first (`...:clearing-recorded`): every file to
//!    remove (not in the new commit, or different there) goes through the
//!    reclaim's last look (moved aside, its content re-hashed on the open
//!    handle and compared with the rescue, then unlinked). Every file kept
//!    must still carry the stamp it was proven with; a file the rescue does
//!    not hold, or one that changed, stops the run and is kept. Ignored
//!    roots and `.git` are never entered (`...:mid-clear`). Emptied
//!    directories the new commit does not need go (`rmdir`). Every touched
//!    directory is synced, in every mode.
//! 5. *Place*, recorded first (`...:cleared-unplaced`): each staged file is
//!    checked (bits, bytes, link target), written again from the store when
//!    it is missing, torn or wrong, and renamed into the tree without
//!    replacing anything (`...:mid-place`);
//!    a name that was taken meanwhile stops the run with both kept. Synced,
//!    in every mode (`...:placed-git-unswitched`).
//! 6. *Verify and attach*: the tree is walked again; every entry must be
//!    the new commit's (kept files by their proof stamp outside the racy
//!    margin, placed ones by the inode, mtime and ctime they were placed
//!    with, anything else by its content) and the carried roots must be
//!    ignored by the new commit's rules, under the settings of a fresh
//!    worktree, which the tree's Git directory gets first
//!    (`...:config-renewed`); the last look at git (HEAD where
//!    the recycle saw it, nothing staged, no detached commit, no operation
//!    in progress) unless git shows this run already moved HEAD; the new
//!    branch made at the commit after a durable `branch-made` step
//!    (`update-ref`, never moving an existing ref), the refs only this
//!    worktree had dropped (`...:worktree-refs-dropped`; `clean.rs`), HEAD
//!    pointed at the branch after a durable `head-moved` step, the index
//!    written from those stats (`create::index`). The
//!    previous agent's branch is never touched (`...:switched-unmarked`).
//! 7. *Mark* the tree as the new workspace (`...:marked-records-unfinished`),
//!    then, under one store lock, the rescue head is stamped
//!    (`...:rescue-stamped-records-unfinished`), the old record becomes
//!    `recycled` (`...:old-recycled-new-unready`) and the new one `ready`.
//!
//! **Interrupted.** `ws new <name> --continue` finishes from the recorded
//! phase: before the clearing the rescue is proven again and the staging
//! rebuilt; during it, a change since the proof is saved as one more rescue
//! checkpoint first (`ws restore` combines them); once placing began only
//! renames and git are left. `--abandon` before the clearing puts the old
//! workspace back as it was (`ready`, released); after it, nothing is put
//! back and nothing more is removed: the old record becomes `recycled` with
//! its rescue, the new one is dropped, and the tree is left standing as it
//! is (said so). Nothing outside the tree, its parent's staging container
//! and the store is touched; tool state other programs keep by the folder's
//! path (Claude Code's `~/.claude/projects/<path>`, editors' workspace
//! storage) is reported, not cleared (H153).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use checkpoint_capture::{Boundary, StatStamp};
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::barriers::SyncCounts;
use checkpoint_fs::{EntryKind, PlatformRootedDir, PublishOptions};
use checkpoint_gitread::{GitRepo, Oid, MODE_GITLINK};
use checkpoint_history::StoreReader;
use checkpoint_reconcile::manifest::ManifestEntry;
use checkpoint_reconcile::{fresh_plan, write_fresh_tree, Durability, FreshOptions, TreeManifest};
use checkpoint_store::seam::crash_point;
use checkpoint_store::{HeadStore, Publisher};

use crate::activity::{uninspectable_json, uninspectable_of, SudoScan, UNINSPECTABLE};
use crate::classify::Policy;
use crate::create::import::{self, GitTree, TreeVerdict};
use crate::create::{index, Method, NewPlan, NewRequest};
use crate::git::{run as git_run, run_writing};
use crate::observe::{observe_files, Walked};
use crate::policy::ResolvedPolicy;
use crate::reclaim::{advice, advice::branch_command, Blocker, StoreIdentity};
use crate::registry::{
    now_iso, read_marker_at, CreateInfo, GitRecord, ReclaimInfo, Record, RecycleInfo, RecycledFrom,
    Registry, BACKEND_RECYCLED, CREATE_DONE, CREATE_INTENT, MARKER_FILE, PHASE_DONE,
    RECYCLE_ABANDONED, RECYCLE_ATTACHING, RECYCLE_CLEARING, RECYCLE_DONE, RECYCLE_INTENT,
    RECYCLE_PLACING, STATE_CREATING, STATE_READY, STATE_RECYCLED, STATE_RECYCLING,
};
use crate::restore::git::{q, registration_of, GitOutcome};
use crate::staging;

mod attach;
mod clean;
pub mod cost;
mod eligible;
mod execute;
mod holders;
mod place;
mod prove;
mod resume;
mod run;
mod stage;
mod staged;
mod times;
mod util;
#[cfg(windows)]
mod windows;

pub use eligible::{plan, plan_from, preview, tool_state_notes};
pub use execute::{execute, execute_or_stop, Stopped};
pub use resume::{is_interrupted, resume};
pub(crate) use util::checked_out_elsewhere;
use {
    clean::{judge_worktree_state, look_at_worktree_state, refuse_a_lock},
    eligible::*,
    execute::*,
    holders::*,
    staged::*,
    times::PlacingTime,
    util::*,
};

/// Every staging container a recycle makes starts with this.
pub const STAGING_PREFIX: &str = ".ckpt-recycle-";
/// The folder of the container with what is staged, and what those begin with
/// that a placing writes files again in.
const FILES: &str = "files";
const REFILL: &str = "refill-";
/// Schema of the `--json` documents.
pub const RECYCLE_SCHEMA: i64 = 1;
/// The `create.method` of a recycle's new record.
pub const METHOD_RECYCLE: &str = "recycle";
/// Rounds of save-and-prove for a tree that changes under the first.
const MAX_ROUNDS: u32 = 3;
/// How far in the future a carried file may have been written, for a clock that
/// was set back a little (Windows, H154).
#[cfg(windows)]
const AHEAD: std::time::Duration = std::time::Duration::from_secs(2);
/// What a staged entry was checked as: inode, mtime and ctime (a link has
/// no inode recorded). On Windows the file id, the last write and the change
/// time.
type StagedId = (Option<u128>, i128, Option<i128>);

/// `recycle.git_step` values (see [`RecycleInfo::git_step`]).
const GIT_BRANCH_MADE: &str = "branch-made";
const GIT_HEAD_MOVED: &str = "head-moved";
/// The settings of one worktree, in its Git directory.
const WORKTREE_CONFIG: &str = "config.worktree";

/// Which released workspace to recycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// The eligible one that differs least from the new commit.
    Auto,
    /// This one (a name, id, path or slot folder name), or refuse.
    Named(String),
}

/// What the owner asked for.
#[derive(Debug, Clone)]
pub struct RecycleRequest {
    /// The new workspace, as for a fresh `ws new` (its `path` must be
    /// `None`: a recycled tree stays where it is).
    pub new: NewRequest,
    pub choice: Choice,
    /// Read the processes the holder scan could not inspect through `sudo -n`.
    pub sudo_scan: bool,
    /// `ws new` chose the route itself, with the project's build time: a
    /// tree is taken only when the estimate says the recycle pays off
    /// ([`cost`]); one that does not is passed over ([`PASSED_OVER`]).
    pub automatic: Option<cost::BuildSeconds>,
}

/// A tree the automatic route passed over because it carries too little
/// build output to be worth a recycle.
pub const NO_OUTPUT: &str = "ws/recycle-no-output";
/// A tree the automatic route passed over because a fresh tree is
/// expected to be ready sooner.
pub const SLOWER: &str = "ws/recycle-slower";
/// A tree the automatic route passed over because it carries detected output
/// that its tool may use as the previous agent left it: `--recycle` takes it.
pub const ASK_FIRST: &str = "ws/recycle-ask-first";
/// The codes of trees the automatic route passed over, not refused.
pub const PASSED_OVER: [&str; 3] = [NO_OUTPUT, SLOWER, ASK_FIRST];

/// One released workspace looked at, and why it was or was not taken.
#[derive(Debug, Clone)]
pub struct Considered {
    pub workspace_id: String,
    pub name: String,
    pub path: String,
    /// Paths whose content or mode differs between its commit and the new
    /// one (an estimate from git's trees; the run measures exactly).
    pub drift: Option<u64>,
    /// `None`: eligible. Else the refusal code and why.
    pub refusal: Option<(&'static str, String)>,
    /// Refused `ws/cannot-tell` because the holder scan could not inspect
    /// these processes of the user (pid, command): `--sudo-scan` reads them.
    pub uninspectable: Vec<(u32, String)>,
    /// The automatic route's estimate for it, when it made one.
    pub estimate: Option<cost::Estimate>,
}

impl Considered {
    fn of(record: &Record) -> Considered {
        Considered {
            workspace_id: record.workspace_id.clone(),
            name: record.name.clone(),
            path: record.path.clone(),
            drift: None,
            refusal: None,
            uninspectable: Vec::new(),
            estimate: None,
        }
    }

    /// `eligible`: `true` when every check passed (a tree the estimate passed
    /// over after them included), `false` when one refused, `null` for a
    /// tree the estimate passed over before its checks ran.
    fn eligible_json(&self) -> JsonValue {
        match &self.refusal {
            None => JsonValue::Bool(true),
            Some(_) if self.passed_over() => {
                let checked = self.estimate.as_ref().is_some_and(|e| e.carried.is_some());
                if checked {
                    JsonValue::Bool(true)
                } else {
                    JsonValue::Null
                }
            }
            Some(_) => JsonValue::Bool(false),
        }
    }

    /// Passed over by the automatic route, not refused by a check.
    pub fn passed_over(&self) -> bool {
        self.refusal
            .as_ref()
            .is_some_and(|(code, _)| PASSED_OVER.contains(code))
    }

    /// Refused only because processes of the user could not be inspected.
    pub fn needs_sudo_scan(&self) -> bool {
        !self.uninspectable.is_empty()
    }

    fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("workspace_id", JsonValue::from(self.workspace_id.as_str())),
            ("name", JsonValue::from(self.name.as_str())),
            ("path", JsonValue::from(self.path.as_str())),
            (
                "drift",
                self.drift
                    .map_or(JsonValue::Null, |n| JsonValue::Int(n as i64)),
            ),
            ("eligible", self.eligible_json()),
            (
                "code",
                self.refusal
                    .as_ref()
                    .map_or(JsonValue::Null, |(c, _)| JsonValue::from(*c)),
            ),
            (
                "reason",
                self.refusal
                    .as_ref()
                    .map_or(JsonValue::Null, |(_, m)| JsonValue::from(m.as_str())),
            ),
            (UNINSPECTABLE, uninspectable_json(&self.uninspectable)),
            (
                "estimate",
                self.estimate
                    .as_ref()
                    .map_or(JsonValue::Null, cost::Estimate::to_json),
            ),
        ]))
    }
}

/// The JSON list of what was looked at.
pub fn considered_json(considered: &[Considered]) -> JsonValue {
    JsonValue::Array(considered.iter().map(Considered::to_json).collect())
}

/// What planning found.
pub enum Planned {
    Recycle(Box<RecyclePlan>),
    /// Nothing qualifies: `reason` says why in one line, `considered` per
    /// workspace. The caller makes a fresh workspace, or refuses.
    Nothing {
        reason: String,
        considered: Vec<Considered>,
        /// The fresh-workspace plan's source half, to reuse.
        notes: Vec<String>,
    },
}

/// Everything decided before anything is written.
pub struct RecyclePlan {
    pub source: NewPlan,
    /// The released workspace whose tree is taken.
    pub old: Record,
    pub tree: PathBuf,
    pub drift: Option<u64>,
    pub considered: Vec<Considered>,
    /// What the rescue will hold (files, bytes) and what is carried forward
    /// untouched (files, bytes, roots), as the plan's look measured them. The
    /// carried bytes are `None` where the look counted names only (Linux:
    /// [`crate::observe::observe_names`]).
    pub saved: (u64, u64),
    pub carried: (u64, Option<u64>, Vec<String>),
    /// The `.ckptignore` the plan showed.
    pub policy: ResolvedPolicy,
    pub old_git: GitRecord,
    pub sudo_scan: bool,
    /// The automatic route's estimate, when it chose this tree.
    pub estimate: Option<cost::Estimate>,
    pub notes: Vec<String>,
    /// Places other programs keep state by this folder's path (reported).
    pub tool_state: Vec<String>,
    /// Where the planning time went beyond the source plan. The first,
    /// `plan.candidates`, is measured from `started`, so it includes `plan`.
    pub steps: Vec<(&'static str, u64)>,
    /// When the planning began: the report's `total` counts from here.
    pub started: Instant,
    /// The durability barriers asked for before the planning began.
    pub barriers_from: SyncCounts,
}

impl RecyclePlan {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("schema", JsonValue::Int(RECYCLE_SCHEMA));
        o.set("dry_run", JsonValue::Bool(true));
        o.set("action", JsonValue::from("recycle"));
        o.set("name", JsonValue::from(self.source.request.name.as_str()));
        o.set(
            "target",
            JsonValue::from(self.tree.to_string_lossy().as_ref()),
        );
        o.set(
            "recycle_from",
            JsonValue::Object(JsonObject::from([
                (
                    "workspace_id",
                    JsonValue::from(self.old.workspace_id.as_str()),
                ),
                ("name", JsonValue::from(self.old.name.as_str())),
                ("branch", opt(self.old_git.branch.as_deref())),
                ("commit", opt(self.old_git.head.as_deref())),
            ])),
        );
        o.set("rev", JsonValue::from(self.source.rev.as_str()));
        o.set("commit", JsonValue::from(self.source.commit.as_str()));
        o.set("branch", opt(self.source.branch.as_deref()));
        o.set(
            "drift",
            self.drift
                .map_or(JsonValue::Null, |n| JsonValue::Int(n as i64)),
        );
        o.set(
            "rescue",
            JsonValue::Object(JsonObject::from([
                ("files", JsonValue::Int(self.saved.0 as i64)),
                ("bytes", JsonValue::Int(self.saved.1 as i64)),
            ])),
        );
        o.set("carried", carried_json(&self.carried));
        o.set("policy", self.policy.to_json());
        o.set("considered", considered_json(&self.considered));
        o.set(
            "estimate",
            self.estimate
                .as_ref()
                .map_or(JsonValue::Null, cost::Estimate::to_json),
        );
        o.set("tool_state", strings(&self.tool_state));
        o.set("notes", strings(&self.notes));
        JsonValue::Object(o)
    }
}

fn carried_json(carried: &(u64, Option<u64>, Vec<String>)) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("files", JsonValue::Int(carried.0 as i64)),
        (
            "bytes",
            carried
                .1
                .map_or(JsonValue::Null, |b| JsonValue::Int(b as i64)),
        ),
        ("roots", strings(&carried.2)),
    ]))
}

/// What a recycle did.
#[derive(Debug, Clone)]
pub struct RecycleReport {
    /// The new workspace (`ready`), or, for `--abandon`, what is left.
    pub record: Record,
    /// The old workspace's record as the run left it.
    pub old: Record,
    pub commit: String,
    pub branch: Option<String>,
    pub resumed: bool,
    pub abandoned: bool,
    /// Entries removed, files written, files kept as they were, and kept
    /// files whose content had to be read to be trusted.
    pub removed: u64,
    pub written: u64,
    pub kept: u64,
    pub rehashed: u64,
    /// Files whose bytes were made durable before they were placed.
    pub synced: u64,
    /// The durability barriers this run asked for, from the start of its
    /// planning (or of the resume) to its report; git's own are not counted.
    pub barriers: SyncCounts,
    pub rescue: Vec<String>,
    pub carried: (u64, Option<u64>, Vec<String>),
    pub considered: Vec<Considered>,
    pub git: GitOutcome,
    pub timings: Vec<(&'static str, u64)>,
    pub notes: Vec<String>,
    pub tool_state: Vec<String>,
}

impl RecycleReport {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("schema", JsonValue::Int(RECYCLE_SCHEMA));
        o.set("dry_run", JsonValue::Bool(false));
        o.set(
            "action",
            JsonValue::from(if self.abandoned {
                "abandoned"
            } else {
                "recycled"
            }),
        );
        o.set(
            "workspace",
            JsonValue::Object(crate::reclaim::public_record(&self.record)),
        );
        o.set(
            "recycled_from",
            JsonValue::Object(crate::reclaim::public_record(&self.old)),
        );
        o.set("method", JsonValue::from(METHOD_RECYCLE));
        o.set("commit", JsonValue::from(self.commit.as_str()));
        o.set("branch", opt(self.branch.as_deref()));
        o.set("resumed", JsonValue::Bool(self.resumed));
        o.set("removed", JsonValue::Int(self.removed as i64));
        o.set("written", JsonValue::Int(self.written as i64));
        o.set("kept", JsonValue::Int(self.kept as i64));
        o.set("rehashed", JsonValue::Int(self.rehashed as i64));
        o.set("synced_files", JsonValue::Int(self.synced as i64));
        o.set("barriers", barriers_json(&self.barriers));
        o.set("rescue_checkpoints", strings(&self.rescue));
        o.set("carried", carried_json(&self.carried));
        o.set("considered", considered_json(&self.considered));
        o.set("git", self.git.to_json());
        let mut timings = JsonObject::new();
        for (name, ms) in &self.timings {
            timings.set(*name, JsonValue::Int(*ms as i64));
        }
        o.set("elapsed_ms", JsonValue::Object(timings));
        o.set("tool_state", strings(&self.tool_state));
        o.set("notes", strings(&self.notes));
        JsonValue::Object(o)
    }
}

fn barriers_json(counts: &SyncCounts) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("files", JsonValue::Int(counts.files as i64)),
        ("directories", JsonValue::Int(counts.directories as i64)),
        ("filesystems", JsonValue::Int(counts.filesystems as i64)),
        ("total", JsonValue::Int(counts.total() as i64)),
    ]))
}

fn opt(text: Option<&str>) -> JsonValue {
    text.map_or(JsonValue::Null, JsonValue::from)
}

fn strings(items: &[String]) -> JsonValue {
    JsonValue::Array(items.iter().map(|s| JsonValue::from(s.as_str())).collect())
}

fn fail(code: &'static str, message: impl Into<String>) -> CheckpointError {
    refusal(code, message, JsonObject::new())
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn ms(at: Instant) -> u64 {
    at.elapsed().as_millis() as u64
}

// ---------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------

/// The proof of the tree against the rescue: its tip, the walk that proved
/// it (with every file's stat), and the tip's manifest.
struct Proof {
    tip: String,
    walked: Walked,
    manifest: TreeManifest,
    /// The stamps of the walk, by path (for the kept files' last look).
    stamps: HashMap<String, StatStamp>,
}

/// What the tree must become.
struct Diff {
    /// Present entries to remove (not in the new commit, or different).
    remove: HashSet<String>,
    /// New-commit entries to write.
    write: Vec<ManifestEntry>,
    /// Present entries that are already the new commit's.
    keep: HashSet<String>,
    /// Directories of the new tree (kept even if left empty).
    keep_dirs: HashSet<String>,
    /// Of `write`, those the tree has as the commit has them: written anew
    /// for another name they have (W59).
    anew: Vec<String>,
}

struct Run<'r> {
    registry: &'r Registry,
    ident: StoreIdentity,
    store: PathBuf,
    /// Where `ws new` was run for: a fresh worktree's settings come from it.
    project: PathBuf,
    old: Record,
    new: Record,
    tree_path: PathBuf,
    threads: usize,
    /// Make the placed files' bytes durable before git is switched (not
    /// under `--no-sync`).
    durable: bool,
    /// The new commit's tree as git has it, and its manifest with the modes
    /// a checkout gives under this umask.
    git_tree: GitTree,
    checkout: TreeManifest,
    policy: ResolvedPolicy,
    proof: Option<Proof>,
    /// The diff a first run judged on the proof before it recorded its
    /// intent, used by the run that follows (nothing changes the proof in
    /// between), so it is not computed twice.
    judged: Option<Diff>,
    /// Placed by this run: path -> (inode, size, mtime ns) it was written with.
    placed: HashMap<String, (u128, u64, i128, i128)>,
    /// Known from the last look at who uses the tree on.
    time: Option<PlacingTime>,
    counts: Counts,
    timings: Vec<(&'static str, u64)>,
    notes: Vec<String>,
    sudo_scan: bool,
}

#[derive(Default, Clone, Copy)]
struct Counts {
    removed: u64,
    written: u64,
    kept: u64,
    rehashed: u64,
    /// Files whose bytes this run made durable before placing them.
    synced: u64,
}

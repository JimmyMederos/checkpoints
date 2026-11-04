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
//!    ignored by the new commit's rules; the last look at git (HEAD where
//!    the recycle saw it, nothing staged, no detached commit, no operation
//!    in progress) unless git shows this run already moved HEAD; the new
//!    branch made at the commit after a durable `branch-made` step
//!    (`update-ref`, never moving an existing ref), HEAD pointed at it after
//!    a durable `head-moved` step, the index written from those stats
//!    (`create::index`). The
//!    previous agent's branch is never touched (`...:switched-unmarked`).
//! 7. *Mark* the tree as the new workspace (`...:marked-records-unfinished`),
//!    then the old record becomes `recycled` with its rescue stamped
//!    (`...:old-recycled-new-unready`) and the new one `ready`.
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
use checkpoint_fs::{EntryKind, PlatformRootedDir, PublishOptions};
use checkpoint_gitread::{GitRepo, Oid, MODE_GITLINK};
use checkpoint_history::StoreReader;
use checkpoint_reconcile::manifest::ManifestEntry;
use checkpoint_reconcile::{fresh_plan, write_fresh_tree, Durability, FreshOptions, TreeManifest};
use checkpoint_store::seam::crash_point;
use checkpoint_store::{HeadStore, Publisher};

use crate::classify::Policy;
use crate::create::import::{self, GitTree, TreeVerdict};
use crate::create::{index, Method, NewPlan, NewRequest};
use crate::git::{run as git_run, run_writing};
use crate::observe::{observe_files, Walked};
use crate::policy::{PolicySource, ResolvedPolicy};
use crate::reclaim::{Blocker, StoreIdentity};
use crate::registry::{
    now_iso, read_marker_at, CreateInfo, GitRecord, ReclaimInfo, Record, RecycleInfo, RecycledFrom,
    Registry, BACKEND_RECYCLED, CREATE_DONE, CREATE_INTENT, MARKER_FILE, PHASE_DONE,
    RECYCLE_ABANDONED, RECYCLE_ATTACHING, RECYCLE_CLEARING, RECYCLE_DONE, RECYCLE_INTENT,
    RECYCLE_PLACING, STATE_CREATING, STATE_READY, STATE_RECYCLED, STATE_RECYCLING,
};
use crate::restore::git::{q, registration_of, GitOutcome};

/// Every staging container a recycle makes starts with this.
pub const STAGING_PREFIX: &str = ".ckpt-recycle-";
/// Schema of the `--json` documents.
pub const RECYCLE_SCHEMA: i64 = 1;
/// The `create.method` of a recycle's new record.
pub const METHOD_RECYCLE: &str = "recycle";
/// Rounds of save-and-prove for a tree that changes under the first.
const MAX_ROUNDS: u32 = 3;
/// What a staged entry was checked as: inode, mtime and ctime (a link has
/// no inode recorded).
type StagedId = (Option<u64>, i128, Option<i128>);

/// `recycle.git_step` values (see [`RecycleInfo::git_step`]).
const GIT_BRANCH_MADE: &str = "branch-made";
const GIT_HEAD_MOVED: &str = "head-moved";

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
}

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
}

impl Considered {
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
            ("eligible", JsonValue::Bool(self.refusal.is_none())),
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
    /// untouched (files, bytes, roots), as the plan's look measured them.
    pub saved: (u64, u64),
    pub carried: (u64, u64, Vec<String>),
    /// The `.ckptignore` the plan showed.
    pub policy: ResolvedPolicy,
    pub old_git: GitRecord,
    pub sudo_scan: bool,
    pub notes: Vec<String>,
    /// Places other programs keep state by this folder's path (reported).
    pub tool_state: Vec<String>,
    /// Where the planning time went beyond the source plan.
    pub steps: Vec<(&'static str, u64)>,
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
        o.set("tool_state", strings(&self.tool_state));
        o.set("notes", strings(&self.notes));
        JsonValue::Object(o)
    }
}

fn carried_json(carried: &(u64, u64, Vec<String>)) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("files", JsonValue::Int(carried.0 as i64)),
        ("bytes", JsonValue::Int(carried.1 as i64)),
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
    pub rescue: Vec<String>,
    pub carried: (u64, u64, Vec<String>),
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

/// Plan a recycle (reads only; writes nothing).
pub fn plan(registry: &Registry, request: RecycleRequest) -> Result<Planned, CheckpointError> {
    let started = Instant::now();
    if request.new.path.is_some() {
        return Err(fail(
            "ws/recycle-path",
            "a recycled tree stays where it is (its build output only works there), so \
             --recycle takes no --path",
        ));
    }
    let source = crate::create::plan_source(registry, request.new.clone())?;
    let named = matches!(request.choice, Choice::Named(_));
    let nothing = |reason: String, considered: Vec<Considered>, notes: Vec<String>| {
        Ok(Planned::Nothing {
            reason,
            considered,
            notes,
        })
    };
    if let Method::Git { reason } = &source.method {
        let why = format!(
            "a checkout of {} is not written from the store ({reason}), so its bytes are \
             git's to write: a recycle never writes them",
            short(&source.commit)
        );
        if named {
            return Err(fail("ws/recycle-git-path", why));
        }
        return nothing(why, Vec::new(), source.notes.clone());
    }
    let (Some(tree), Some(repo)) = (source.tree.clone(), source.repo.as_ref()) else {
        return nothing(
            "the new commit's tree could not be read in process".to_string(),
            Vec::new(),
            source.notes.clone(),
        );
    };
    let listing = registry.list()?;
    let project_real = std::fs::canonicalize(&source.request.project_root)
        .unwrap_or_else(|_| source.request.project_root.clone());
    let candidates: Vec<Record> = match &request.choice {
        Choice::Named(selector) => vec![resolve_named(registry, &source, selector)?],
        Choice::Auto => listing
            .records
            .iter()
            .filter(|r| r.state == STATE_READY && r.released_at.is_some())
            .filter(|r| r.project_id == source.request.project_id)
            .cloned()
            .collect(),
    };
    let new_rows: HashMap<&str, (u32, Oid)> = tree
        .rows
        .iter()
        .map(|r| (r.path.as_str(), (r.mode, r.oid)))
        .collect();
    let mut considered: Vec<Considered> = Vec::new();
    for record in &candidates {
        let mut row = Considered {
            workspace_id: record.workspace_id.clone(),
            name: record.name.clone(),
            path: record.path.clone(),
            drift: None,
            refusal: None,
        };
        if let Err(err) = quick_check(record, &source, &project_real) {
            if named {
                return Err(err);
            }
            row.refusal = Some((err.code, err.message));
        } else {
            row.drift = drift_of(repo, Path::new(&record.path), &new_rows, &tree);
        }
        considered.push(row);
    }
    // Warmest first: fewest paths to rewrite; an unknown drift last.
    let mut order: Vec<usize> = (0..considered.len())
        .filter(|i| considered[*i].refusal.is_none())
        .collect();
    order.sort_by_key(|i| (considered[*i].drift.is_none(), considered[*i].drift, *i));
    let mut steps: Vec<(&'static str, u64)> = vec![("plan.candidates", ms(started))];
    for index in order {
        let record = candidates[index].clone();
        match deep_check(
            registry,
            &record,
            &source,
            &tree,
            request.sudo_scan,
            &mut steps,
        ) {
            Ok(found) => {
                let drift = considered[index].drift;
                let mut notes = source.notes.clone();
                notes.extend(found.notes);
                let tool_state = tool_state_notes(Path::new(&record.path));
                return Ok(Planned::Recycle(Box::new(RecyclePlan {
                    tree: PathBuf::from(&record.path),
                    old: record,
                    drift,
                    considered,
                    saved: found.saved,
                    carried: found.carried,
                    policy: found.policy,
                    old_git: found.git,
                    sudo_scan: request.sudo_scan,
                    notes,
                    tool_state,
                    steps,
                    source,
                })));
            }
            Err(err) => {
                if named {
                    return Err(err);
                }
                considered[index].refusal = Some((err.code, err.message));
            }
        }
    }
    let reason = if considered.is_empty() {
        "no workspace of this project is released (`ckpt ws release <name>` releases one)"
            .to_string()
    } else {
        format!(
            "none of the {} released workspace(s) can be recycled: {}",
            considered.len(),
            considered
                .iter()
                .filter_map(|c| c
                    .refusal
                    .as_ref()
                    .map(|(code, _)| format!("{} ({code})", c.name)))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    nothing(reason, considered, source.notes.clone())
}

/// `--recycle-from <selector>`: a workspace by name, id or path, or a slot
/// folder of the project's workspaces directory by its name.
fn resolve_named(
    registry: &Registry,
    source: &NewPlan,
    selector: &str,
) -> Result<Record, CheckpointError> {
    match registry.resolve(selector) {
        Ok(record) => Ok(record),
        Err(err) if err.code == "ws/no-such-workspace" && !selector.contains('/') => {
            match crate::create::workspaces_dir(&source.request.project_root) {
                Some(dir) if dir.join(selector).exists() => {
                    registry.resolve(&dir.join(selector).to_string_lossy())
                }
                _ => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

/// The checks that read only the record, the marker and git's
/// registration: anything that fails here is never looked at further.
fn quick_check(
    record: &Record,
    source: &NewPlan,
    project_real: &Path,
) -> Result<(), CheckpointError> {
    match record.state.as_str() {
        STATE_READY => {}
        other => {
            return Err(fail(
                "ws/recycle-not-ready",
                format!(
                    "{} is {other}, not a ready workspace: only a released ready workspace's \
                     tree is recycled",
                    record.name
                ),
            ))
        }
    }
    if record.released_at.is_none() {
        return Err(fail(
            "ws/recycle-not-released",
            format!(
                "{} was never released: a tree is recycled only after `ckpt ws release {}` \
                 says its owner is done with it (looking idle is not enough)",
                record.name, record.name
            ),
        ));
    }
    if record.project_id != source.request.project_id {
        return Err(fail(
            "ws/recycle-other-project",
            format!("{} belongs to another project of this store", record.name),
        ));
    }
    if let Some(session) = &record.session {
        use crate::session::{session_state, ScopeState};
        match session_state(session) {
            ScopeState::Ended => {}
            ScopeState::Running { processes } => {
                return Err(fail(
                    "ws/session-active",
                    format!(
                        "{}'s `ws run` session is still running ({processes} process(es) in {})",
                        record.name, session.unit
                    ),
                ))
            }
            ScopeState::CannotTell(why) => {
                return Err(fail(
                    "ws/cannot-tell",
                    format!(
                        "whether {}'s `ws run` session ({}) ended cannot be told: {why}",
                        record.name, session.unit
                    ),
                ))
            }
        }
    }
    crate::reclaim::require_live(record)?;
    let tree = Path::new(&record.path);
    let real = std::fs::canonicalize(tree).unwrap_or_else(|_| tree.to_path_buf());
    if real == project_real {
        return Err(fail(
            "ws/recycle-project-tree",
            "the project's own tree is never recycled",
        ));
    }
    if registration_of(&tree.join(".git"), &source.common_dir).is_none() {
        return Err(fail(
            "ws/recycle-not-linked",
            format!(
                "{} is not a linked worktree of {} (its .git is not a registration of that \
                 repository): a recycle switches a worktree of this project's repository, \
                 nothing else",
                record.path,
                source.common_dir.display()
            ),
        ));
    }
    Ok(())
}

/// How many paths differ (content, mode, presence) between the commit the
/// tree's HEAD names and the new tree. `None` when that cannot be read.
fn drift_of(
    repo: &GitRepo,
    tree: &Path,
    new_rows: &HashMap<&str, (u32, Oid)>,
    new_tree: &GitTree,
) -> Option<u64> {
    let head = crate::git_metadata::head(tree)?;
    let oid = Oid::from_hex(head.as_bytes())?;
    let TreeVerdict::Ok(old) = import::read_tree(repo, oid).ok()? else {
        return None;
    };
    let mut differ = 0u64;
    let mut seen = 0usize;
    for row in &old.rows {
        match new_rows.get(row.path.as_str()) {
            Some((mode, oid)) => {
                seen += 1;
                if *mode != row.mode || *oid != row.oid {
                    differ += 1;
                }
            }
            None => differ += 1,
        }
    }
    differ += (new_tree.rows.len() - seen.min(new_tree.rows.len())) as u64;
    Some(differ)
}

/// What the deep look at a candidate found.
struct Found {
    saved: (u64, u64),
    carried: (u64, u64, Vec<String>),
    policy: ResolvedPolicy,
    git: GitRecord,
    notes: Vec<String>,
}

/// Everything else: the holder scan, the reclaim plan's refusals, git's
/// state, the layout against the new commit, the tree's own configuration.
fn deep_check(
    registry: &Registry,
    record: &Record,
    source: &NewPlan,
    new_tree: &GitTree,
    sudo_scan: bool,
    steps: &mut Vec<(&'static str, u64)>,
) -> Result<Found, CheckpointError> {
    let tree = Path::new(&record.path);
    let t = Instant::now();
    holders_check(tree, sudo_scan)?;
    steps.push(("plan.holders", ms(t)));
    let t = Instant::now();
    crate::reclaim::require_project_head(registry.store())?;
    let plan = crate::reclaim::plan(
        registry,
        record.clone(),
        &crate::reclaim::ReclaimOptions {
            // The previous agent's branch stays where it is: commits on it
            // are not lost by a recycle.
            keep_branch: true,
            stale: false,
        },
    )?;
    let crate::reclaim::Plan::Fresh(plan) = plan else {
        return Err(fail(
            "ws/recycle-not-ready",
            format!("{} is not a ready workspace", record.name),
        ));
    };
    if let Some(blocker) = plan
        .blockers
        .iter()
        .find(|b| b.cannot_tell)
        .or_else(|| plan.blockers.first())
    {
        return Err(blocker_error(blocker));
    }
    let Some(status) = plan.status.as_ref() else {
        return Err(fail("ws/cannot-tell", "the tree could not be looked at"));
    };
    let crate::reclaim::VcsReclaim::Git(git) = &plan.vcs else {
        return Err(fail(
            "ws/recycle-not-linked",
            format!("{} is not a git worktree git can read", record.path),
        ));
    };
    let same_repo = std::fs::canonicalize(&git.common_dir).ok()
        == std::fs::canonicalize(&source.common_dir).ok();
    if !git.linked || git.storage != crate::reclaim::Storage::Outside || !same_repo {
        return Err(fail(
            "ws/recycle-not-linked",
            format!(
                "{} is not a linked worktree of {}",
                record.path,
                source.common_dir.display()
            ),
        ));
    }
    staged_check(tree)?;
    let roots: Vec<String> = status
        .classification
        .ignored_roots
        .iter()
        .map(|r| r.path.clone())
        .collect();
    if let Some(why) = layout_conflict(&roots, new_tree)
        .or_else(|| ignored_in_commit(&status.policy.ignore, new_tree))
    {
        return Err(fail("ws/recycle-path-conflict", why));
    }
    carried_roots_check(
        tree,
        &source.common_dir,
        &source.commit,
        &roots,
        registry.store(),
    )?;
    // The tree's own configuration (its `config.worktree`, say) applies to
    // what a checkout in it writes: judged as `ws new` judges the project's.
    let mut check = crate::create::AttrCheck::start(tree, registry.store(), new_tree.tree.to_hex());
    check.send_paths(new_tree);
    if let Some(why) =
        crate::create::checkout_transforms(tree, &source.common_dir, new_tree, Some(check))
    {
        return Err(fail(
            "ws/recycle-git-path",
            format!(
                "a checkout in {} would not be the raw blobs ({why}); a recycle never writes \
                 such a tree",
                record.path
            ),
        ));
    }
    steps.push(("plan.check", ms(t)));
    let c = &status.classification;
    let mut roots_sorted = roots;
    roots_sorted.sort();
    Ok(Found {
        saved: plan.saved_totals(),
        carried: (c.ignored.files, c.ignored.bytes, roots_sorted),
        policy: status.policy.clone(),
        git: GitRecord {
            layout: "linked_worktree".to_string(),
            branch: git.branch.clone(),
            head: git.head.clone(),
            common_dir: Some(git.common_dir.to_string_lossy().into_owned()),
            remote: None,
        },
        notes: Vec::new(),
    })
}

fn blocker_error(blocker: &Blocker) -> CheckpointError {
    refusal(blocker.code, blocker.message.clone(), JsonObject::new())
}

/// Refuse a tree any process of the user holds, or one where that cannot
/// be told (unless `--sudo-scan` reads the processes the scan could not).
fn holders_check(tree: &Path, sudo_scan: bool) -> Result<(), CheckpointError> {
    let mut seen = crate::activity::observe_holders(tree);
    if sudo_scan {
        if let Err(why) = crate::activity::rescan_with_sudo(tree, &mut seen) {
            return Err(fail(
                "ws/cannot-tell",
                format!(
                    "--sudo-scan failed: {why}; whether a process uses the tree cannot be told"
                ),
            ));
        }
    }
    if let Some(holder) = seen.holders.first() {
        return Err(refusal(
            "ws/recycle-in-use",
            format!(
                "{} (pid {}) is using {} ({} {}): a tree in use is never recycled",
                if holder.command.is_empty() {
                    "a process"
                } else {
                    &holder.command
                },
                holder.pid,
                tree.display(),
                holder.how,
                holder.path
            ),
            JsonObject::from([("pid", JsonValue::Int(i64::from(holder.pid)))]),
        ));
    }
    if !seen.process_scan || !seen.unreadable_processes.is_empty() {
        let names: Vec<String> = seen
            .unreadable_processes
            .iter()
            .take(6)
            .map(|(pid, command)| format!("{command} {pid}"))
            .collect();
        return Err(fail(
            "ws/cannot-tell",
            format!(
                "whether any process uses {} cannot be told ({} of your processes cannot be \
                 inspected without privilege: {}); --sudo-scan reads them",
                tree.display(),
                seen.unreadable_processes.len(),
                names.join(", ")
            ),
        ));
    }
    Ok(())
}

/// Staged changes live only in the worktree's index, which a recycle
/// replaces: refused (commit or unstage them).
fn staged_check(tree: &Path) -> Result<(), CheckpointError> {
    match git_run(tree, &["diff-index", "--cached", "--quiet", "HEAD", "--"]) {
        Ok(_) => Ok(()),
        Err(crate::git::GitError::Failed { .. }) => Err(fail(
            "ws/recycle-staged",
            format!(
                "{} has staged changes; the index is replaced by a recycle, so they would be \
                 lost. Commit them (or stash them: `git -C {} stash`), then run it again",
                tree.display(),
                q(&tree.to_string_lossy())
            ),
        )),
        Err(err) => Err(fail(
            "ws/cannot-tell",
            format!(
                "the index of {} could not be read: {}",
                tree.display(),
                err.reason()
            ),
        )),
    }
}

/// A path of the new commit that lies in, at or above a carried-forward
/// (ignored) root, or a root inside a gitlink: the tree cannot be both.
/// The first of `roots` that git would NOT ignore under `commit`'s rules:
/// the commit's `.gitignore` files on the way to each root, the
/// repository's `info/exclude` and the user's global excludes, asked of git
/// itself (`check-ignore`) in a scratch repository in the store's `tmp/`.
/// Every carried-forward root must be a real directory (`.ckptignore`
/// matches by path, git's `dir/` patterns match only a directory, so a link
/// or a file there can be ignored by one and not the other), and one git
/// ignores under the new commit's rules. Asked before anything is changed
/// (at plan time and again right before the clearing): the same question
/// asked after the placing can only stop a half-converted tree (review
/// round 2, finding 3).
fn carried_roots_check(
    tree: &Path,
    common: &Path,
    commit: &str,
    roots: &[String],
    store: &Path,
) -> Result<(), CheckpointError> {
    for root in roots {
        match std::fs::symlink_metadata(tree.join(root)) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(meta) => {
                return Err(fail(
                    "ws/recycle-root-not-directory",
                    format!(
                        "{root}, which `.ckptignore` carries forward, is a {} and not a \
                         directory: git's directory patterns may not ignore it under the new \
                         commit, so this tree is not recycled",
                        if meta.file_type().is_symlink() {
                            "symbolic link"
                        } else {
                            "file"
                        }
                    ),
                ))
            }
            Err(err) => {
                return Err(fail(
                    "ws/cannot-tell",
                    format!("{root} could not be looked at: {err}"),
                ))
            }
        }
    }
    if let Some(root) = root_not_ignored_by(tree, common, commit, roots, store)? {
        return Err(fail(
            "ws/recycle-root-not-ignored",
            format!(
                "the new commit's .gitignore rules do not ignore {root}, which `.ckptignore` \
                 carries forward: `git status` would show it in the recycled tree"
            ),
        ));
    }
    Ok(())
}

fn root_not_ignored_by(
    tree: &Path,
    common: &Path,
    commit: &str,
    roots: &[String],
    store: &Path,
) -> Result<Option<String>, CheckpointError> {
    if roots.is_empty() {
        return Ok(None);
    }
    let cannot = |why: String| {
        fail(
            "ws/cannot-tell",
            format!("whether git ignores the carried build output cannot be told: {why}"),
        )
    };
    let scratch = store
        .join("tmp")
        .join(format!("recycle-ignore-{}", crate::create::new_hex(8)?));
    std::fs::create_dir_all(&scratch).map_err(|e| cannot(e.to_string()))?;
    let result = (|| {
        git_run(&scratch, &["init", "-q"]).map_err(|e| cannot(e.reason()))?;
        let mut dirs: BTreeSet<String> = BTreeSet::new();
        for root in roots {
            dirs.insert(String::new());
            let mut at = root.as_str();
            while let Some((up, _)) = at.rsplit_once('/') {
                dirs.insert(up.to_string());
                at = up;
            }
        }
        for dir in &dirs {
            let file = if dir.is_empty() {
                ".gitignore".to_string()
            } else {
                format!("{dir}/.gitignore")
            };
            if let Ok(bytes) = git_run(common, &["cat-file", "blob", &format!("{commit}:{file}")]) {
                let path = scratch.join(&file);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| cannot(e.to_string()))?;
                }
                std::fs::write(&path, bytes).map_err(|e| cannot(e.to_string()))?;
            }
        }
        if let Ok(exclude) = std::fs::read(common.join("info/exclude")) {
            std::fs::write(scratch.join(".git/info/exclude"), exclude)
                .map_err(|e| cannot(e.to_string()))?;
        }
        // The excludes file the tree itself uses (its repository's or its
        // `config.worktree`'s `core.excludesFile`; else the user's default,
        // which the scratch reads the same way).
        let excludes = git_run(tree, &["config", "--path", "--get", "core.excludesFile"])
            .map(crate::create::git_text)
            .ok()
            .filter(|p| !p.is_empty());
        let setting = excludes.map(|p| format!("core.excludesFile={p}"));
        let config: Vec<&str> = setting.iter().map(String::as_str).collect();
        for root in roots {
            std::fs::create_dir_all(scratch.join(root)).map_err(|e| cannot(e.to_string()))?;
            match crate::git::run_configured(
                &scratch,
                &config,
                &["check-ignore", "-q", "--no-index", &format!("{root}/")],
            ) {
                Ok(_) => {}
                Err(crate::git::GitError::Failed { .. }) => return Ok(Some(root.clone())),
                Err(e) => return Err(cannot(e.reason())),
            }
        }
        Ok(None)
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// A path of the new commit that `.ckptignore` names: the walk that verifies
/// the result never sees it, so a recycle could neither write nor verify it.
fn ignored_in_commit(ignore: &checkpoint_capture::IgnoreSet, tree: &GitTree) -> Option<String> {
    tree.rows
        .iter()
        .map(|r| r.path.as_str())
        .chain(tree.gitlinks.iter().map(String::as_str))
        .find(|path| checkpoint_capture::ignore::is_ignored(path, ignore))
        .map(|path| {
            format!(
                "the new commit tracks {path}, which `.ckptignore` names as rebuildable output: \
                 a recycle carries such paths forward unseen, so it cannot write or verify it"
            )
        })
}

fn layout_conflict(roots: &[String], tree: &GitTree) -> Option<String> {
    let under = |path: &str, root: &str| {
        path == root
            || path
                .strip_prefix(root)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    for root in roots {
        for path in tree
            .rows
            .iter()
            .map(|r| r.path.as_str())
            .chain(tree.gitlinks.iter().map(String::as_str))
        {
            if under(path, root) {
                return Some(format!(
                    "the new commit tracks {path}, inside {root}, which `.ckptignore` names as \
                     rebuildable output that a recycle carries forward untouched"
                ));
            }
            if under(root, path) {
                return Some(format!(
                    "the new commit has {path} where the tree holds the rebuildable {root} \
                     inside a directory of that name"
                ));
            }
        }
    }
    None
}

/// Where other programs keep state by this folder's path, so a later agent
/// in the same folder can see an earlier one's history. Reported, never
/// touched: they are outside the workspace and the store.
pub fn tool_state_notes(tree: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let text = tree.to_string_lossy();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let key: String = text
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let claude = home.join(".claude/projects").join(&key);
        out.push(format!(
            "Claude Code keeps sessions and memory for this folder in {}{}",
            claude.display(),
            if claude.exists() {
                " (present: the previous agent's history is there)"
            } else {
                " (not present now)"
            }
        ));
    }
    out.push(
        "editors (VS Code, Cursor) keep per-folder state under their workspaceStorage, keyed by \
         the folder's path; direnv's `allow` and shell history tools (zoxide, atuin) key by it too"
            .to_string(),
    );
    out.push(
        "a build directory kept outside the tree but keyed by its path (a CARGO_TARGET_DIR \
         under ~/.cache/<tool>/<hash of the path>) is reused as well: that is the warm build"
            .to_string(),
    );
    out
}

// ---------------------------------------------------------------------
// The run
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
}

struct Run<'r> {
    registry: &'r Registry,
    ident: StoreIdentity,
    store: PathBuf,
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
    /// Placed by this run: path -> (inode, size, mtime ns) it was written with.
    placed: HashMap<String, (u64, u64, i128, i128)>,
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

impl Run<'_> {
    fn info(&self) -> &RecycleInfo {
        self.old
            .recycle
            .as_ref()
            .expect("a recycling record carries its recycle object")
    }

    fn parent_path(&self) -> PathBuf {
        self.tree_path
            .parent()
            .unwrap_or(&self.tree_path)
            .to_path_buf()
    }

    fn tree_name(&self) -> String {
        self.tree_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// The staging container's name in the tree's parent. Only a name of
    /// this module's own form is ever used (a record that names anything
    /// else, the tree itself say, names no staging: nothing is removed).
    fn staging_name(&self) -> String {
        let name = Path::new(&self.info().staging)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ours = name.starts_with(STAGING_PREFIX)
            && Path::new(&self.info().staging).parent() == Some(self.parent_path().as_path())
            && name != self.tree_name();
        if ours {
            name
        } else {
            String::new()
        }
    }

    fn head(&self) -> String {
        crate::reclaim::head_name(&self.old.workspace_id).to_string()
    }

    /// The tree, opened, and refused unless it is the directory the recycle
    /// began on.
    fn open_tree(&self) -> Result<PlatformRootedDir, CheckpointError> {
        let tree = PlatformRootedDir::open(&self.tree_path)?;
        let now = crate::reclaim::identity_text(tree.identity());
        let want = &self.info().dir_identity;
        if &now != want {
            return Err(fail(
                "ws/recycle-tree-changed",
                format!(
                    "{} is not the directory this recycle began on (it was replaced); nothing \
                     more was changed",
                    self.tree_path.display()
                ),
            ));
        }
        Ok(tree)
    }

    /// Write the old record's recycle object (under the store lock, only
    /// while it is still this operation's).
    fn update_old(
        &mut self,
        f: impl Fn(&mut Record) -> Result<(), CheckpointError>,
    ) -> Result<(), CheckpointError> {
        let op = self.info().op.clone();
        let (record, ()) = self
            .registry
            .update("ws-recycle", &self.old.workspace_id, |r| {
                if r.state != STATE_RECYCLING || r.recycle.as_ref().map(|i| &i.op) != Some(&op) {
                    return Err(fail(
                        "ws/busy",
                        "the recycling record changed under this run; nothing more was done",
                    ));
                }
                f(r)
            })?;
        self.old = record;
        Ok(())
    }

    fn set_phase(&mut self, phase: &str) -> Result<(), CheckpointError> {
        let phase = phase.to_string();
        let counts = self.counts;
        self.update_old(|r| {
            if let Some(info) = r.recycle.as_mut() {
                info.phase = phase.clone();
                info.removed = counts.removed;
                info.written = counts.written;
                info.kept = counts.kept;
            }
            Ok(())
        })
    }

    // ---- the proof ---------------------------------------------------

    /// Save the tree onto the old workspace's head and prove it, rounds
    /// repeated for a tree that changed in between. Only while nothing has
    /// been removed (phase intent).
    fn prove_whole(&mut self) -> Result<(), CheckpointError> {
        let tree_path = self.tree_path.clone();
        for _ in 0..MAX_ROUNDS {
            let receipt = crate::reclaim::save_and_tag(
                self.registry,
                &self.ident,
                &self.old.workspace_id,
                &tree_path,
                &self.policy,
            )?;
            let mut done = HashSet::new();
            crate::reclaim::verify_objects(&self.store, &receipt.checkpoint_id, &mut done)?;
            let check = crate::reclaim::check_tree(
                &self.store,
                &tree_path,
                &self.head(),
                None,
                &self.policy,
            )?;
            match check.saved {
                crate::saved::Saved::Saved { checkpoint, .. }
                    if checkpoint == receipt.checkpoint_id =>
                {
                    self.proof = Some(self.proof_of(receipt.checkpoint_id, check.walked)?);
                    return Ok(());
                }
                crate::saved::Saved::CannotTell { reason } => {
                    return Err(fail(
                        "ws/cannot-tell",
                        format!("the rescue cannot be proven: {reason}; nothing was changed"),
                    ))
                }
                _ => {}
            }
        }
        Err(fail(
            "ws/tree-changing",
            format!(
                "{} kept changing while it was being saved ({MAX_ROUNDS} attempts); stop \
                 whatever is writing in it and retry. Nothing was changed",
                self.tree_path.display()
            ),
        ))
    }

    /// The proof of a tree from which files the rescue holds may already be
    /// gone (a resumed clearing). Anything added or changed since the last
    /// rescue checkpoint is saved first, as one more checkpoint of the
    /// rescue, recorded before anything else is removed.
    fn prove_resumed(&mut self) -> Result<(), CheckpointError> {
        let tree_path = self.tree_path.clone();
        // A file the stopped run's last look moved aside and did not get to
        // unlink comes first: it is never saved into the rescue under its
        // private name (H136), and it goes only when it is, byte for byte,
        // a rescued file of its own directory that is missing from the tree.
        self.clear_left_asides()?;
        for _ in 0..MAX_ROUNDS {
            let check = crate::reclaim::check_tree(
                &self.store,
                &tree_path,
                &self.head(),
                None,
                &self.policy,
            )?;
            let tip = self
                .info()
                .rescue_tip()
                .map(str::to_string)
                .unwrap_or_default();
            let proven = match &check.saved {
                crate::saved::Saved::Saved { checkpoint, .. } => Some(checkpoint.clone()),
                crate::saved::Saved::Unsaved(unsaved)
                    if unsaved.added == 0 && unsaved.modified == 0 =>
                {
                    Some(unsaved.checkpoint.clone())
                }
                crate::saved::Saved::CannotTell { reason } => {
                    return Err(fail(
                        "ws/cannot-tell",
                        format!("the tree cannot be compared with its rescue: {reason}"),
                    ))
                }
                _ => None,
            };
            if let Some(found) = proven {
                if found != tip {
                    // The head moved past the recorded rescue (a run that
                    // saved and stopped before it recorded the save): the
                    // tree is proven against that checkpoint, which holds all
                    // of it now, so it becomes the rescue's latest part,
                    // recorded before anything more is removed.
                    let adopted = found.clone();
                    self.update_old(|r| {
                        if let Some(info) = r.recycle.as_mut() {
                            if !info.rescue_checkpoints.contains(&adopted) {
                                info.rescue_checkpoints.push(adopted.clone());
                                info.add_note(
                                    "a later save of the tree (its head had moved past the \
                                     recorded rescue) was added to the rescue",
                                );
                            }
                        }
                        Ok(())
                    })?;
                }
                let mut done = HashSet::new();
                for part in &self.info().rescue_checkpoints.clone() {
                    crate::reclaim::verify_objects(&self.store, part, &mut done)?;
                }
                self.proof = Some(self.proof_of(found, check.walked)?);
                return Ok(());
            }
            // Written to since the proof: one more rescue checkpoint.
            let receipt = crate::reclaim::save_and_tag(
                self.registry,
                &self.ident,
                &self.old.workspace_id,
                &tree_path,
                &self.policy,
            )?;
            let mut done = HashSet::new();
            crate::reclaim::verify_objects(&self.store, &receipt.checkpoint_id, &mut done)?;
            let new_tip = receipt.checkpoint_id.clone();
            self.update_old(|r| {
                if let Some(info) = r.recycle.as_mut() {
                    if info.rescue_tip() != Some(new_tip.as_str()) {
                        info.rescue_checkpoints.push(new_tip.clone());
                        info.add_note(
                            "files changed after the rescue was proven; `--continue` saved \
                             them as a later rescue checkpoint before going on",
                        );
                    }
                }
                Ok(())
            })?;
            self.notes.push(format!(
                "files had changed since the rescue was proven: saved first, as rescue \
                 checkpoint {}",
                short(&receipt.checkpoint_id)
            ));
        }
        Err(fail(
            "ws/tree-changing",
            format!(
                "{} kept changing ({MAX_ROUNDS} attempts); stop whatever is writing in it, then \
                 `--continue`",
                self.tree_path.display()
            ),
        ))
    }

    /// See [`Self::prove_resumed`]. Refuses, naming each, any private-name
    /// entry that is not shown to be such a copy.
    fn clear_left_asides(&mut self) -> Result<(), CheckpointError> {
        let check = crate::reclaim::check_tree(
            &self.store,
            &self.tree_path,
            &self.head(),
            None,
            &self.policy,
        )?;
        let asides: Vec<String> = check
            .walked
            .entries
            .iter()
            .map(|e| e.path.clone())
            .filter(|p| p.split('/').any(crate::observe::is_aside_name))
            .collect();
        let in_ignored = &check.walked.aside_in_ignored;
        if asides.is_empty() && in_ignored.is_empty() {
            return Ok(());
        }
        // Every rescued file, by path, from every part of the rescue.
        let reader = StoreReader::new(&self.store);
        let mut rescued: HashMap<String, String> = HashMap::new();
        for part in &self.info().rescue_checkpoints {
            let manifest = crate::saved::load_manifest(&reader, part).map_err(|why| {
                fail(
                    "ws/rescue-unverified",
                    format!("the rescue's manifest could not be read: {why}"),
                )
            })?;
            for entry in manifest.entries() {
                if let ManifestEntry::File {
                    path,
                    hash: Some(hash),
                    ..
                } = entry
                {
                    rescued.insert(path.clone(), hash.clone());
                }
            }
        }
        let present: HashSet<&str> = check
            .walked
            .entries
            .iter()
            .map(|e| e.path.as_str())
            .collect();
        let tree = self.open_tree()?;
        let budget = checkpoint_fs::ByteBudget {
            role: "recycle-aside",
            bytes: u64::MAX / 2,
        };
        let mut refused: Vec<String> = in_ignored
            .iter()
            .map(|p| format!("{p} (inside an ignored directory)"))
            .collect();
        for aside in &asides {
            let (dir, name) = aside.rsplit_once('/').unwrap_or(("", aside.as_str()));
            let copies = |want: &str| -> Option<String> {
                rescued
                    .iter()
                    .filter(|(path, hash)| {
                        hash.as_str() == want
                            && path.rsplit_once('/').map_or("", |(d, _)| d) == dir
                            && !present.contains(path.as_str())
                    })
                    .map(|(path, _)| path.clone())
                    .min()
            };
            let ours = crate::observe::is_aside_name(name)
                .then(|| tree.hash_file_streaming(aside, budget).ok().flatten())
                .flatten()
                .and_then(|(_, hex)| copies(&hex).map(|original| (hex, original)));
            let Some((hex, original)) = ours else {
                refused.push(aside.clone());
                continue;
            };
            // The rescue's copy must be in the store, whole (read back and
            // re-hashed), before this one goes (review round 2, finding 5).
            let held = checkpoint_format::ContentHash::new(hex.clone())
                .and_then(|h| reader.blobs.read_bytes(&h))
                .is_ok();
            if !held {
                refused.push(format!(
                    "{aside} (a copy of {original}, whose rescued bytes the store could not \
                     serve whole)"
                ));
                continue;
            }
            // Removed through the same last look: its content, re-read on
            // the handle the unlink acts on, must still be the rescued one.
            tree.remove_entry_no_xdev_guarded(aside, &|existing| {
                use std::io::Read as _;
                let checkpoint_fs::Existing::File(mut file) = existing else {
                    return Err(fail("ws/aside-entry", "it is no longer that file"));
                };
                let mut hasher = checkpoint_format::Sha256::new();
                let mut buf = vec![0u8; 1 << 16];
                loop {
                    let n = file
                        .read(&mut buf)
                        .map_err(|_| fail("ws/aside-entry", "it could not be read"))?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
                let got: String = hasher
                    .finalize()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                if got == hex {
                    Ok(())
                } else {
                    Err(fail("ws/aside-entry", "its content changed"))
                }
            })
            .map_err(|err| {
                fail(
                    "ws/aside-entry",
                    format!(
                        "{aside} (the copy an interrupted removal left of {original}) could not \
                         be removed: {}; it was kept",
                        err.message
                    ),
                )
            })?;
            self.notes.push(format!(
                "{aside}, the copy of {original} an interrupted removal left, was the rescued \
                 file byte for byte and was removed"
            ));
        }
        if !refused.is_empty() {
            return Err(fail(
                "ws/aside-entry",
                format!(
                    "{} in {} carr{} the private name a removal moves a file to before it \
                     unlinks it, and {} not, byte for byte, a rescued file missing from its \
                     directory, so the recycle neither saves nor removes {}: {}. Look at each: \
                     rename it back to the name it had, or move it out of the tree, then `ckpt \
                     ws new {} --continue`",
                    if refused.len() == 1 {
                        "An entry"
                    } else {
                        "Entries"
                    },
                    self.tree_path.display(),
                    if refused.len() == 1 { "ies" } else { "y" },
                    if refused.len() == 1 {
                        "it is"
                    } else {
                        "they are"
                    },
                    if refused.len() == 1 { "it" } else { "them" },
                    refused.join(", "),
                    self.new.name
                ),
            ));
        }
        Ok(())
    }

    fn proof_of(&self, tip: String, walked: Walked) -> Result<Proof, CheckpointError> {
        let manifest =
            crate::saved::load_manifest(&StoreReader::new(&self.store), &tip).map_err(|why| {
                fail(
                    "ws/rescue-unverified",
                    format!("the rescue's manifest could not be read: {why}"),
                )
            })?;
        let stamps = walked
            .entries
            .iter()
            .filter_map(|e| e.stamp.map(|s| (e.path.clone(), s)))
            .collect();
        Ok(Proof {
            tip,
            walked,
            manifest,
            stamps,
        })
    }

    /// What the tree must become, from the proof and the new commit.
    fn diff(&self) -> Result<Diff, CheckpointError> {
        let proof = self.proof.as_ref().expect("proven before the diff");
        let held: HashMap<&str, &ManifestEntry> = proof
            .manifest
            .entries()
            .iter()
            .map(|e| (e.path(), e))
            .collect();
        let present: HashSet<&str> = proof
            .walked
            .entries
            .iter()
            .map(|e| e.path.as_str())
            .collect();
        let mut keep = HashSet::new();
        let mut write = Vec::new();
        for entry in self.checkout.entries() {
            let path = entry.path();
            // A file hard-linked elsewhere is rewritten, so the result is
            // git's checkout (a file of its own), not a link to another one
            // (review round 2, finding 7a).
            let same = present.contains(path)
                && held.get(path).is_some_and(|old| same_entry(old, entry))
                && single_link(&self.tree_path.join(path));
            if same {
                keep.insert(path.to_string());
            } else {
                write.push(entry.clone());
            }
        }
        let remove = present
            .iter()
            .filter(|p| !keep.contains(**p))
            .map(|p| p.to_string())
            .collect();
        let mut keep_dirs = HashSet::new();
        for path in self
            .checkout
            .entries()
            .iter()
            .map(|e| e.path())
            .chain(self.git_tree.gitlinks.iter().map(String::as_str))
        {
            let mut at = path;
            while let Some((up, _)) = at.rsplit_once('/') {
                keep_dirs.insert(up.to_string());
                at = up;
            }
        }
        for gitlink in &self.git_tree.gitlinks {
            keep_dirs.insert(gitlink.clone());
        }
        let roots: Vec<String> = proof
            .walked
            .ignored_roots
            .iter()
            .map(|r| r.path.clone())
            .collect();
        if let Some(why) = layout_conflict(&roots, &self.git_tree)
            .or_else(|| ignored_in_commit(&self.policy.ignore, &self.git_tree))
        {
            return Err(fail("ws/recycle-path-conflict", why));
        }
        Ok(Diff {
            remove,
            write,
            keep,
            keep_dirs,
        })
    }

    // ---- staging -----------------------------------------------------

    /// Remove this run's staging container, which only ever holds files
    /// never public (only while nothing has been placed from it: the record
    /// is before `placing`).
    fn remove_staging(&self) -> Result<bool, CheckpointError> {
        let phase = self.info().phase.as_str();
        if phase != RECYCLE_INTENT && phase != RECYCLE_CLEARING {
            return Err(fail(
                "ws/recycle-staging-refused",
                format!("the recycle is in phase {phase}: its staging directory is not removed"),
            ));
        }
        let parent = PlatformRootedDir::open(&self.parent_path())?;
        let name = self.staging_name();
        if name.is_empty() || parent.metadata(&name)?.is_none() {
            return Ok(false);
        }
        let container = parent.open_child_root(&name)?;
        crate::reclaim::delete::remove_contents(&container, &mut |_| {})?;
        drop(container);
        parent.remove_empty_dir(&name)?;
        let _ = parent.sync_directory("");
        Ok(true)
    }

    /// Write every file of `diff.write` into a fresh private container.
    fn stage(&mut self, diff: &Diff) -> Result<(), CheckpointError> {
        let t = Instant::now();
        if self.remove_staging()? {
            self.notes
                .push("removed the staging directory an earlier run left".to_string());
        }
        let parent_path = self.parent_path();
        let parent = PlatformRootedDir::open(&parent_path)?;
        let name = self.staging_name();
        if name.is_empty() {
            return Err(fail(
                "ws/recycle-staging",
                "the record names no staging directory of this recycle beside the tree",
            ));
        }
        let container = parent.create_child_root_exclusive(&name).map_err(|err| {
            fail(
                "ws/recycle-staging",
                format!(
                    "cannot create {}: {}",
                    parent_path.join(&name).display(),
                    err.message
                ),
            )
        })?;
        parent.chmod_dir(&name, 0o700)?;
        if container.identity().device != parent.identity().device {
            return Err(fail(
                "ws/recycle-staging",
                "the staging directory is on another volume than the tree",
            ));
        }
        self.write_staged(&container, "files", &diff.write)?;
        self.timings.push(("stage", ms(t)));
        Ok(())
    }

    /// What to say about a staging directory left behind. Its removal is
    /// advised only when every file in it was just read and found to be a
    /// copy of the commit's file at its path (which the store holds): ckpt
    /// writes nothing else there, and checks rather than trusts that
    /// (review round 4, finding 1). Anything else is named, never offered
    /// for deletion.
    fn staging_left_note(&self) -> String {
        // A record whose staging name is not of this module's form beside
        // the tree names nothing to remove (review round 5, finding 5d).
        if self.staging_name().is_empty() {
            return format!(
                "the staging directory the record names ({}) is not one of this recycle's \
                 beside the tree; it is left alone",
                self.info().staging
            );
        }
        let path = self.parent_path().join(self.staging_name());
        let copies = self.staging_holds_only_copies();
        if copies {
            format!(
                "{} holds only copies of the new commit's files (each was read and checked \
                 against the commit just now; the store holds them all): `rm -rf -- {}` removes \
                 it",
                path.display(),
                q(&path.to_string_lossy())
            )
        } else {
            format!(
                "{} holds files that are not, or could not be shown to be, copies of the new \
                 commit's; look at them before you remove it",
                path.display()
            )
        }
    }

    /// Every file of the staging directory is a copy of the commit's entry
    /// at its path (`files/<path>` or `refill-*/<path>`), bytes, bits and
    /// link targets; nothing else is there.
    fn staging_holds_only_copies(&self) -> bool {
        let Ok(parent) = PlatformRootedDir::open(&self.parent_path()) else {
            return false;
        };
        let Ok(container) = parent.open_child_root(&self.staging_name()) else {
            return false;
        };
        let want: HashMap<&str, &ManifestEntry> = self
            .checkout
            .entries()
            .iter()
            .map(|e| (e.path(), e))
            .collect();
        let mut listed: Vec<(String, bool)> = Vec::new();
        if list_files(&container, "", &mut listed).is_err() {
            return false;
        }
        listed.iter().filter(|(_, is_dir)| !is_dir).all(|(rel, _)| {
            let Some((top, inner)) = rel.split_once('/') else {
                return false;
            };
            (top == "files" || top.starts_with("refill-"))
                && want
                    .get(inner)
                    .is_some_and(|entry| Self::staged_is(&container, rel, entry).is_some())
        })
    }

    /// Write `entries` into a fresh directory `dir` of the staging
    /// container, by `ws new`'s writer, every blob checked against the git
    /// id the commit names for its path. NOT synced: staged files are
    /// copies the store holds, so a run that finds one missing, torn or
    /// wrong writes it again before it places anything (see
    /// [`Self::place`]); only ckpt's records and the tree's directories are
    /// synced (H151).
    fn write_staged(
        &self,
        container: &PlatformRootedDir,
        dir: &str,
        entries: &[ManifestEntry],
    ) -> Result<(), CheckpointError> {
        let mut fresh = container.create_fresh_tree(dir)?;
        let sub = TreeManifest::new(
            self.checkout.root_id().map(str::to_string),
            Vec::new(),
            None,
            entries.to_vec(),
        )?;
        let paths: HashSet<&str> = entries.iter().map(|e| e.path()).collect();
        let sub_tree = GitTree {
            commit: self.git_tree.commit,
            tree: self.git_tree.tree,
            rows: self
                .git_tree
                .rows
                .iter()
                .filter(|r| paths.contains(r.path.as_str()))
                .cloned()
                .collect(),
            gitlinks: Vec::new(),
            gitlink_oids: Vec::new(),
            attributes: Vec::new(),
        };
        let reader = StoreReader::new(&self.store);
        let rplan = fresh_plan(&sub, fresh.name_semantics())?;
        // Real modification times: a rewritten file must look changed to a
        // build tool (H147 pins only a fresh tree's).
        let options = FreshOptions {
            durability: Durability::Recreatable,
            threads: self.threads,
            mtime: None,
            ..FreshOptions::default()
        };
        let checked = crate::create::GitChecked::new(&reader.blobs, &sub_tree, &sub)?;
        let written = write_fresh_tree(&mut fresh, &rplan, &checked, &options, false)?;
        if let Some((path, _)) = written.inert.first() {
            return Err(fail(
                "ws/recycle-staging",
                format!("{path} lies inside a protected boundary and was not written"),
            ));
        }
        drop(fresh.finish());
        Ok(())
    }

    /// Is the staged entry at `rel` (in `dir`) exactly `want`: its kind, its
    /// permission bits, its bytes or link target? Returns the inode and
    /// mtime it was judged with.
    fn staged_is(dir: &PlatformRootedDir, rel: &str, want: &ManifestEntry) -> Option<StagedId> {
        let meta = dir.metadata(rel).ok()??;
        match want {
            ManifestEntry::File {
                hash: Some(hash),
                size,
                mode,
                ..
            } => {
                let mode_ok =
                    mode.is_none_or(|m| meta.mode.is_some_and(|got| got & 0o7777 == m & 0o7777));
                if meta.kind != EntryKind::File || !mode_ok || size.is_some_and(|n| n != meta.len) {
                    return None;
                }
                let budget = checkpoint_fs::ByteBudget {
                    role: "recycle-staged",
                    bytes: u64::MAX / 2,
                };
                let facts = meta.facts?;
                let (_, got) = dir.hash_file_streaming(rel, budget).ok()??;
                let after = dir.metadata(rel).ok()??.facts?;
                (got == *hash
                    && after.inode == facts.inode
                    && after.mtime_ns == facts.mtime_ns
                    && after.ctime_ns == facts.ctime_ns)
                    .then_some((facts.inode, facts.mtime_ns, facts.ctime_ns))
            }
            ManifestEntry::Link { target, .. } => {
                let now = dir.symlink_target(rel).ok()??;
                (meta.kind == EntryKind::Symlink && now == *target).then_some((
                    None,
                    meta.facts.map_or(0, |f| f.mtime_ns),
                    None,
                ))
            }
            _ => None,
        }
    }

    // ---- clearing ----------------------------------------------------

    fn clear(&mut self, diff: &Diff) -> Result<(), CheckpointError> {
        let t = Instant::now();
        let proof = self.proof.as_ref().expect("proven before the clearing");
        let hashes: HashMap<String, String> = proof
            .manifest
            .entries()
            .iter()
            .filter_map(|e| match e {
                ManifestEntry::File {
                    path,
                    hash: Some(hash),
                    ..
                } => Some((path.clone(), hash.clone())),
                _ => None,
            })
            .collect();
        let known = crate::reclaim::delete::Known::from_walk(&proof.walked, &hashes)
            .selected(diff.remove.clone(), diff.keep_dirs.clone());
        let tree = self.open_tree()?;
        let removed = crate::reclaim::delete::remove_known(&tree, &known, &mut |n| {
            if n == 1 {
                crash_point("ws-recycle:mid-clear");
            }
        });
        // Every directory a removal touched is synced, in every mode, before
        // the next phase is recorded: an unlink a power loss undid would
        // otherwise come back under a record that says it is gone.
        let synced = sync_dirs(&tree, diff.remove.iter().map(String::as_str));
        let removed = removed.map_err(|err| self.stopped(err))?;
        synced?;
        self.counts.removed += removed.files + removed.dirs;
        self.timings.push(("clear", ms(t)));
        Ok(())
    }

    /// A stop in the middle: say exactly what is where.
    fn stopped(&self, err: CheckpointError) -> CheckpointError {
        let name = &self.new.name;
        let code = if err.code == "ws/changed-after-verify" {
            "ws/recycle-changed-after-proof"
        } else {
            err.code
        };
        refusal(
            code,
            format!(
                "{}. The recycle of {} into `{name}` stopped here, at phase {}: nothing that \
                 is not proven saved was removed, and the file named is kept as it is. The \
                 previous agent's work is in rescue {} (`ckpt ws new {name} --abandon` keeps \
                 it restorable). Move what you want to keep out of the tree, then `ckpt ws new \
                 {name} --continue` (before files are placed, it saves anything new into the \
                 rescue first)",
                err.message,
                self.tree_path.display(),
                self.info().phase,
                self.info().rescue_tip().map_or("?", short),
            ),
            JsonObject::from([(
                "path",
                err.detail.get("path").cloned().unwrap_or(JsonValue::Null),
            )]),
        )
    }

    // ---- placing -----------------------------------------------------

    /// Move every staged file into the tree, without replacing anything.
    fn place(&mut self) -> Result<(), CheckpointError> {
        let t = Instant::now();
        let parent = PlatformRootedDir::open(&self.parent_path())?;
        let tree = self.open_tree()?;
        let sname = self.staging_name();
        let tname = self.tree_name();
        if sname.is_empty() {
            return Err(fail(
                "ws/recycle-staging",
                "the record names no staging directory of this recycle beside the tree",
            ));
        }
        // The name the renames go through must lead to the tree this
        // recycle began on (looked at again after them).
        let want = self.info().dir_identity.clone();
        let same_tree = |parent: &PlatformRootedDir| {
            parent
                .open_child_root(&tname)
                .map(|t| crate::reclaim::identity_text(t.identity()))
                .ok()
                == Some(want.clone())
        };
        if !same_tree(&parent) {
            return Err(fail(
                "ws/recycle-tree-changed",
                format!(
                    "{} no longer leads to the tree this recycle began on; nothing was placed",
                    self.tree_path.display()
                ),
            ));
        }
        // What is left to place: every entry of the commit the tree does not
        // hold (the clearing removed every other version of these paths).
        let need: Vec<ManifestEntry> = self
            .checkout
            .entries()
            .iter()
            .filter(|e| matches!(tree.metadata(e.path()), Ok(None) | Err(_)))
            .cloned()
            .collect();
        // The staged copies were never synced: each is checked (kind, bits,
        // bytes) before it may be placed, and any that is missing, torn or
        // wrong is written again from the store first. Nothing unverified
        // reaches the tree.
        let container = match parent.metadata(&sname)? {
            Some(_) => parent.open_child_root(&sname)?,
            None if need.is_empty() => {
                return self.finish_place(&parent, &tree, &sname, &same_tree, BTreeSet::new(), t)
            }
            None => {
                let made = parent.create_child_root_exclusive(&sname)?;
                parent.chmod_dir(&sname, 0o700)?;
                made
            }
        };
        let files_dir = match container.metadata("files")? {
            Some(meta) if meta.kind == EntryKind::Dir => Some(container.open_child_root("files")?),
            _ => None,
        };
        let mut sources: Vec<(ManifestEntry, String, StagedId)> = Vec::new();
        let mut redo: Vec<ManifestEntry> = Vec::new();
        for entry in need {
            match files_dir
                .as_ref()
                .and_then(|d| Self::staged_is(d, entry.path(), &entry))
            {
                Some(id) => sources.push((entry, "files".to_string(), id)),
                None => redo.push(entry),
            }
        }
        if !redo.is_empty() {
            // A bad copy is this run's own private bytes, never public: it
            // goes, one entry at a time.
            if let Some(dir) = &files_dir {
                for entry in &redo {
                    if let Ok(Some(meta)) = dir.metadata(entry.path()) {
                        if meta.kind != EntryKind::Dir {
                            dir.remove_entry(entry.path())?;
                        }
                    }
                }
            }
            let refill = format!("refill-{}", crate::create::new_hex(4)?);
            self.write_staged(&container, &refill, &redo)?;
            let rdir = container.open_child_root(&refill)?;
            for entry in redo {
                let id = Self::staged_is(&rdir, entry.path(), &entry).ok_or_else(|| {
                    fail(
                        "ws/recycle-staging",
                        format!(
                            "{} could not be staged again whole; nothing more was placed",
                            entry.path()
                        ),
                    )
                })?;
                sources.push((entry, refill.clone(), id));
            }
            self.notes.push(
                "staged files that were missing or not whole were written again from the store \
                 before they were placed"
                    .to_string(),
            );
        }
        drop(files_dir);
        // Durable before its name is in the tree (not under `--no-sync`): a
        // name the tree holds then always has its bytes, whatever a power
        // loss undoes (review round 3, finding 1).
        if self.durable {
            let t = Instant::now();
            let staged: Vec<String> = sources
                .iter()
                .filter(|(entry, _, _)| matches!(entry, ManifestEntry::File { .. }))
                .map(|(entry, dir, _)| format!("{dir}/{}", entry.path()))
                .collect();
            self.counts.synced += Self::sync_files(&container, &staged)?;
            self.timings.push(("sync", ms(t)));
        }
        drop(container);
        sources.sort_by(|a, b| a.0.path().cmp(b.0.path()));
        let mut touched: BTreeSet<String> = BTreeSet::new();
        let mut first = true;
        for (entry, dir, (inode, mtime, ctime)) in &sources {
            let rel = entry.path().to_string();
            let up = rel.rsplit_once('/').map(|(u, _)| u.to_string());
            if let Some(up) = &up {
                tree.ensure_dir_all(up).map_err(|err| {
                    self.stopped(refusal(
                        "ws/recycle-path-taken",
                        format!(
                            "{up} could not be made a directory in the tree ({}): something \
                             took its place after the tree was cleared",
                            err.message
                        ),
                        JsonObject::from([("path", JsonValue::from(up.as_str()))]),
                    ))
                })?;
                let mut at = up.as_str();
                touched.insert(at.to_string());
                while let Some((above, _)) = at.rsplit_once('/') {
                    touched.insert(above.to_string());
                    at = above;
                }
            }
            touched.insert(String::new());
            let from = format!("{sname}/{dir}/{rel}");
            // Still the very file that was checked (a rewrite in place since
            // moves its ctime, whatever it does to the mtime): else nothing
            // more is placed, and the next run checks it again.
            if inode.is_some() {
                let now = parent.metadata(&from)?.and_then(|m| m.facts);
                if now.map(|f| (f.inode, f.mtime_ns, f.ctime_ns)) != Some((*inode, *mtime, *ctime))
                {
                    return Err(fail(
                        "ws/recycle-staging",
                        format!(
                            "the staged {rel} changed after it was checked; nothing more was \
                             placed: `--continue` checks it again"
                        ),
                    ));
                }
            }
            if let Err(err) = parent.rename_noreplace(&from, &format!("{tname}/{rel}")) {
                return Err(self.stopped(refusal(
                    "ws/recycle-path-taken",
                    format!(
                        "{rel} could not be placed ({}): {}",
                        err.message,
                        if tree.metadata(&rel).ok().flatten().is_some() {
                            "something took that name after the tree was cleared; it is kept, \
                             and the commit's file waits in the staging directory"
                        } else {
                            "the commit's file waits in the staging directory"
                        }
                    ),
                    JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
                )));
            }
            if first {
                first = false;
                crash_point("ws-recycle:mid-place");
            }
            if let (Some(ino), Ok(Some(meta))) = (inode, tree.metadata(&rel)) {
                if let Some(facts) = meta.facts {
                    if let (true, Some(ctime)) = (
                        facts.inode == Some(*ino) && facts.mtime_ns == *mtime,
                        facts.ctime_ns,
                    ) {
                        self.placed
                            .insert(rel.clone(), (*ino, meta.len, *mtime, ctime));
                    }
                }
            }
            self.counts.written += 1;
        }
        self.finish_place(&parent, &tree, &sname, &same_tree, touched, t)
    }

    /// The rest of [`Self::place`]: the gitlinks' directories, the syncs of
    /// every directory touched, the tree's identity again, and the emptied
    /// staging container (only `rmdir`).
    fn finish_place(
        &mut self,
        parent: &PlatformRootedDir,
        tree: &PlatformRootedDir,
        sname: &str,
        same_tree: &dyn Fn(&PlatformRootedDir) -> bool,
        mut touched: BTreeSet<String>,
        t: Instant,
    ) -> Result<(), CheckpointError> {
        // Gitlinks: the empty directory git makes for each.
        for gitlink in &self.git_tree.gitlinks {
            tree.ensure_dir_all(gitlink)?;
            touched.insert(
                gitlink
                    .rsplit_once('/')
                    .map(|(u, _)| u.to_string())
                    .unwrap_or_default(),
            );
        }
        for dir in &touched {
            tree.sync_directory(dir)?;
        }
        if !same_tree(parent) {
            return Err(fail(
                "ws/recycle-tree-changed",
                format!(
                    "{} was replaced while files were placed into it; look at it before going on",
                    self.tree_path.display()
                ),
            ));
        }
        // The staging container is empty of files now: only `rmdir`.
        if parent.metadata(sname)?.is_some() {
            let container = parent.open_child_root(sname)?;
            let mut listed: Vec<(String, bool)> = Vec::new();
            list_files(&container, "", &mut listed)?;
            let mut dirs: Vec<&String> =
                listed.iter().filter(|(_, d)| *d).map(|(p, _)| p).collect();
            dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
            for dir in dirs {
                let _ = container.remove_empty_dir(dir);
            }
            drop(container);
            if parent.remove_empty_dir(sname).is_err() {
                self.notes.push(self.staging_left_note());
            }
        }
        parent.sync_directory("")?;
        self.timings.push(("place", ms(t)));
        Ok(())
    }

    // ---- verify, index, git ------------------------------------------

    /// Walk the tree once more: it must hold exactly the new commit's
    /// entries (outside what `.ckptignore` names), each shown to be the
    /// commit's by its proof stamp, by the inode this run placed, or by its
    /// content. Returns the index those stats make.
    fn verify(&mut self) -> Result<Vec<index::IndexEntry>, CheckpointError> {
        let t = Instant::now();
        let tree = self.open_tree()?;
        let policy = Policy {
            ignore: self.policy.ignore.clone(),
            boundary: Boundary::new(&self.tree_path).with_store_root(&self.store),
        };
        let walked = observe_files(&tree, &policy)?;
        if let Some(first) = walked.cannot_tell.first() {
            return Err(fail(
                "ws/cannot-tell",
                format!(
                    "{} path(s) of the tree could not be read, first {} ({}); the index is not \
                     written",
                    walked.cannot_tell.len(),
                    first.path,
                    first.code
                ),
            ));
        }
        // The carried-forward roots must be ones git ignores under the new
        // commit's rules (its .gitignore files are in place now), or `git
        // status` would show them.
        let roots: Vec<String> = walked
            .ignored_roots
            .iter()
            .map(|r| r.path.clone())
            .collect();
        if !roots.is_empty() {
            let mut args = vec![
                "ls-files",
                "--others",
                "--exclude-standard",
                "--directory",
                "--no-empty-directory",
                "--",
            ];
            args.extend(roots.iter().map(String::as_str));
            let out = git_run(&self.tree_path, &args).map_err(|e| {
                fail(
                    "ws/cannot-tell",
                    format!(
                        "git could not say whether the carried output is ignored: {}",
                        e.reason()
                    ),
                )
            })?;
            let shown = crate::create::git_text(out);
            if !shown.is_empty() {
                return Err(fail(
                    "ws/recycle-root-not-ignored",
                    format!(
                        "the new commit's .gitignore rules do not ignore the carried build output \
                         ({}), so `git status` would show it; git was not switched. Add it to \
                         {} and `ckpt ws new {} --continue`, or `--abandon`",
                        shown.lines().collect::<Vec<_>>().join(", "),
                        Path::new(&self.info().common_dir)
                            .join("info/exclude")
                            .display(),
                        self.new.name
                    ),
                ));
            }
        }
        let want: BTreeMap<&str, &ManifestEntry> = self
            .checkout
            .entries()
            .iter()
            .map(|e| (e.path(), e))
            .collect();
        let rows: HashMap<&str, (u32, Oid)> = self
            .git_tree
            .rows
            .iter()
            .map(|r| (r.path.as_str(), (r.mode, r.oid)))
            .collect();
        let present: HashSet<&str> = walked.entries.iter().map(|e| e.path.as_str()).collect();
        if let Some(extra) = walked
            .entries
            .iter()
            .find(|e| !want.contains_key(e.path.as_str()))
        {
            return Err(self.stopped(refusal(
                "ws/changed-after-verify",
                format!(
                    "{} is in the tree but neither in the rescue nor in the new commit (it was \
                     written after the tree was proven)",
                    extra.path
                ),
                JsonObject::from([("path", JsonValue::from(extra.path.as_str()))]),
            )));
        }
        if let Some(missing) = want.keys().find(|p| !present.contains(**p)) {
            return Err(self.stopped(refusal(
                "ws/changed-after-verify",
                format!("{missing} of the new commit is not in the tree (it was removed after it was placed)"),
                JsonObject::from([("path", JsonValue::from(*missing))]),
            )));
        }
        let proof_stamps = self.proof.as_ref().map(|p| &p.stamps);
        // The stat cache's racy rule: a stamp whose newest time is within the
        // margin of the proof walk's start may hide a write in the same
        // clock tick, so such a file is read again rather than trusted.
        let racy_from = self.proof.as_ref().map_or(i128::MIN, |p| {
            p.walked.started_at_ns
                - checkpoint_capture::stat_cache::DEFAULT_RACY_MARGIN.as_nanos() as i128
        });
        let mut entries = Vec::with_capacity(want.len() + self.git_tree.gitlinks.len());
        let mut kept = 0u64;
        for (path, entry) in &want {
            let (mode, oid) = rows.get(path).copied().ok_or_else(|| {
                fail(
                    "ws/recycle-index",
                    format!("{path} is not in the commit's tree"),
                )
            })?;
            let full = self.tree_path.join(path);
            let meta = std::fs::symlink_metadata(&full).map_err(|e| {
                fail(
                    "ws/recycle-index",
                    format!("{path} could not be read back: {e}"),
                )
            })?;
            let trusted = match entry {
                ManifestEntry::Link { target, .. } => {
                    meta.file_type().is_symlink()
                        && std::fs::read_link(&full)
                            .is_ok_and(|t| t.to_string_lossy() == target.as_str())
                }
                ManifestEntry::File { .. } => {
                    let by_stamp = proof_stamps
                        .and_then(|s| s.get(*path))
                        .is_some_and(|stamp| {
                            stamp.newest_ns() < racy_from
                                && StatStamp::of(&meta).as_ref() == Some(stamp)
                        });
                    let by_place =
                        self.placed
                            .get(*path)
                            .is_some_and(|(ino, size, mtime, ctime)| {
                                same_inode(&meta, *ino, *size, *mtime, *ctime)
                            });
                    by_stamp || by_place || {
                        self.counts.rehashed += 1;
                        content_is(&tree, path, entry, &meta)
                    }
                }
            };
            if !trusted {
                // Wrong bytes are kept where they are and named, in every
                // mode: nothing can tell an edit from a torn copy (review
                // round 4, finding 1).
                let hint = if self.info().no_sync {
                    "; this recycle ran with --no-sync, so it may be a file a power loss tore, \
                     or an edit: nothing tells them apart, and it is in no rescue. Copy it out \
                     first; then delete it and `--continue` writes the commit's file again"
                } else {
                    ""
                };
                return Err(self.stopped(refusal(
                    "ws/changed-after-verify",
                    format!(
                        "{path} is not the new commit's file (it changed after it was proven or \
                         placed){hint}"
                    ),
                    JsonObject::from([("path", JsonValue::from(*path))]),
                )));
            }
            if !self.placed.contains_key(*path) {
                kept += 1;
            }
            entries.push(index::IndexEntry {
                path: path.as_bytes().to_vec(),
                mode,
                oid: oid.0,
                stat: entry_stat(&meta),
            });
        }
        for (gitlink, oid) in &self.git_tree.gitlink_oids {
            let meta = std::fs::symlink_metadata(self.tree_path.join(gitlink));
            if !meta.is_ok_and(|m| m.is_dir()) {
                return Err(fail(
                    "ws/recycle-index",
                    format!("the submodule directory {gitlink} is missing"),
                ));
            }
            entries.push(index::IndexEntry {
                path: gitlink.as_bytes().to_vec(),
                mode: MODE_GITLINK,
                oid: oid.0,
                stat: index::EntryStat::default(),
            });
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        if self.counts.kept == 0 {
            self.counts.kept = kept;
        }
        self.timings.push(("verify", ms(t)));
        Ok(entries)
    }

    /// The new branch (made at the commit, never moving a ref that exists),
    /// the index, and HEAD.
    fn switch_git(&mut self, entries: &[index::IndexEntry]) -> Result<GitOutcome, CheckpointError> {
        let t = Instant::now();
        let info = self.info().clone();
        let common = PathBuf::from(&info.common_dir);
        let tree = self.tree_path.clone();
        let admin = registration_of(&tree.join(".git"), &common).ok_or_else(|| {
            fail(
                "ws/recycle-git-lost",
                format!(
                    "{} is no longer a registered worktree of {}; its files are the new \
                     commit's, but git cannot be switched. `ckpt ws new {} --abandon` lets go \
                     of it",
                    tree.display(),
                    common.display(),
                    self.new.name
                ),
            )
        })?;
        let message = format!("ckpt ws new --recycle: {}", self.new.name);
        // Has this operation already moved HEAD? Judged from git itself: HEAD
        // is the symbolic ref of the new branch, or (detached) the record says
        // the move was begun and HEAD is the commit.
        let symbolic = git_run(&tree, &["symbolic-ref", "-q", "HEAD"])
            .map(crate::create::git_text)
            .ok();
        let head_now = git_run(&tree, &["rev-parse", "--verify", "--quiet", "HEAD"])
            .map(crate::create::git_text)
            .ok();
        let moved = match &info.branch {
            Some(branch) => symbolic.as_deref() == Some(format!("refs/heads/{branch}").as_str()),
            None => {
                info.git_step.as_deref() == Some(GIT_HEAD_MOVED)
                    && symbolic.is_none()
                    && head_now.as_deref() == Some(info.commit.as_str())
            }
        };
        if !moved {
            self.last_git_look(&tree, symbolic.as_deref(), head_now.as_deref())?;
        }
        if let (Some(branch), true) = (&info.branch, info.new_branch) {
            let full = format!("refs/heads/{branch}");
            let ours = info.git_step.is_some();
            // A branch checked out in another worktree is never taken.
            if let Some(other) = checked_out_elsewhere(&common, &full, &tree) {
                return Err(fail(
                    "ws/recycle-branch-taken",
                    format!(
                        "branch {branch} is checked out in another worktree ({other}); git was \
                         not switched. `ckpt ws new {} --abandon` lets go of the tree",
                        self.new.name
                    ),
                ));
            }
            match git_run(&common, &["rev-parse", "--verify", "--quiet", &full]) {
                Ok(out) if ours && crate::create::git_text(out.clone()) == info.commit => {}
                Ok(out) if ours => {
                    // This recycle's branch, moved on since it stopped:
                    // commits were made on it. They are kept; nothing is
                    // switched over them.
                    return Err(fail(
                        "ws/recycle-branch-moved",
                        format!(
                            "branch {branch}, which this recycle made at {}, is now at {}: \
                             commits were made on it since the recycle stopped. They are kept \
                             and git was not switched further. Keep working there (the tree is \
                             not a registered workspace until this finishes), or `ckpt ws new {} \
                             --abandon` to let go of it with the branch and the commits as they \
                             are",
                            short(&info.commit),
                            short(&crate::create::git_text(out)),
                            self.new.name
                        ),
                    ));
                }
                Ok(_) => {
                    return Err(fail(
                        "ws/recycle-branch-taken",
                        format!(
                            "a branch {branch} exists that this recycle did not make (it was \
                             made after the recycle looked); it was left alone and git was not \
                             switched. Pick another name for one of them: `ckpt ws new {} \
                             --abandon` lets go of this recycle (the tree keeps the files of {})",
                            self.new.name,
                            short(&info.commit)
                        ),
                    ))
                }
                Err(_) => {
                    // Recorded first: a resume then knows a branch at the
                    // commit is this operation's own.
                    self.set_git_step(GIT_BRANCH_MADE)?;
                    let created = format!("branch: Created from {}", info.commit);
                    ref_writing(
                        &common,
                        &["update-ref", "-m", &created, &full, &info.commit, ""],
                    )
                    .map_err(|e| {
                        fail(
                            "ws/recycle-git-failed",
                            format!("git could not make branch {branch}: {}", e.reason()),
                        )
                    })?;
                }
            }
        }
        if moved {
            // HEAD was moved by an earlier run of this operation, and the
            // index may still be the old one. Whatever it is, it must hold
            // nothing staged: it must be exactly the new commit's tree (this
            // run's index, written already) or exactly the old commit's (not
            // written yet); anything else was staged since and would be lost
            // when the index is replaced (review round 2, finding 2). HEAD is
            // left first and the index second, so a crash between them is
            // this case.
            let same_as = |rev: &str| {
                git_run(&tree, &["diff-index", "--cached", "--quiet", rev, "--"]).is_ok()
            };
            let old_head = info.git.as_ref().and_then(|g| g.head.clone());
            let clean = same_as(&info.commit) || old_head.as_deref().is_some_and(same_as);
            if !clean {
                return Err(fail(
                    "ws/recycle-staged",
                    format!(
                        "the index of {} holds changes staged after the recycle stopped (it is \
                         neither the old commit's nor the new one's); it would be replaced, so \
                         nothing was changed. Commit them (or stash them: `git stash`), then \
                         `--continue`",
                        tree.display()
                    ),
                ));
            }
            if let crate::reclaim::VcsReclaim::Git(facts) = crate::reclaim::vcs::probe(&tree) {
                if let Some(kind) = facts.in_progress {
                    return Err(fail(
                        "ws/vcs-in-progress",
                        format!(
                            "a {kind} was started in {} after the recycle stopped; finish or \
                             abort it, then `--continue`",
                            tree.display()
                        ),
                    ));
                }
            }
        }
        if !moved {
            self.set_git_step(GIT_HEAD_MOVED)?;
        }
        let head = match &info.branch {
            Some(branch) => ref_writing(
                &tree,
                &[
                    "symbolic-ref",
                    "-m",
                    &message,
                    "HEAD",
                    &format!("refs/heads/{branch}"),
                ],
            ),
            None => ref_writing(
                &tree,
                &[
                    "update-ref",
                    "--no-deref",
                    "-m",
                    &message,
                    "HEAD",
                    &info.commit,
                ],
            ),
        };
        head.map_err(|e| {
            fail(
                "ws/recycle-git-failed",
                format!("git could not point HEAD at the new commit: {}", e.reason()),
            )
        })?;
        crash_point("ws-recycle:head-moved-index-unwritten");
        let bytes = index::encode(entries)?;
        replace_index(&admin, &bytes).map_err(|e| {
            fail(
                "ws/recycle-git-failed",
                format!(
                    "the index of {} could not be written ({e}); another git may be running \
                     there (or one that stopped left {}): `--continue` when it is done",
                    tree.display(),
                    admin.join("index.lock").display()
                ),
            )
        })?;
        crate::registry::exclude_marker_from_git(&tree);
        self.timings.push(("git", ms(t)));
        Ok(GitOutcome {
            kind: "attached",
            detail: format!(
                "{} {} at {}; the previous branch {} is untouched",
                tree.display(),
                match &info.branch {
                    Some(b) => format!("is on new branch {b}"),
                    None => "is detached".to_string(),
                },
                short(&info.commit),
                info.git
                    .as_ref()
                    .and_then(|g| g.branch.clone())
                    .unwrap_or_else(|| "(none: it was detached)".to_string())
            ),
            commands: Vec::new(),
        })
    }

    /// Make the bytes of every file at `paths` (relative to `dir`) durable:
    /// writeback is started for all of them first, then each is opened,
    /// `fdatasync`ed and closed by one of a few threads, so no more than that
    /// many are open at once. Any file that cannot be opened or synced is an
    /// error (`ws/recycle-not-durable`), never skipped (review round 3,
    /// finding 2). Never a filesystem-wide sync, which waits for every dirty
    /// page of the disk, other processes' builds included. Measured on 544
    /// files (round 2): one at a time 1.7-2.2 s; 8 threads 0.9 s (1.05 s right
    /// after a build); writeback started first, then 8 threads, 0.25-0.54 s
    /// (0.26 s right after a build). Returns how many were synced.
    fn sync_files(dir: &PlatformRootedDir, paths: &[String]) -> Result<u64, CheckpointError> {
        const THREADS: usize = 8;
        let not_durable = |rel: &str, why: String| {
            fail(
                "ws/recycle-not-durable",
                format!(
                    "{rel} could not be made durable ({why}); nothing more was placed and git \
                     was not switched: `--continue` tries again"
                ),
            )
        };
        let open = |rel: &str| -> Result<std::fs::File, CheckpointError> {
            dir.open_regular_file(rel)
                .map_err(|e| not_durable(rel, e.message))?
                .ok_or_else(|| not_durable(rel, "it is not there".to_string()))
        };
        for rel in paths {
            checkpoint_fs::start_writeback(&open(rel)?);
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let failed: std::sync::Mutex<Option<CheckpointError>> = std::sync::Mutex::new(None);
        let synced = std::sync::atomic::AtomicU64::new(0);
        std::thread::scope(|scope| {
            for _ in 0..THREADS.min(paths.len()) {
                scope.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(rel) = paths.get(i) else { break };
                    let done = open(rel).and_then(|file| {
                        file.sync_data()
                            .map_err(|e| not_durable(rel, e.to_string()))
                    });
                    match done {
                        Ok(()) => {
                            synced.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        Err(err) => {
                            let mut slot = failed.lock().unwrap_or_else(|p| p.into_inner());
                            slot.get_or_insert(err);
                            break;
                        }
                    }
                });
            }
        });
        if let Some(err) = failed.into_inner().unwrap_or_else(|p| p.into_inner()) {
            return Err(err);
        }
        Ok(synced.into_inner())
    }

    /// The checks that also run when git is switched, made right before the
    /// first removal: the tree is still a registered worktree of the
    /// repository, git is where the recycle saw it (HEAD, nothing staged, no
    /// detached commit, no operation in progress), and the carried roots
    /// are real directories the new commit's rules ignore.
    fn before_clearing(&self) -> Result<(), CheckpointError> {
        let info = self.info();
        let common = PathBuf::from(&info.common_dir);
        if registration_of(&self.tree_path.join(".git"), &common).is_none() {
            return Err(fail(
                "ws/recycle-not-linked",
                format!(
                    "{} is no longer a registered worktree of {}; nothing was removed",
                    self.tree_path.display(),
                    common.display()
                ),
            ));
        }
        let symbolic = git_run(&self.tree_path, &["symbolic-ref", "-q", "HEAD"])
            .map(crate::create::git_text)
            .ok();
        let head_now = git_run(
            &self.tree_path,
            &["rev-parse", "--verify", "--quiet", "HEAD"],
        )
        .map(crate::create::git_text)
        .ok();
        self.last_git_look(&self.tree_path, symbolic.as_deref(), head_now.as_deref())?;
        // The new branch, as `ws new` judged it at plan time, asked again
        // (review round 3, finding 6): not made meanwhile, nothing above or
        // below it, checked out nowhere.
        // Before the clearing record a refusal undoes the records, so the
        // recycle is simply run again; in a resumed clearing the run is part
        // way and its flags are fixed (review round 4, finding 4).
        let part_way = info.phase == RECYCLE_CLEARING;
        let again = if part_way {
            format!("`ckpt ws new {} --continue`", self.new.name)
        } else {
            "run the recycle again".to_string()
        };
        if let (Some(branch), true, None) = (&info.branch, info.new_branch, &info.git_step) {
            crate::create::check_new_branch(&common, branch).map_err(|err| {
                if !part_way {
                    return err;
                }
                refusal(
                    err.code,
                    format!(
                        "{} (this resumed recycle keeps the branch it was started with: \
                         --continue takes no --branch or --detach). Nothing more was changed. \
                         Resolve that branch and `ckpt ws new {} --continue`, or `ckpt ws new {} \
                         --abandon` and recycle again with another --branch",
                        err.message, self.new.name, self.new.name
                    ),
                    err.detail.clone(),
                )
            })?;
        }
        // A lock git left (or a git running there now) would stop the
        // switch after the tree is converted: met here instead (finding 7).
        if let Some(admin) = registration_of(&self.tree_path.join(".git"), &common) {
            let mut locks = vec![admin.join("index.lock"), admin.join("HEAD.lock")];
            if let Some(branch) = &info.branch {
                locks.push(common.join(format!("refs/heads/{branch}.lock")));
            }
            if let Some(lock) = locks.iter().find(|l| std::fs::symlink_metadata(l).is_ok()) {
                return Err(fail(
                    "ws/recycle-git-locked",
                    format!(
                        "{} exists: a git is working in {} now, or one that stopped left it. \
                         Nothing {}was changed. If no git process is running there (`ps`, `lsof \
                         {}`), it is stale: remove it and {again}",
                        lock.display(),
                        self.tree_path.display(),
                        if part_way { "more " } else { "" },
                        q(&lock.to_string_lossy())
                    ),
                ));
            }
        }
        let roots: Vec<String> = self
            .proof
            .as_ref()
            .map(|p| {
                p.walked
                    .ignored_roots
                    .iter()
                    .map(|r| r.path.clone())
                    .collect()
            })
            .unwrap_or_default();
        carried_roots_check(&self.tree_path, &common, &info.commit, &roots, &self.store)
    }

    /// Record how far switching git got (before the step it names).
    fn set_git_step(&mut self, step: &str) -> Result<(), CheckpointError> {
        let step = step.to_string();
        self.update_old(|r| {
            if let Some(info) = r.recycle.as_mut() {
                info.git_step = Some(step.clone());
            }
            Ok(())
        })
    }

    /// The last look at what lives only in the worktree's git state, right
    /// before HEAD moves and the index is replaced: HEAD must be where the
    /// recycle saw it (a commit, a checkout or a reset since refuses, with
    /// everything kept), with nothing staged, no commit only a detached HEAD
    /// holds, and no operation in progress.
    fn last_git_look(
        &self,
        tree: &Path,
        symbolic: Option<&str>,
        head_now: Option<&str>,
    ) -> Result<(), CheckpointError> {
        let info = self.info();
        let old = info.git.as_ref();
        let old_head = old.and_then(|g| g.head.as_deref());
        let old_ref = old
            .and_then(|g| g.branch.as_deref())
            .map(|b| format!("refs/heads/{b}"));
        if head_now != old_head || symbolic.map(str::to_string) != old_ref {
            return Err(fail(
                "ws/recycle-head-moved",
                format!(
                    "HEAD of {} moved after the recycle looked (it was {} {}, it is {} {}): a \
                     commit, checkout or reset was made there. Git was not switched and nothing \
                     of it was changed; `ckpt ws new {} --abandon` lets go of the tree with \
                     everything in it",
                    tree.display(),
                    old_ref.as_deref().unwrap_or("detached at"),
                    old_head.map_or("?", short),
                    symbolic.unwrap_or("detached at"),
                    head_now.map_or("?", short),
                    self.new.name
                ),
            ));
        }
        staged_check(tree)?;
        match crate::reclaim::vcs::probe(tree) {
            crate::reclaim::VcsReclaim::Git(facts) => {
                if facts.detached && facts.unheld_head > 0 {
                    return Err(fail(
                        "ws/detached-commits",
                        format!(
                            "HEAD of {} is detached with {} commit(s) that no branch, tag or \
                             remote holds; moving HEAD would strand them. Make a branch for them \
                             (`git -C {} branch <name>`), then `--continue`",
                            tree.display(),
                            facts.unheld_head,
                            q(&tree.to_string_lossy())
                        ),
                    ));
                }
                if let Some(kind) = facts.in_progress {
                    return Err(fail(
                        "ws/vcs-in-progress",
                        format!(
                            "a {kind} was started in {} after the recycle looked; finish or \
                             abort it, then `--continue`",
                            tree.display()
                        ),
                    ));
                }
                Ok(())
            }
            _ => Err(fail(
                "ws/cannot-tell",
                format!(
                    "the git state of {} could not be read for the last look before it is \
                     switched",
                    tree.display()
                ),
            )),
        }
    }

    /// The tree's marker names the new workspace (the last change to it).
    fn mark(&self) -> Result<(), CheckpointError> {
        let tree = self.open_tree()?;
        let bytes = self
            .registry
            .marker_bytes(&self.new.workspace_id, &self.info().marker_nonce)?;
        tree.durable_write(MARKER_FILE, &bytes, PublishOptions::DURABLE)?;
        Ok(())
    }

    fn marked(&self) -> bool {
        PlatformRootedDir::open(&self.tree_path)
            .ok()
            .and_then(|t| read_marker_at(&t).ok().flatten())
            .is_some_and(|m| {
                m.workspace_id == self.new.workspace_id
                    && self
                        .old
                        .recycle
                        .as_ref()
                        .is_some_and(|i| i.marker_nonce == m.marker_nonce)
            })
    }

    /// The old record becomes `recycled` (its rescue stamped first, as a
    /// reclaimed one's), then the new one `ready`.
    fn finish(&mut self) -> Result<(), CheckpointError> {
        if self.old.state == STATE_RECYCLING {
            let head = self.head();
            let id = self.old.workspace_id.clone();
            self.registry.with_store_lock("ws-recycle", || {
                let publisher = Publisher::open(&self.store)?;
                HeadStore::new(&publisher).stamp_workspace_rescue(&head, &id)?;
                Ok(())
            })?;
            let now = now_iso();
            let store = self.store.clone();
            let counts = self.counts;
            let op = self.info().op.clone();
            let (record, ()) = self.registry.update("ws-recycle", &id, |r| {
                if r.state != STATE_RECYCLING || r.recycle.as_ref().map(|i| &i.op) != Some(&op) {
                    return Err(fail(
                        "ws/busy",
                        "the recycling record changed under this run",
                    ));
                }
                let info = r.recycle.as_mut().expect("checked above");
                info.phase = RECYCLE_DONE.to_string();
                info.finished_at = Some(now.clone());
                info.removed = counts.removed.max(info.removed);
                info.written = counts.written.max(info.written);
                info.kept = counts.kept.max(info.kept);
                r.reclaim = Some(reclaim_info(info, &store, &now, &r.path));
                r.rescue_head = Some(head.clone());
                r.state = STATE_RECYCLED.to_string();
                r.session = None;
                r.last_seen_at = now.clone();
                Ok(())
            })?;
            self.old = record;
        }
        crash_point("ws-recycle:old-recycled-new-unready");
        let op = self
            .new
            .create
            .as_ref()
            .map(|c| c.op.clone())
            .unwrap_or_default();
        let policy = crate::policy::effective_hash(&self.tree_path, &self.store);
        let now = now_iso();
        let (record, ()) = self
            .registry
            .update("ws-recycle", &self.new.workspace_id, |r| {
                if r.state != STATE_CREATING || r.create.as_ref().map(|c| &c.op) != Some(&op) {
                    return Err(fail(
                        "ws/busy",
                        "the new workspace's record changed under this run",
                    ));
                }
                r.state = STATE_READY.to_string();
                r.policy_hash = policy.clone();
                r.last_seen_at = now.clone();
                if let Some(c) = r.create.as_mut() {
                    c.phase = CREATE_DONE.to_string();
                    c.finished_at = Some(now.clone());
                    c.staging = None;
                }
                Ok(())
            })?;
        self.new = record;
        Ok(())
    }

    /// From the recorded phase to the end.
    fn drive(&mut self, resumed: bool) -> Result<GitOutcome, CheckpointError> {
        let mut phase = self.info().phase.clone();
        let mut scanned = false;
        if phase == RECYCLE_INTENT || phase == RECYCLE_CLEARING {
            if resumed {
                staged_check(&self.tree_path)?;
                if phase == RECYCLE_INTENT {
                    self.prove_intent_again()?;
                } else {
                    self.prove_resumed()?;
                }
            }
            let diff = self.diff()?;
            self.stage(&diff)?;
            if phase == RECYCLE_INTENT {
                crash_point("ws-recycle:staged-tree-untouched");
            }
            checkpoint_store::seam::pause_point("ws-recycle:staged-before-last-checks");
            // The last things before the first removal, on a first run and a
            // resumed one alike (review round 3, findings 5 and 11): every
            // check that could refuse later (git, the new branch, locks, the
            // carried roots) and the holder scan. A refusal here comes while
            // the record is still before the clearing, so it is undone as
            // every earlier refusal is.
            self.before_clearing()?;
            let t = Instant::now();
            holders_check(&self.tree_path, self.sudo_scan)?;
            self.timings.push(("holders", ms(t)));
            scanned = true;
            if phase == RECYCLE_INTENT {
                // From this record on, files may have been removed.
                self.set_phase(RECYCLE_CLEARING)?;
                crash_point("ws-recycle:clearing-recorded");
            }
            self.clear(&diff)?;
            self.counts.kept = diff.keep.len() as u64;
            self.counts.written = 0;
            self.set_phase(RECYCLE_PLACING)?;
            crash_point("ws-recycle:cleared-unplaced");
            phase = RECYCLE_PLACING.to_string();
        }
        if phase == RECYCLE_PLACING || phase == RECYCLE_ATTACHING {
            // A resume past the clearing touches the tree again (placing,
            // the index, HEAD): nothing may be using it (review round 4,
            // finding 5a). A refusal changes nothing; the record stays.
            if resumed && !scanned {
                let t = Instant::now();
                holders_check(&self.tree_path, self.sudo_scan).map_err(|err| {
                    refusal(
                        err.code,
                        format!(
                            "{}. Nothing more was changed; the recycle is part way (files were \
                             removed), so once that is resolved `ckpt ws new {} --continue`",
                            err.message, self.new.name
                        ),
                        err.detail.clone(),
                    )
                })?;
                self.timings.push(("holders", ms(t)));
            }
            // A file a power loss sent back to the staging directory is
            // placed again, whatever phase the record says.
            self.place()?;
            if phase == RECYCLE_PLACING {
                self.set_phase(RECYCLE_ATTACHING)?;
                crash_point("ws-recycle:placed-git-unswitched");
            }
        }
        let git = if self.marked() {
            GitOutcome {
                kind: "attached",
                detail: "git was switched by an earlier run".to_string(),
                commands: Vec::new(),
            }
        } else {
            let entries = self.verify()?;
            let git = self.switch_git(&entries)?;
            crash_point("ws-recycle:switched-unmarked");
            self.mark()?;
            git
        };
        crash_point("ws-recycle:marked-records-unfinished");
        self.finish()?;
        Ok(git)
    }

    /// A resumed run whose tree was never touched: prove it again (a change
    /// since is simply part of the new rescue, which replaces the recorded
    /// one: nothing was removed yet).
    fn prove_intent_again(&mut self) -> Result<(), CheckpointError> {
        self.prove_whole()?;
        let tip = self.proof.as_ref().expect("just proven").tip.clone();
        let totals = crate::reclaim::manifest_totals(&self.store, &tip).unwrap_or((0, 0));
        self.update_old(|r| {
            if let Some(info) = r.recycle.as_mut() {
                info.rescue_checkpoints = vec![tip.clone()];
                info.saved_files = totals.0;
                info.saved_bytes = totals.1;
            }
            Ok(())
        })
    }
}

/// The rescue a recycled record keeps, in the shape `ws restore` reads.
fn reclaim_info(info: &RecycleInfo, store: &Path, now: &str, path: &str) -> ReclaimInfo {
    let first = info.rescue_checkpoints.first().cloned().unwrap_or_default();
    let (saved_files, saved_bytes) = crate::reclaim::manifest_totals(store, &first)
        .unwrap_or((info.saved_files, info.saved_bytes));
    ReclaimInfo {
        op: info.op.clone(),
        phase: PHASE_DONE.to_string(),
        trash_path: info.staging.clone(),
        dir_identity: Some(info.dir_identity.clone()),
        ignore_digest: Some(info.ignore_digest.clone()),
        delete_started: true,
        history_snapshot: None,
        gate_passed: false,
        rescue_checkpoint: info.rescue_tip().map(str::to_string),
        started_at: info.started_at.clone(),
        reclaimed_at: Some(now.to_string()),
        keep_branch: true,
        saved_files,
        saved_bytes,
        ignored_files: 0,
        ignored_bytes: 0,
        bytes_freed: Some(0),
        vcs_cleanup: None,
        note: Some(format!(
            "recycled into workspace `{}` ({}) at {path}{}",
            info.into_name,
            info.into_id,
            info.note
                .as_deref()
                .map(|n| format!("; {n}"))
                .unwrap_or_default()
        )),
        due_at: None,
        git: info.git.clone(),
        rescue_checkpoints: info.rescue_checkpoints.clone(),
        parent_identity: info.parent_identity.clone(),
        inside_workspace: None,
    }
}

/// `files/...` of the staging container, depth first: (path, is a dir).
fn list_files(
    dir: &PlatformRootedDir,
    at: &str,
    out: &mut Vec<(String, bool)>,
) -> Result<(), CheckpointError> {
    for entry in dir.root_entries()? {
        let Some(name) = entry.name.to_str() else {
            return Err(fail(
                "ws/recycle-staging",
                "the staging directory holds a name that is not UTF-8",
            ));
        };
        let rel = if at.is_empty() {
            name.to_string()
        } else {
            format!("{at}/{name}")
        };
        let kind = match entry.kind {
            EntryKind::Unknown => dir.metadata(name)?.map_or(EntryKind::Unknown, |m| m.kind),
            k => k,
        };
        if kind == EntryKind::Dir {
            out.push((rel.clone(), true));
            let child = dir.open_child_root(name)?;
            list_files(&child, &rel, out)?;
        } else {
            out.push((rel, false));
        }
    }
    Ok(())
}

/// fsync the directory holding each of `paths` (and the root).
fn sync_dirs<'a>(
    tree: &PlatformRootedDir,
    paths: impl Iterator<Item = &'a str>,
) -> Result<(), CheckpointError> {
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    dirs.insert(String::new());
    for path in paths {
        let mut at = path;
        while let Some((up, _)) = at.rsplit_once('/') {
            dirs.insert(up.to_string());
            at = up;
        }
    }
    for dir in dirs {
        // A directory the clearing removed is gone: nothing to sync there.
        if dir.is_empty()
            || tree
                .metadata(&dir)?
                .is_some_and(|m| m.kind == EntryKind::Dir)
        {
            tree.sync_directory(&dir)?;
        }
    }
    Ok(())
}

fn same_entry(old: &ManifestEntry, new: &ManifestEntry) -> bool {
    match (old, new) {
        (
            ManifestEntry::File {
                hash: Some(a),
                mode: Some(ma),
                ..
            },
            ManifestEntry::File {
                hash: Some(b),
                mode: Some(mb),
                ..
            },
        ) => a == b && ma & 0o7777 == mb & 0o7777,
        (ManifestEntry::Link { target: a, .. }, ManifestEntry::Link { target: b, .. }) => a == b,
        _ => false,
    }
}

/// The file at `path` has no other name (a link has none to count).
#[cfg(unix)]
fn single_link(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink() || m.nlink() <= 1)
}

#[cfg(not(unix))]
fn single_link(_path: &Path) -> bool {
    true
}

#[cfg(unix)]
fn entry_stat(meta: &std::fs::Metadata) -> index::EntryStat {
    index::EntryStat::of(meta)
}

/// No index is written off Unix (every `ws` verb refuses there).
#[cfg(not(unix))]
fn entry_stat(_meta: &std::fs::Metadata) -> index::EntryStat {
    index::EntryStat::default()
}

#[cfg(unix)]
fn same_inode(meta: &std::fs::Metadata, ino: u64, size: u64, mtime: i128, ctime: i128) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.ino() == ino
        && meta.size() == size
        && i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()) == mtime
        && i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()) == ctime
}

#[cfg(not(unix))]
fn same_inode(
    _meta: &std::fs::Metadata,
    _ino: u64,
    _size: u64,
    _mtime: i128,
    _ctime: i128,
) -> bool {
    false
}

/// The file at `path` holds `entry`'s bytes and permission bits, and did not
/// change while it was read (the same stat before and after).
fn content_is(
    tree: &PlatformRootedDir,
    path: &str,
    entry: &ManifestEntry,
    before: &std::fs::Metadata,
) -> bool {
    let ManifestEntry::File {
        hash: Some(want),
        mode,
        ..
    } = entry
    else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !before.file_type().is_file()
            || mode.is_some_and(|m| before.permissions().mode() & 0o7777 != m & 0o7777)
        {
            return false;
        }
    }
    let budget = checkpoint_fs::ByteBudget {
        role: "recycle-verify",
        bytes: u64::MAX / 2,
    };
    let Ok(Some((_, got))) = tree.hash_file_streaming(path, budget) else {
        return false;
    };
    let after = tree
        .metadata(path)
        .ok()
        .flatten()
        .and_then(|m| m.facts.map(|f| (f.inode, f.mtime_ns, f.ctime_ns, m.len)));
    #[cfg(unix)]
    let unchanged = {
        use std::os::unix::fs::MetadataExt;
        after
            == Some((
                Some(before.ino()),
                i128::from(before.mtime()) * 1_000_000_000 + i128::from(before.mtime_nsec()),
                Some(i128::from(before.ctime()) * 1_000_000_000 + i128::from(before.ctime_nsec())),
                before.size(),
            ))
    };
    #[cfg(not(unix))]
    let unchanged = {
        let _ = (before, mode);
        after.is_some()
    };
    unchanged && &got == want
}

/// A git call that writes a ref (the new branch, HEAD), with hooks off and
/// the ref made durable before it returns: on git 2.36 and later by git
/// itself (`core.fsync=reference`, `core.fsyncMethod=fsync`), whatever the
/// ref backend; on an older git, the loose ref files it may have written and
/// their directories are fsynced here (review round 3, finding 9). The marker
/// written after it is durable too, so a run that finds the marker never
/// finds an older HEAD under it.
fn ref_writing(root: &Path, args: &[&str]) -> Result<Vec<u8>, crate::git::GitError> {
    let modern = crate::git::version(root).is_some_and(|v| v >= (2, 36));
    let out = if modern {
        crate::git::run_configured(
            root,
            &[
                "core.hooksPath=/dev/null",
                "core.fsync=reference",
                "core.fsyncMethod=fsync",
            ],
            args,
        )?
    } else {
        run_writing(root, args)?
    };
    let fsync = |path: &Path| -> Result<(), crate::git::GitError> {
        std::fs::File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(|e| {
                crate::git::GitError::Io(format!("{} could not be synced: {e}", path.display()))
            })
    };
    // git syncs the ref files it writes (2.36+); the directories their
    // renames went into are synced here in every case (review round 4,
    // finding 2), and on an older git the files too.
    let git_dir = PathBuf::from(crate::create::git_text(git_run(
        root,
        &["rev-parse", "--absolute-git-dir"],
    )?));
    if !modern {
        fsync(&git_dir.join("HEAD"))?;
    }
    fsync(&git_dir)?;
    if let Some(full) = args.iter().find(|a| a.starts_with("refs/heads/")) {
        let common = PathBuf::from(crate::create::git_text(git_run(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?));
        let file = common.join(full);
        // A packed ref has no loose file (`packed-refs` holds it).
        if file.exists() {
            if !modern {
                fsync(&file)?;
            }
            // Every directory from the ref's own up to `refs/` (a branch
            // name with slashes makes new ones).
            let mut dir = file.parent();
            while let Some(d) = dir {
                fsync(d)?;
                if d == common.join("refs") || d == common {
                    break;
                }
                dir = d.parent();
            }
        }
        fsync(&common)?;
    }
    Ok(out)
}

/// The worktree (other than `tree`) that has `full` checked out, if any.
/// A git that cannot list the worktrees counts as "it may be" (no safety
/// question is answered by a failure: round 3, finding 2's audit).
pub(crate) fn checked_out_elsewhere(common: &Path, full: &str, tree: &Path) -> Option<String> {
    let Ok(out) = git_run(common, &["worktree", "list", "--porcelain"]) else {
        return Some("(git could not list the worktrees)".to_string());
    };
    let text = crate::create::git_text(out);
    let mut path: Option<&str> = None;
    let real_tree = std::fs::canonicalize(tree).ok();
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p);
        } else if line.strip_prefix("branch ") == Some(full) {
            let here = path.map(|p| std::fs::canonicalize(p).ok() == real_tree);
            if here != Some(true) {
                return path.map(str::to_string);
            }
        }
    }
    None
}

/// Install `bytes` as `<admin>/index`, replacing the one there, the way git
/// does (`index.lock` made exclusively: a git running there wins), synced in
/// every mode: the index is what `git status` believes.
fn replace_index(admin: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let lock = admin.join("index.lock");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = written {
        let _ = std::fs::remove_file(&lock);
        return Err(err);
    }
    std::fs::rename(&lock, admin.join("index"))?;
    std::fs::File::open(admin)?.sync_all()
}

// ---------------------------------------------------------------------
// Execute, resume, abandon
// ---------------------------------------------------------------------

fn new_records(plan: &RecyclePlan) -> Result<(Record, RecycleInfo), CheckpointError> {
    let id = format!("ws-{}", crate::create::new_hex(8)?);
    let op = crate::create::new_hex(4)?;
    let nonce = crate::create::new_hex(16)?;
    let now = now_iso();
    let parent = plan.tree.parent().unwrap_or(&plan.tree);
    let staging = parent
        .join(format!("{STAGING_PREFIX}{}-{op}", plan.old.workspace_id))
        .to_string_lossy()
        .into_owned();
    let request = &plan.source.request;
    let new = Record {
        workspace_id: id.clone(),
        name: request.name.clone(),
        path: plan.old.path.clone(),
        project_id: request.project_id.clone(),
        base_checkpoint: None,
        base_vcs_rev: Some(plan.source.commit.clone()),
        policy_hash: None,
        backend: BACKEND_RECYCLED.to_string(),
        state: STATE_CREATING.to_string(),
        created_at: now.clone(),
        last_seen_at: now.clone(),
        rescue_head: None,
        released_at: None,
        session: None,
        marker_nonce: nonce.clone(),
        reclaim: None,
        restore: None,
        create: Some(CreateInfo {
            op: op.clone(),
            phase: CREATE_INTENT.to_string(),
            method: METHOD_RECYCLE.to_string(),
            rev: plan.source.rev.clone(),
            commit: plan.source.commit.clone(),
            branch: plan.source.branch.clone(),
            new_branch: plan.source.new_branch,
            common_dir: plan.source.common_dir.to_string_lossy().into_owned(),
            checkpoint: None,
            staging: Some(staging.clone()),
            git_temp: None,
            marker_nonce: nonce.clone(),
            started_at: now.clone(),
            finished_at: None,
        }),
        recycle: None,
        recycled_from: Some(RecycledFrom {
            workspace_id: plan.old.workspace_id.clone(),
            name: plan.old.name.clone(),
            op: op.clone(),
        }),
    };
    let info = RecycleInfo {
        op,
        phase: RECYCLE_INTENT.to_string(),
        into_id: id,
        into_name: request.name.clone(),
        rev: plan.source.rev.clone(),
        commit: plan.source.commit.clone(),
        checkpoint: String::new(),
        branch: plan.source.branch.clone(),
        new_branch: plan.source.new_branch,
        common_dir: plan.source.common_dir.to_string_lossy().into_owned(),
        staging,
        marker_nonce: nonce,
        rescue_checkpoints: Vec::new(),
        saved_files: 0,
        saved_bytes: 0,
        ignore_digest: String::new(),
        git: Some(plan.old_git.clone()),
        dir_identity: String::new(),
        parent_identity: None,
        started_at: now,
        finished_at: None,
        removed: 0,
        written: 0,
        kept: 0,
        note: None,
        umask: None,
        git_step: None,
        no_sync: plan.source.request.durability != Durability::Durable,
    };
    Ok((new, info))
}

/// The checkout manifest (git's modes under this umask) of `checkpoint`.
fn checkout_manifest(
    store: &Path,
    checkpoint: &str,
    umask: u32,
) -> Result<TreeManifest, CheckpointError> {
    let manifest =
        crate::saved::load_manifest(&StoreReader::new(store), checkpoint).map_err(|why| {
            fail(
                "ws/recycle-source",
                format!("the new commit's checkpoint: {why}"),
            )
        })?;
    crate::create::manifest_for_checkout(&manifest, umask)
}

/// Run a planned recycle. See the module docs.
pub fn execute(
    registry: &Registry,
    ident: &StoreIdentity,
    plan: RecyclePlan,
) -> Result<RecycleReport, CheckpointError> {
    let started = Instant::now();
    let mut timings: Vec<(&'static str, u64)> = vec![("plan", plan.source.plan_ms)];
    timings.extend(plan.steps.iter().copied());
    let _old_lock = registry.recycle_lock(&plan.old.workspace_id)?;
    let (new, mut info) = new_records(&plan)?;
    let _new_lock = registry.create_lock(&new.workspace_id)?;
    // 0. The new commit's checkpoint (an import touches only the store).
    let t = Instant::now();
    let mut source = plan.source;
    let mut notes = plan.notes.clone();
    let (checkpoint, _, _) = crate::create::checkpoint_for(&mut source, &mut notes)?;
    timings.push(("import", ms(t)));
    info.checkpoint = checkpoint.clone();
    let git_tree = source.tree.clone().expect("a recyclable plan has its tree");
    let store = registry.store().to_path_buf();
    // The modes a checkout gives under this umask, recorded: a resumed run
    // in another shell judges the tree by the same ones.
    info.umask = Some(crate::create::umask());
    let checkout = checkout_manifest(&store, &checkpoint, info.umask.unwrap_or(0o022))?;
    // 1. The tree, as the plan judged it.
    let tree_path = plan.tree.clone();
    let canonical = crate::registry::canonical_tree(&tree_path)?;
    if canonical != tree_path {
        return Err(fail(
            "ws/path-moved",
            format!(
                "{} now resolves to {}",
                tree_path.display(),
                canonical.display()
            ),
        ));
    }
    let tree = PlatformRootedDir::open(&canonical)?;
    if !crate::reclaim::marker_agrees(&tree, &plan.old) {
        return Err(fail(
            "ws/marker-mismatch",
            format!(
                "the marker in {} does not name {}",
                plan.old.path, plan.old.name
            ),
        ));
    }
    let policy = crate::policy::resolve_in(&tree, &canonical, &store)?;
    if !plan.policy.same_as(&policy) {
        return Err(fail(
            "ws/policy-changed",
            format!(
                "the ignore policy changed after the plan was made ({}); nothing was written",
                policy.describe()
            ),
        ));
    }
    info.dir_identity = crate::reclaim::identity_text(tree.identity());
    info.parent_identity = canonical.parent().and_then(crate::restore::dir_identity);
    info.ignore_digest = crate::saved::ignore_digest(&policy.ignore);
    drop(tree);
    let mut run = Run {
        registry,
        ident: ident.clone(),
        store: store.clone(),
        old: plan.old.clone(),
        new: new.clone(),
        tree_path: canonical,
        durable: source.request.durability == Durability::Durable,
        threads: source.request.threads,
        git_tree,
        checkout,
        policy,
        proof: None,
        placed: HashMap::new(),
        counts: Counts::default(),
        timings,
        notes,
        sudo_scan: plan.sudo_scan,
    };
    // 2. Save and prove (the store only).
    let t = Instant::now();
    run.old.recycle = Some(info.clone());
    run.prove_whole()?;
    run.timings.push(("rescue", ms(t)));
    let tip = run.proof.as_ref().expect("proven").tip.clone();
    info.rescue_checkpoints = vec![tip.clone()];
    let totals = crate::reclaim::manifest_totals(&store, &tip).unwrap_or((0, 0));
    info.saved_files = totals.0;
    info.saved_bytes = totals.1;
    // The layout is judged on the proof before anything is recorded.
    run.diff()?;
    // 3. Intent: both records, under one store lock.
    let t = Instant::now();
    let (old, new) = begin(registry, &plan.old, &new, &info)?;
    run.old = old;
    run.new = new;
    run.timings.push(("intent", ms(t)));
    crash_point("ws-recycle:intent-recorded");
    let git = match run.drive(false) {
        Ok(git) => git,
        Err(err) => return Err(undo_if_untouched(&run, err)),
    };
    run.timings.push((
        "total",
        started.elapsed().as_millis() as u64 + source.plan_ms,
    ));
    Ok(report(
        run,
        git,
        false,
        plan.considered,
        plan.carried,
        plan.tool_state,
    ))
}

/// A failure before the clearing began leaves the tree as it was: the old
/// workspace goes back to `ready` (released), the new record and the
/// staging go. After it, the record stays for `--continue` / `--abandon`.
fn undo_if_untouched(run: &Run<'_>, err: CheckpointError) -> CheckpointError {
    let current = run.registry.list().ok().and_then(|l| {
        l.records
            .into_iter()
            .find(|r| r.workspace_id == run.old.workspace_id)
    });
    let untouched = current.as_ref().is_some_and(|r| {
        r.state == STATE_RECYCLING
            && r.recycle.as_ref().is_some_and(|i| {
                i.phase == RECYCLE_INTENT && Some(&i.op) == run.old.recycle.as_ref().map(|o| &o.op)
            })
    });
    if !untouched {
        return err;
    }
    match let_go_untouched(run) {
        Ok(()) => refusal(
            err.code,
            format!(
                "{}; the tree was not changed and {} is a released workspace again",
                err.message, run.old.name
            ),
            err.detail.clone(),
        ),
        Err(also) => refusal(
            err.code,
            format!(
                "{}; the tree was not changed, but the records could not be put back ({}): \
                 `ckpt ws new {} --abandon`",
                err.message, also.message, run.new.name
            ),
            err.detail.clone(),
        ),
    }
}

/// Put an untouched tree's records back: staging removed, the old record
/// `ready` (still released), the new one dropped.
fn let_go_untouched(run: &Run<'_>) -> Result<(), CheckpointError> {
    run.remove_staging()?;
    let op = run.info().op.clone();
    run.registry.with_store_lock("ws-recycle", || {
        let listing = run.registry.list()?;
        if let Some(mut old) = listing
            .records
            .iter()
            .find(|r| r.workspace_id == run.old.workspace_id)
            .cloned()
        {
            if old.state == STATE_RECYCLING && old.recycle.as_ref().map(|i| &i.op) == Some(&op) {
                old.state = STATE_READY.to_string();
                if let Some(info) = old.recycle.as_mut() {
                    info.phase = RECYCLE_ABANDONED.to_string();
                    info.finished_at = Some(now_iso());
                }
                run.registry.write_locked(&old)?;
            }
        }
        if listing.records.iter().any(|r| {
            r.workspace_id == run.new.workspace_id
                && r.state == STATE_CREATING
                && r.create.as_ref().map(|c| &c.op) == Some(&op)
        }) {
            run.registry.remove_locked(&run.new.workspace_id)?;
        }
        Ok(())
    })
}

/// Write the two records of the intent, under one store lock: the new name
/// must be free, the old workspace still the released ready one the plan
/// judged (same nonce), and no other live record may claim its path.
fn begin(
    registry: &Registry,
    old: &Record,
    new: &Record,
    info: &RecycleInfo,
) -> Result<(Record, Record), CheckpointError> {
    registry.with_store_lock("ws-recycle", || {
        let listing = registry.list()?;
        if let Some(other) = listing
            .records
            .iter()
            .find(|r| r.name == new.name && !crate::registry::is_history(&r.state))
        {
            return Err(fail(
                "ws/name-taken",
                format!(
                    "a workspace named `{}` is already registered ({}, {})",
                    new.name, other.workspace_id, other.state
                ),
            ));
        }
        let Some(mut now) = listing
            .records
            .iter()
            .find(|r| r.workspace_id == old.workspace_id)
            .cloned()
        else {
            return Err(fail(
                "ws/busy",
                format!("{} is no longer registered", old.name),
            ));
        };
        if now.state != STATE_READY
            || now.released_at.is_none()
            || now.marker_nonce != old.marker_nonce
            // The same release and the same session (unit and all) the plan
            // judged: a new `ws run` that began meanwhile is in use.
            || now.released_at != old.released_at
            || now.session != old.session
        {
            return Err(fail(
                "ws/busy",
                format!(
                    "{} changed after the recycle looked at it (it is {}{}); nothing was \
                     changed. Run it again",
                    old.name,
                    now.state,
                    if now.released_at.is_none() {
                        ", not released"
                    } else {
                        ""
                    }
                ),
            ));
        }
        if let Some(other) = listing.records.iter().find(|r| {
            r.workspace_id != old.workspace_id
                && !crate::registry::is_history(&r.state)
                && (r.path == old.path
                    || r.restore
                        .as_ref()
                        .is_some_and(|op| op.in_progress() && op.target == old.path))
        }) {
            return Err(fail(
                "ws/new-path-claimed",
                format!(
                    "{} is also claimed by workspace `{}` ({})",
                    old.path, other.name, other.state
                ),
            ));
        }
        now.state = STATE_RECYCLING.to_string();
        now.recycle = Some(info.clone());
        now.last_seen_at = now_iso();
        let mut new = new.clone();
        if let Some(c) = new.create.as_mut() {
            c.checkpoint = Some(info.checkpoint.clone());
        }
        new.base_checkpoint = Some(info.checkpoint.clone());
        // The new record first: a crash between the two leaves a `creating`
        // record whose old workspace is untouched, which `--continue` and
        // `--abandon` both drop.
        registry.write_locked(&new)?;
        registry.write_locked(&now)?;
        Ok((now, new))
    })
}

fn report(
    run: Run<'_>,
    git: GitOutcome,
    resumed: bool,
    considered: Vec<Considered>,
    carried: (u64, u64, Vec<String>),
    tool_state: Vec<String>,
) -> RecycleReport {
    let info = run.old.recycle.clone();
    RecycleReport {
        commit: info.as_ref().map(|i| i.commit.clone()).unwrap_or_default(),
        branch: info.as_ref().and_then(|i| i.branch.clone()),
        rescue: info
            .as_ref()
            .map(|i| i.rescue_checkpoints.clone())
            .unwrap_or_default(),
        record: run.new,
        old: run.old,
        resumed,
        abandoned: false,
        removed: run.counts.removed,
        written: run.counts.written,
        kept: run.counts.kept,
        rehashed: run.counts.rehashed,
        synced: run.counts.synced,
        carried,
        considered,
        git,
        timings: run.timings,
        notes: run.notes,
        tool_state,
    }
}

/// Is `name` an interrupted recycle (`ws new <name> --continue` resumes it
/// here, not as a plain `ws new`)?
pub fn is_interrupted(registry: &Registry, name: &str) -> Result<bool, CheckpointError> {
    Ok(registry.list()?.records.iter().any(|r| {
        r.name == name
            && r.state == STATE_CREATING
            && r.create
                .as_ref()
                .is_some_and(|c| c.method == METHOD_RECYCLE)
    }))
}

/// `ws new <name> --continue` / `--abandon` of an interrupted recycle.
pub fn resume(
    registry: &Registry,
    ident: &StoreIdentity,
    request: &NewRequest,
    abandon: bool,
    sudo_scan: bool,
) -> Result<RecycleReport, CheckpointError> {
    let started = Instant::now();
    let find = |name: &str| -> Result<Record, CheckpointError> {
        registry
            .list()?
            .records
            .into_iter()
            .find(|r| {
                r.name == name
                    && r.state == STATE_CREATING
                    && r.create
                        .as_ref()
                        .is_some_and(|c| c.method == METHOD_RECYCLE)
            })
            .ok_or_else(|| {
                fail(
                    "ws/new-nothing-to-resume",
                    format!("no unfinished recycle into `{name}` is recorded"),
                )
            })
    };
    let new = find(&request.name)?;
    let from = new.recycled_from.clone().ok_or_else(|| {
        fail(
            "ws/recycle-record-damaged",
            "the new record names no recycled workspace",
        )
    })?;
    let _new_lock = registry.create_lock(&new.workspace_id)?;
    let _old_lock = registry.recycle_lock(&from.workspace_id)?;
    // Read again under the locks.
    let new = find(&request.name)?;
    let listing = registry.list()?;
    let old = listing
        .records
        .iter()
        .find(|r| r.workspace_id == from.workspace_id)
        .cloned();
    let op = new
        .create
        .as_ref()
        .map(|c| c.op.clone())
        .unwrap_or_default();
    let ours = |r: &Record| r.recycle.as_ref().is_some_and(|i| i.op == op);
    // Matched by the operation whatever its state now (a restore of a
    // recycled record may have made it ready again since).
    let Some(old) = old.filter(|r| ours(r)) else {
        // The intent never reached the old record: nothing was changed.
        registry.with_store_lock("ws-recycle", || registry.remove_locked(&new.workspace_id))?;
        return Ok(not_begun(new, from));
    };
    let info = old.recycle.clone().expect("checked above");
    // An abandon that stopped before it dropped the new record: the abandon
    // is finished (a tree let go of is never made ready).
    if info.phase == RECYCLE_ABANDONED {
        registry.with_store_lock("ws-recycle", || registry.remove_locked(&new.workspace_id))?;
        let mut report = not_begun(new, from);
        report.notes = vec![format!(
            "the recycle into `{}` was abandoned by an earlier run; its record is dropped now. {}",
            request.name,
            info.note.clone().unwrap_or_default()
        )];
        return Ok(report);
    }
    if old.state != STATE_RECYCLING && info.phase != RECYCLE_DONE {
        return Err(fail(
            "ws/recycle-record-damaged",
            format!(
                "{} is {} but its recycle is in phase {}; nothing was changed",
                old.name, old.state, info.phase
            ),
        ));
    }
    let tree_path = PathBuf::from(&old.path);
    let store = registry.store().to_path_buf();
    let reader = StoreReader::new(&store);
    let checkout = checkout_manifest(
        &store,
        &info.checkpoint,
        info.umask.unwrap_or_else(crate::create::umask),
    )?;
    let commit = Oid::from_hex(info.commit.as_bytes()).ok_or_else(|| {
        fail(
            "ws/new-resume-unreadable",
            "the recorded commit is not an id",
        )
    })?;
    // The commit's tree as git has it; when the repository no longer has
    // the commit (collected since), the same rows from the imported
    // checkpoint, every blob id computed from the stored bytes.
    let from_repo = PlatformRootedDir::open(&request.project_root)
        .ok()
        .and_then(|root| GitRepo::open(&root, crate::create::limits()).ok())
        .and_then(|repo| match import::read_tree(&repo, commit) {
            Ok(TreeVerdict::Ok(tree)) => Some(tree),
            _ => None,
        });
    let git_tree = match from_repo {
        Some(tree) => tree,
        // Its files could be rebuilt from the imported checkpoint, but git
        // cannot point a branch or HEAD at a commit it no longer has.
        None if !abandon => {
            return Err(fail(
                "ws/recycle-commit-gone",
                format!(
                    "commit {} is no longer in the repository (collected since the recycle \
                     began, or the repository cannot be read), so git cannot be switched to \
                     it. Fetch it again and `ckpt ws new {} --continue`, or `--abandon` (the \
                     previous agent's work stays restorable from its rescue)",
                    short(&info.commit),
                    request.name
                ),
            ))
        }
        // An abandon needs no tree of the commit: an empty one stands in.
        None => GitTree {
            commit,
            tree: commit,
            rows: Vec::new(),
            gitlinks: Vec::new(),
            gitlink_oids: Vec::new(),
            attributes: Vec::new(),
        },
    };
    // The policy the rescue was made under, read back from it and checked
    // against the record.
    let tip = info.rescue_tip().unwrap_or_default().to_string();
    let ignore = crate::saved::load_ignore(&reader, &tip).map_err(|why| {
        fail(
            "ws/rescue-unverified",
            format!("the policy the rescue was made under could not be read back: {why}"),
        )
    })?;
    if crate::saved::ignore_digest(&ignore) != info.ignore_digest {
        return Err(fail(
            "ws/cannot-tell",
            "the rescue's ignore policy is not the one the recycle recorded; nothing was changed",
        ));
    }
    let policy = ResolvedPolicy {
        ignore,
        source: PolicySource::None,
        file: None,
        hash: old.policy_hash.clone(),
        note: Some("read back from the rescue checkpoint".to_string()),
        warning: None,
    };
    let mut run = Run {
        registry,
        ident: ident.clone(),
        store: store.clone(),
        old,
        new,
        tree_path,
        // The durability the recycle was started with, whatever this
        // resume's flags say (review round 4, finding 5b): the record's
        // no_sync is what the verify's hints and the report go by.
        durable: !info.no_sync,
        threads: request.threads,
        git_tree,
        checkout,
        policy,
        proof: None,
        placed: HashMap::new(),
        counts: Counts {
            removed: info.removed,
            written: info.written,
            kept: info.kept,
            rehashed: 0,
            synced: 0,
        },
        timings: Vec::new(),
        notes: Vec::new(),
        sudo_scan,
    };
    if !abandon && info.no_sync != (request.durability != Durability::Durable) {
        run.notes.push(format!(
            "this recycle was started {}, and it finishes the same way (a resume does not \
             change it)",
            if info.no_sync {
                "with --no-sync"
            } else {
                "durable (without --no-sync)"
            }
        ));
    }
    if abandon {
        return abandon_run(run, from);
    }
    let git = if run.info().phase == RECYCLE_DONE {
        run.finish()?;
        GitOutcome {
            kind: "attached",
            detail: "an earlier run switched git and recorded the old workspace".to_string(),
            commands: Vec::new(),
        }
    } else {
        run.drive(true)
            .map_err(|err| undo_if_untouched(&run, err))?
    };
    run.timings
        .push(("total", started.elapsed().as_millis() as u64));
    let carried = (0, 0, Vec::new());
    let tool_state = tool_state_notes(&run.tree_path);
    Ok(report(run, git, true, Vec::new(), carried, tool_state))
}

fn not_begun(new: Record, from: RecycledFrom) -> RecycleReport {
    let mut record = new.clone();
    record.state = "abandoned".to_string();
    let old = Record {
        workspace_id: from.workspace_id.clone(),
        name: from.name.clone(),
        ..new
    };
    RecycleReport {
        record,
        old,
        commit: String::new(),
        branch: None,
        resumed: true,
        abandoned: true,
        removed: 0,
        written: 0,
        kept: 0,
        rehashed: 0,
        synced: 0,
        rescue: Vec::new(),
        carried: (0, 0, Vec::new()),
        considered: Vec::new(),
        git: GitOutcome {
            kind: "none",
            detail: "the recycle never began: nothing was changed".to_string(),
            commands: Vec::new(),
        },
        timings: Vec::new(),
        notes: vec![format!(
            "the recycle of {} never began (its old workspace was never marked): nothing was \
             changed; the new record was dropped. Run `ckpt ws new {} --recycle` again",
            from.name, from.name
        )],
        tool_state: Vec::new(),
    }
}

/// `--abandon`. Before the clearing: the old workspace is put back as it
/// was. After it: nothing more is removed or put back; the old record keeps
/// its rescue as `recycled`, the new one is dropped, the tree stays.
fn abandon_run(mut run: Run<'_>, from: RecycledFrom) -> Result<RecycleReport, CheckpointError> {
    let phase = run
        .old
        .recycle
        .as_ref()
        .map(|i| i.phase.clone())
        .unwrap_or_default();
    let mut notes = Vec::new();
    if run.info().phase == RECYCLE_DONE {
        return Err(fail(
            "ws/recycle-abandon-done",
            format!(
                "the recycle into `{}` is finished but for its record; `ckpt ws new {} \
                 --continue` finishes it",
                run.new.name, run.new.name
            ),
        ));
    }
    // A clearing that removed nothing yet is put back too: the same
    // walk-and-compare the proof made finds every path of the one rescue
    // still in the tree with its bytes, kind and mode. Files added since
    // are just extra (review round 4, finding 5c); a path removed or changed
    // is not told apart from the clearing's work, so that tree stays.
    let mut added = 0;
    let untouched = phase == RECYCLE_INTENT
        || (phase == RECYCLE_CLEARING && run.info().rescue_checkpoints.len() == 1 && {
            let tip = run.info().rescue_tip().unwrap_or_default().to_string();
            match crate::reclaim::check_tree(
                &run.store,
                &run.tree_path,
                &run.head(),
                None,
                &run.policy,
            )
            .map(|c| c.saved)
            {
                Ok(crate::saved::Saved::Saved { checkpoint, .. }) => checkpoint == tip,
                Ok(crate::saved::Saved::Unsaved(u)) => {
                    added = u.added;
                    u.checkpoint == tip && u.removed == 0 && u.modified == 0
                }
                _ => false,
            }
        });
    if untouched {
        let_go_untouched(&run)?;
        notes.push(format!(
            "abandoned before the tree was changed: {} is a released workspace again, its tree \
             as it was{}; the rescue saved first stays on its head",
            from.name,
            if added > 0 {
                format!(
                    " ({added} path(s) added since are not in that rescue; a later reclaim or \
                     recycle saves the tree again before it removes anything)"
                )
            } else {
                String::new()
            }
        ));
    } else {
        let staging_kept = if phase == RECYCLE_CLEARING {
            run.remove_staging().ok();
            None
        } else {
            Some(run.info().staging.clone()).filter(|s| Path::new(s).exists())
        };
        // The tree is let go of as it stands: its marker (the old
        // workspace's, unless the run got that far) is removed only when it is
        // still one of this operation's, judged on the very entry unlinked.
        let marker_removed = remove_marker_if_ours(&run);
        let head = run.head();
        let id = run.old.workspace_id.clone();
        run.registry.with_store_lock("ws-recycle", || {
            let publisher = Publisher::open(&run.store)?;
            HeadStore::new(&publisher).stamp_workspace_rescue(&head, &id)?;
            Ok(())
        })?;
        let now = now_iso();
        let store = run.store.clone();
        let tree_text = run.tree_path.display().to_string();
        run.update_old(|r| {
            let info = r.recycle.as_mut().expect("checked");
            info.phase = RECYCLE_ABANDONED.to_string();
            info.finished_at = Some(now.clone());
            info.add_note(&format!(
                "abandoned part way: the tree at {tree_text} was left as it stood, unregistered"
            ));
            r.reclaim = Some(reclaim_info(info, &store, &now, &r.path));
            r.rescue_head = Some(head.clone());
            r.state = STATE_RECYCLED.to_string();
            r.session = None;
            Ok(())
        })?;
        run.registry.with_store_lock("ws-recycle", || {
            run.registry.remove_locked(&run.new.workspace_id)
        })?;
        notes.push(format!(
            "abandoned after the clearing of {} had begun (files may have been removed): nothing more \
             was removed or put back. \
             The tree is left as it stands and is no longer a registered workspace{}; git still \
             has it registered as a worktree (how to drop it safely is below). The \
             previous agent's work is in its rescue: `ckpt ws restore {} --to <dir>`{}",
            run.tree_path.display(),
            if marker_removed {
                " (ckpt's marker was removed)"
            } else {
                ""
            },
            from.workspace_id,
            staging_kept
                .map(|_| format!("; {}", run.staging_left_note()))
                .unwrap_or_default()
        ));
        // Locked, so a plain `git worktree remove` (or `prune`) never takes
        // it, and what it holds, before the owner has looked.
        let locked = run_writing(
            Path::new(&run.info().common_dir),
            &[
                "worktree",
                "lock",
                "--reason",
                "ckpt: an abandoned recycle left this tree; it may hold the only copy of work",
                &run.tree_path.to_string_lossy(),
            ],
        )
        .is_ok();
        if let Some(said) = git_left(&run, locked) {
            notes.push(said);
        }
    }
    let mut record = run.new.clone();
    record.state = "abandoned".to_string();
    let rescue = run
        .old
        .recycle
        .as_ref()
        .map(|i| i.rescue_checkpoints.clone())
        .unwrap_or_default();
    Ok(RecycleReport {
        record,
        old: run.old.clone(),
        commit: run.info().commit.clone(),
        branch: run.info().branch.clone(),
        resumed: true,
        abandoned: true,
        removed: run.counts.removed,
        written: run.counts.written,
        kept: 0,
        rehashed: 0,
        synced: 0,
        rescue,
        carried: (0, 0, Vec::new()),
        considered: Vec::new(),
        git: GitOutcome {
            kind: "none",
            detail: "git was left as it is".to_string(),
            commands: Vec::new(),
        },
        timings: Vec::new(),
        notes,
        tool_state: Vec::new(),
    })
}

/// What an abandon after the clearing leaves of git, in words, with the
/// commands that remove it: the branch this recycle made (it is never
/// deleted for you) and where the tree's HEAD and index stand. Git is left
/// exactly as the stopped run left it (each step is whole on its own: the
/// branch made, HEAD moved, the index replaced, in that order).
fn git_left(run: &Run<'_>, locked: bool) -> Option<String> {
    let info = run.info();
    let tree = &run.tree_path;
    let common = Path::new(&info.common_dir);
    let symbolic = git_run(tree, &["symbolic-ref", "-q", "HEAD"])
        .map(crate::create::git_text)
        .ok();
    let head_now = git_run(tree, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .map(crate::create::git_text)
        .ok();
    let mut out = Vec::new();
    let mut branch_command = None;
    if let (Some(branch), Some(_)) = (&info.branch, &info.git_step) {
        let full = format!("refs/heads/{branch}");
        if let Ok(tip) = git_run(common, &["rev-parse", "--verify", "--quiet", &full]) {
            let tip = crate::create::git_text(tip);
            let elsewhere = checked_out_elsewhere(common, &full, tree);
            if tip == info.commit && elsewhere.is_none() {
                out.push(format!(
                    "the recycle made branch {branch} at {}, and it is still there with nothing \
                     on it but that commit",
                    short(&info.commit)
                ));
                // Deletes the branch only while it still points at that very
                // commit: anything committed on it since makes git refuse.
                branch_command = Some(format!(
                    "git -C {} update-ref -d {} {}",
                    q(&info.common_dir),
                    q(&full),
                    info.commit
                ));
            } else {
                out.push(format!(
                    "branch {branch} (made by this recycle at {}) is now at {}{}: it holds work \
                     made since; it is yours, keep it",
                    short(&info.commit),
                    short(&tip),
                    elsewhere
                        .map(|w| format!(" and is checked out in {w}"))
                        .unwrap_or_default()
                ));
            }
        }
    }
    // Commits only the tree's detached HEAD holds: removing the worktree
    // would leave them on no ref (review round 3, finding 3).
    let mut first_steps: Vec<String> = Vec::new();
    if let crate::reclaim::VcsReclaim::Git(facts) = crate::reclaim::vcs::probe(tree) {
        if facts.detached && facts.unheld_head > 0 {
            let at = head_now.clone().unwrap_or_default();
            out.push(format!(
                "HEAD is detached at {} with {} commit(s) that no branch, tag or remote holds",
                short(&at),
                facts.unheld_head
            ));
            first_steps.push(format!(
                "keep them on a branch: `git -C {} branch <name> {at}`",
                q(&tree.to_string_lossy())
            ));
        }
    }
    // Git-ignored files `git worktree remove` would delete without a word,
    // beyond the carried build output (review round 3, finding 4).
    let ignored: Vec<String> = git_run(
        tree,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )
    .map(crate::create::git_text)
    .unwrap_or_default()
    .lines()
    .map(|l| l.trim_end_matches('/').to_string())
    .filter(|l| !l.is_empty() && !checkpoint_capture::ignore::is_ignored(l, &run.policy.ignore))
    .collect();
    if !ignored.is_empty() {
        first_steps.push(format!(
            "copy out the git-ignored files that are not build output, which nothing else \
             holds: {}",
            ignored.join(", ")
        ));
    }
    let old = info.git.as_ref();
    let moved = head_now.as_deref() != old.and_then(|g| g.head.as_deref())
        || symbolic.as_deref()
            != old
                .and_then(|g| g.branch.as_deref())
                .map(|b| format!("refs/heads/{b}"))
                .as_deref();
    {
        out.push(format!(
            "the tree's HEAD is {} ({}); its index is {}",
            symbolic.as_deref().unwrap_or("detached"),
            head_now.as_deref().map_or("?", short),
            if moved {
                "the one this recycle wrote, or the old one if it stopped before writing it"
            } else {
                "the old one"
            }
        ));
        let mut steps = first_steps;
        steps.push(format!(
            "{lock}when what you want is out of it: `git -C {c} worktree unlock {t} && git -C \
             {c} worktree remove {t}`. That deletes every git-ignored file in the tree (the carried \
             build output and anything else git ignores) without asking; git refuses only for \
             changes and untracked files, and `--force` deletes those too. If you delete the \
             tree by hand instead, then `git -C {c} worktree unlock {t} && git -C {c} worktree \
             prune` drops its registration: git never prunes a locked one, and a later worktree \
             at that path would meet it",
            lock = if locked {
                "ckpt locked the worktree (`git worktree lock`) so nothing removes it by \
                 accident; "
            } else {
                "the worktree could not be locked (it may be locked already); "
            },
            c = q(&info.common_dir),
            t = q(&tree.to_string_lossy())
        ));
        if let Some(command) = branch_command {
            steps.push(format!("then `{command}`"));
        }
        out.push(format!("to drop them: {}", steps.join(", ")));
    }
    Some(format!("git: {}", out.join("; ")))
}

/// Remove the tree's marker when it is the old workspace's or this
/// operation's new one, judged on the open handle of the entry unlinked.
fn remove_marker_if_ours(run: &Run<'_>) -> bool {
    let Ok(tree) = PlatformRootedDir::open(&run.tree_path) else {
        return false;
    };
    let old = (run.old.workspace_id.clone(), run.old.marker_nonce.clone());
    let new = (
        run.new.workspace_id.clone(),
        run.info().marker_nonce.clone(),
    );
    let guard = |existing: checkpoint_fs::Existing<'_>| -> Result<(), CheckpointError> {
        use std::io::Read as _;
        let not_ours = || fail("ws/recycle-marker-not-ours", "the marker is not this run's");
        match existing {
            checkpoint_fs::Existing::File(file) => {
                let mut bytes = Vec::new();
                file.take(16 * 1024)
                    .read_to_end(&mut bytes)
                    .map_err(|_| not_ours())?;
                match crate::registry::Marker::parse(&bytes) {
                    Some(m)
                        if (m.workspace_id == old.0 && m.marker_nonce == old.1)
                            || (m.workspace_id == new.0 && m.marker_nonce == new.1) =>
                    {
                        Ok(())
                    }
                    _ => Err(not_ours()),
                }
            }
            _ => Err(not_ours()),
        }
    };
    tree.remove_entry_no_xdev_guarded(MARKER_FILE, &guard)
        .is_ok()
        && !matches!(tree.metadata(MARKER_FILE), Ok(Some(_)))
}

//! `ckpt ws new`: a new agent workspace, faster than `git worktree add`, as a
//! real linked worktree registered for the whole `ws` lifecycle.
//!
//! ```text
//! ckpt ws new <name> [--rev <git-rev>] [--branch <b> | --detach] [--path <dir>]
//!                    [--no-sync] [--dry-run] [--json] [--continue | --abandon]
//! ```
//!
//! Run from a project whose store root (`<project>/.checkpoints`) sits in a
//! git work tree (the main checkout or a linked worktree).
//!
//! **Revision.** `--rev` (default `HEAD` of the project) is resolved in
//! process by `checkpoint-gitread` (a full id, `HEAD`, a ref name or a short
//! name in git's lookup order, tags peeled); any other syntax, or a
//! repository the reader refuses, is asked of `git rev-parse`.
//!
//! **Branch.** A new branch named `--branch`, else the workspace's name (as
//! `git worktree add <path>` does), created at the commit; `--detach` makes
//! none. A branch that exists refuses `ws/new-branch-exists`.
//!
//! **Where.** `--path`, else `<project parent>/<project name>.ws/<name>`: a
//! sibling of the project, so the project's own `git status` and saves never
//! see the workspaces (the `.ws` directory is created when missing; nothing
//! else is). The target must not exist; its parent must be a directory only
//! this user (or root) can rename entries in.
//!
//! **Fast path.** The commit's tree is a checkpoint in the store (imported
//! once per tree, [`import`]); it is written by the fresh-tree writer `ckpt
//! materialize` uses into a private staging container beside the target
//! (`<parent>/.ckpt-wsnew-<ws>-<op>/tree`, named in the record before it is
//! made), with the empty directory of every gitlink and the workspace
//! marker. Every file is then `lstat`ed, still inside the container, for the
//! index ([`index`]); the tree is synced (unless `--no-sync`) and placed with
//! one no-replace rename. Then git: `git worktree add --no-checkout` into a
//! scratch beside it, its `.git` moved in, `git worktree repair`, and the
//! prepared index installed (the `ws restore` attach, [`crate::restore::git`]).
//! No repository filter or hook runs at any point. `git status` right after
//! is clean and has nothing to re-read.
//!
//! **Slow path.** When a checkout could write anything but the raw blobs
//! ([`attrs`]: filters, LFS, `ident`, CRLF conversion, working-tree
//! encodings, `core.symlinks=false`, sparse checkout, submodule recursion),
//! or the reader cannot read the repository or the tree, `git worktree add`
//! does the checkout (filters run, hooks do not) and the result is
//! registered. The output says which path ran and why.
//!
//! **Record.** A `creating` record (schema 2) is written before anything
//! outside the store is touched; it names the staging container and the git
//! scratch. The record becomes `ready` (backend `created`) only after git is
//! attached. See the crash rules below.
//!
//! **Interrupted.** A crash before the rename leaves the target absent, the
//! staging container (inert: nothing reads it) and the `creating` record;
//! `ws new <name> --abandon` removes both, `--continue` removes the container
//! and starts the tree again. A crash after the rename leaves the whole tree
//! at the target with its marker. Every resume asks one rule first
//! ([`own::ownership`], shared with `ws restore`): what git holds at the
//! target is this run's only when its registration carries the run's lock
//! (`ckpt <nonce>`, on from the `git worktree add` until the record is
//! `ready`), at the planned ref and commit, with no other `.git` there.
//! Then `--continue` finishes git (resuming the `ws restore` attach where it
//! stopped; the index is filled while the registration is still in the
//! scratch, before its `.git` moves into the tree, so git never works in the
//! tree without one: H157) and the record. Anything else is never finished:
//! `--continue` names only `--abandon`. `--abandon` lets go in every state
//! ([`own::release`]), a tree this run provably made included: the record
//! and the run's own lock go, ckpt's marker is removed, and the tree, its
//! branch, its commits and any `.git` stay as they are. A plain rerun names
//! the interrupted operation and refuses.
//!
//! **Nothing placed is ever deleted.** The staging container only ever holds
//! a tree that was never public; no code path moves a placed tree back into
//! one. When git refuses after the rename (a branch made meanwhile), ckpt
//! lets go of the tree the same way and says what is there (HAZARDS H148).

pub mod attrs;
pub mod import;
pub mod index;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{lexical_resolve, PlatformRootedDir, PublishOptions};
use checkpoint_gitread::{GitRepo, Limits, Oid, Reason, MODE_GITLINK, MODE_LINK};
use checkpoint_history::StoreReader;
use checkpoint_reconcile::manifest::ManifestEntry;
use checkpoint_reconcile::{fresh_plan, write_fresh_tree, Durability, FreshOptions, TreeManifest};
use checkpoint_store::seam::crash_point;
use checkpoint_store::{random_bytes_from, GetrandomSource};

use crate::git::{run as git_run, run_writing};
use crate::registry::{
    now_iso, read_marker_at, validate_name, CreateInfo, Record, Registry, BACKEND_CREATED,
    CREATE_DONE, CREATE_INTENT, MARKER_FILE, STATE_CREATING, STATE_READY,
};
use crate::restore::git::{Attach, GitOutcome, Scratch};
use import::{GitTree, TreeVerdict};

mod execute;
mod fast;
mod holds;
mod own;
mod plan;
mod slow;
mod target;

pub(crate) use execute::checkpoint_for;
pub use execute::execute;
pub(crate) use fast::GitChecked;
pub use plan::plan;
pub(crate) use plan::{checkout_transforms, manifest_for_checkout, plan_source, AttrCheck};
pub(crate) use target::{check_new_branch, umask};
pub use target::{default_target, workspaces_dir, SLOT_PREFIX};
use {execute::*, fast::*, holds::*, own::*, slow::*, target::*};

/// Every staging container and git scratch `ws new` makes starts with this.
pub const STAGING_PREFIX: &str = ".ckpt-wsnew-";
/// Schema of the `--json` documents.
pub const NEW_SCHEMA: i64 = 1;

/// Which branch the worktree is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchChoice {
    /// A new branch named like the workspace.
    Default,
    /// A new branch with this name.
    Named(String),
    /// No branch: HEAD detached at the commit.
    Detach,
}

/// Resuming an interrupted `ws new`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resume {
    No,
    Continue,
    Abandon,
}

/// What the owner asked for, and where the project is.
#[derive(Debug, Clone)]
pub struct NewRequest {
    pub store: PathBuf,
    /// The project's git work tree (the store's parent).
    pub project_root: PathBuf,
    pub project_id: Option<String>,
    pub root_id: Option<String>,
    pub name: String,
    pub rev: Option<String>,
    pub branch: BranchChoice,
    pub path: Option<PathBuf>,
    pub durability: Durability,
    pub threads: usize,
    pub resume: Resume,
}

/// How the files get there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Method {
    /// From the store, by the fresh-tree writer.
    Fast,
    /// `git worktree add`, because of `reason`.
    Git { reason: String },
}

impl Method {
    pub fn word(&self) -> &'static str {
        match self {
            Method::Fast => "fast",
            Method::Git { .. } => "git",
        }
    }
}

/// Everything decided before anything is written.
pub struct NewPlan {
    pub request: NewRequest,
    pub rev: String,
    pub commit: String,
    pub branch: Option<String>,
    pub new_branch: bool,
    pub common_dir: PathBuf,
    pub target: PathBuf,
    /// The default workspaces directory, to be made (it does not exist yet).
    pub make_parent: bool,
    pub method: Method,
    /// Fast path: the tree, and the checkpoint already holding it.
    pub(crate) tree: Option<GitTree>,
    pub(crate) cached: Option<(String, TreeManifest)>,
    pub(crate) repo: Option<GitRepo>,
    /// An interrupted `ws new` of this name being resumed.
    pub resume: Option<Record>,
    pub notes: Vec<String>,
    /// Milliseconds spent planning (revision, tree, attributes, cache).
    pub plan_ms: u64,
    /// Where the planning time went.
    pub plan_steps: Vec<(&'static str, u64)>,
}

impl NewPlan {
    /// Whether the tree's checkpoint is already in the store.
    pub fn cached_checkpoint(&self) -> Option<&str> {
        self.cached.as_ref().map(|(id, _)| id.as_str())
    }

    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("schema", JsonValue::Int(NEW_SCHEMA));
        o.set("dry_run", JsonValue::Bool(true));
        o.set("name", JsonValue::from(self.request.name.as_str()));
        o.set(
            "target",
            JsonValue::from(self.target.to_string_lossy().as_ref()),
        );
        o.set("rev", JsonValue::from(self.rev.as_str()));
        o.set("commit", JsonValue::from(self.commit.as_str()));
        o.set(
            "branch",
            self.branch
                .as_deref()
                .map_or(JsonValue::Null, JsonValue::from),
        );
        o.set("method", JsonValue::from(self.method.word()));
        if let Method::Git { reason } = &self.method {
            o.set("fallback_reason", JsonValue::from(reason.as_str()));
        }
        o.set(
            "cached_checkpoint",
            self.cached_checkpoint()
                .map_or(JsonValue::Null, JsonValue::from),
        );
        o.set("resume", JsonValue::Bool(self.resume.is_some()));
        o.set(
            "notes",
            JsonValue::Array(
                self.notes
                    .iter()
                    .map(|n| JsonValue::from(n.as_str()))
                    .collect(),
            ),
        );
        JsonValue::Object(o)
    }
}

/// What `ws new` did.
#[derive(Debug, Clone)]
pub struct NewReport {
    pub record: Record,
    pub method: Method,
    pub commit: String,
    pub branch: Option<String>,
    pub checkpoint: Option<String>,
    /// The tree was imported by this run (not found in the cache).
    pub imported: bool,
    pub files: u64,
    pub links: u64,
    pub bytes: u64,
    pub synced: bool,
    pub resumed: bool,
    pub git: GitOutcome,
    /// The index came from the stat data of this run (`true`) or from `git
    /// read-tree` (`false`).
    pub index_prepared: bool,
    /// Milliseconds: plan, import, write (stage + place), git, record, total.
    pub timings: Vec<(&'static str, u64)>,
    pub notes: Vec<String>,
}

impl NewReport {
    pub fn to_json(&self) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("schema", JsonValue::Int(NEW_SCHEMA));
        o.set("dry_run", JsonValue::Bool(false));
        let mut record = self.record.to_json().into_object().unwrap_or_default();
        record.remove("marker_nonce");
        o.set("workspace", JsonValue::Object(record));
        o.set("method", JsonValue::from(self.method.word()));
        if let Method::Git { reason } = &self.method {
            o.set("fallback_reason", JsonValue::from(reason.as_str()));
        }
        o.set("commit", JsonValue::from(self.commit.as_str()));
        o.set(
            "branch",
            self.branch
                .as_deref()
                .map_or(JsonValue::Null, JsonValue::from),
        );
        o.set(
            "checkpoint",
            self.checkpoint
                .as_deref()
                .map_or(JsonValue::Null, JsonValue::from),
        );
        o.set("imported", JsonValue::Bool(self.imported));
        o.set("files", JsonValue::Int(self.files as i64));
        o.set("links", JsonValue::Int(self.links as i64));
        o.set("bytes", JsonValue::Int(self.bytes as i64));
        o.set("synced", JsonValue::Bool(self.synced));
        o.set("resumed", JsonValue::Bool(self.resumed));
        o.set("index_prepared", JsonValue::Bool(self.index_prepared));
        o.set("git", self.git.to_json());
        let mut timings = JsonObject::new();
        for (name, ms) in &self.timings {
            timings.set(*name, JsonValue::Int(*ms as i64));
        }
        o.set("elapsed_ms", JsonValue::Object(timings));
        o.set(
            "notes",
            JsonValue::Array(
                self.notes
                    .iter()
                    .map(|n| JsonValue::from(n.as_str()))
                    .collect(),
            ),
        );
        JsonValue::Object(o)
    }
}

fn fail(code: &'static str, message: impl Into<String>) -> CheckpointError {
    refusal(code, message, JsonObject::new())
}

pub(crate) fn new_hex(bytes: usize) -> Result<String, CheckpointError> {
    Ok(random_bytes_from(&GetrandomSource, bytes)?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

pub(crate) fn git_text(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).trim().to_string()
}

/// The reader's limits for `ws new`: generous time and memory (the import
/// reads every blob), the default object cap.
pub(crate) fn limits() -> Limits {
    Limits {
        time: Duration::from_secs(600),
        ..Limits::default()
    }
}

/// The run, carrying what it made.
struct Run<'r> {
    registry: &'r Registry,
    plan: NewPlan,
    record: Record,
    timings: Vec<(&'static str, u64)>,
    notes: Vec<String>,
}

impl Run<'_> {
    fn create(&self) -> &CreateInfo {
        self.record
            .create
            .as_ref()
            .expect("a ws new record has its create object")
    }

    fn target_name(&self) -> String {
        self.plan
            .target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string()
    }

    fn parent_path(&self) -> PathBuf {
        self.plan
            .target
            .parent()
            .unwrap_or(&self.plan.target)
            .to_path_buf()
    }

    fn staging_name(&self) -> Option<String> {
        self.create()
            .staging
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .map(str::to_string)
    }

    fn git_temp_name(&self) -> String {
        self.create()
            .git_temp
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{STAGING_PREFIX}{}-git", self.record.workspace_id))
    }

    /// Whether the tree at the target is the one this operation placed.
    fn placed(&self) -> bool {
        let Ok(tree) = PlatformRootedDir::open(&self.plan.target) else {
            return false;
        };
        matches!(read_marker_at(&tree), Ok(Some(m))
            if m.workspace_id == self.record.workspace_id
                && m.marker_nonce == self.create().marker_nonce)
    }

    /// A placement this operation began (its sentinel is in the staging
    /// container) is finished before anything else: a tree still in the
    /// container (the run stopped at the rename, or a power loss undid an
    /// unsynced one) is renamed to the target when the target is free, and
    /// refused, both kept and named, when it is not. Never deletes a file.
    fn recover_placing(&self) -> Result<Option<String>, CheckpointError> {
        let Some(sname) = self.staging_name() else {
            return Ok(None);
        };
        let Ok(parent) = PlatformRootedDir::open(&self.parent_path()) else {
            return Ok(None);
        };
        let sentinel = format!("{sname}/{PLACING}");
        if matches!(parent.metadata(&sentinel), Ok(None)) {
            return Ok(None);
        }
        let staged = format!("{sname}/tree");
        let target = self.target_name();
        let mut note = None;
        if !matches!(parent.metadata(&staged), Ok(None)) {
            if !matches!(parent.metadata(&target), Ok(None)) {
                return Err(fail(
                    "ws/new-placing-blocked",
                    format!(
                        "this workspace's tree was being placed and is still in {}, and {} is \
                         taken meanwhile; nothing was touched. Move one of them, then run the \
                         command again",
                        self.parent_path().join(&staged).display(),
                        self.plan.target.display()
                    ),
                ));
            }
            parent.rename_noreplace(&staged, &target)?;
            parent.sync_directory("").map_err(|err| {
                fail(
                    "ws/new-placed-not-durable",
                    format!(
                        "the tree was placed at {} but the directory could not be synced ({})",
                        self.plan.target.display(),
                        err.message
                    ),
                )
            })?;
            note = Some(format!(
                "the placement an earlier run began was finished: the tree is at {}",
                self.plan.target.display()
            ));
        }
        parent.remove_entry(&sentinel)?;
        let _ = parent.remove_empty_dir(&sname);
        Ok(note)
    }

    /// Remove this operation's staging container, through handles, when it
    /// is there. `Ok(false)`: nothing was there.
    ///
    /// A staging container only ever holds a tree that was never public: no
    /// code path renames a placed tree into one (H148). As defence in depth
    /// this refuses unless the record is still before placement (phase
    /// `intent`) and the target does not hold this operation's tree; and a
    /// container met after placement is only ever `rmdir`ed (empty), never
    /// emptied.
    fn remove_staging(&self) -> Result<bool, CheckpointError> {
        // Nothing to remove is nothing to refuse (review round 7, finding 3).
        let left = self.staging_name().is_some_and(|name| {
            PlatformRootedDir::open(&self.parent_path())
                .map(|parent| !matches!(parent.metadata(&name), Ok(None)))
                .unwrap_or(false)
        });
        if !left {
            return Ok(false);
        }
        if self.create().phase != CREATE_INTENT {
            return Err(fail(
                "ws/new-staging-refused",
                format!(
                    "the record of this `ws new` is in phase {:?}, not before placement, so its \
                     staging directory is not removed; look at it, then remove it yourself",
                    self.create().phase
                ),
            ));
        }
        if self.placed() {
            if let (Some(name), Ok(parent)) = (
                self.staging_name(),
                PlatformRootedDir::open(&self.parent_path()),
            ) {
                let _ = parent.remove_empty_dir(&name);
            }
            return Ok(false);
        }
        if let (Some(name), Ok(parent)) = (
            self.staging_name(),
            PlatformRootedDir::open(&self.parent_path()),
        ) {
            if !matches!(parent.metadata(&format!("{name}/{PLACING}")), Ok(None)) {
                return Err(fail(
                    "ws/new-staging-refused",
                    format!(
                        "{} holds a tree that was being placed; it is not removed",
                        self.parent_path().join(&name).display()
                    ),
                ));
            }
        }
        let Some(name) = self.staging_name() else {
            return Ok(false);
        };
        let parent = match PlatformRootedDir::open(&self.parent_path()) {
            Ok(parent) => parent,
            Err(_) => return Ok(false),
        };
        if parent.metadata(&name)?.is_none() {
            return Ok(false);
        }
        let container = parent.open_child_root(&name)?;
        crate::reclaim::delete::remove_contents(&container, &mut |_| {})?;
        drop(container);
        parent.remove_empty_dir(&name)?;
        Ok(true)
    }
}

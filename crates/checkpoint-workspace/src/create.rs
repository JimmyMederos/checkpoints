//! `ckpt ws new`: a new agent workspace, faster than `git worktree add`, as a
//! real linked worktree registered for the whole `ws` lifecycle.
//!
//! ```text
//! ckpt ws new <name> [--rev <git-rev>] [--branch <b> | --detach] [--path <dir>]
//!                    [--sync] [--dry-run] [--json] [--continue | --abandon]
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
//! made), with the empty directory of every gitlink. Each file's stat,
//! taken on the descriptor it was written through after its last change
//! (each link's by `lstat`), still inside the container, goes into the
//! index ([`index`]), which becomes the private registration's own; the
//! workspace marker is written after, as on the slow path. No repository
//! filter or hook runs at any point. `git status` right after is clean and
//! has nothing to re-read.
//!
//! **Slow path.** When a checkout could write anything but the raw blobs
//! ([`attrs`]: filters, LFS, `ident`, CRLF conversion, working-tree
//! encodings, `core.symlinks=false`, sparse checkout, submodule recursion),
//! or the reader cannot read the repository or the tree, git does the
//! checkout into the same private container through the run's private
//! registration (`GIT_DIR=<P> GIT_WORK_TREE=<S>/tree git read-tree -u
//! --reset`: filters run, hooks do not). The output says which path ran and
//! why.
//!
//! **Registration, then placement** ([`crate::register`]; the design is the
//! atomic registration of 2026-11-05). ckpt never runs `git worktree add` or
//! `git worktree repair`: the registration is built privately under
//! `<common>/ckpt-staging/`, the branch made create-only, the registration
//! published with one no-replace rename into `<common>/worktrees/`, and the
//! tree placed with one no-replace rename behind a durable `placing`
//! sentinel. Each step is recorded before it is taken.
//!
//! **Record.** A `creating` record (schema 2) is written before anything
//! outside the store is touched; it names the staging container and the
//! private registration. The record becomes `ready` (backend `created`) only
//! once the tree is placed and its links are proven, and ckpt's lock (`ckpt
//! <nonce>`) is removed last.
//!
//! **Interrupted.** `--continue` and `--abandon` decide in one place,
//! [`crate::register::resume`], from the record's phase and read-only
//! evidence. Before the sentinel the tree was never public: what is private
//! is built again or removed. After it nothing of the tree is deleted or
//! rewritten: `--continue` only places a tree still in staging and finishes
//! one whose `.git` and registration name each other with the planned HEAD;
//! anything else names only `--abandon`, which removes ckpt's lock and
//! marker and keeps the rest (HAZARDS H148, H155). A plain rerun names the
//! interrupted operation and refuses.

pub mod attrs;
pub mod import;
pub mod index;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{lexical_resolve, PlatformRootedDir};
use checkpoint_gitread::{GitRepo, Limits, Oid, Reason, MODE_GITLINK, MODE_LINK};
use checkpoint_history::StoreReader;
use checkpoint_reconcile::manifest::ManifestEntry;
use checkpoint_reconcile::{
    fresh_plan, write_fresh_tree_stat, Durability, FreshOptions, TreeManifest,
};
use checkpoint_store::seam::crash_point;
use checkpoint_store::{random_bytes_from, GetrandomSource};

use crate::git::run as git_run;
use crate::registry::{
    now_iso, read_marker_at, validate_name, CreateInfo, Record, Registry, BACKEND_CREATED,
    CREATE_DONE, CREATE_INTENT, MARKER_FILE, STATE_CREATING, STATE_READY,
};
use crate::restore::git::GitOutcome;
use crate::staging;
use import::{GitTree, TreeVerdict};

mod abandon;
#[cfg(target_os = "macos")]
mod darwin;
mod execute;
mod fast;
mod flow;
mod held;
mod plan;
mod reach;
mod slow;
mod target;
#[cfg(windows)]
mod windows;
mod work;

const INTERRUPTED_ON_MACOS: &str =
    "Workspace recovery is unavailable on macOS. Keep the artifacts and use another workspace name.";

pub(crate) use attrs::{checkout_transforms, AttrCheck};
pub use execute::execute;
pub(crate) use execute::{checkpoint_for, real_store};
pub(crate) use fast::GitChecked;
pub(crate) use held::MOST;
pub(crate) use plan::{manifest_for_checkout, plan_source, refuse_unregistrable};
pub use plan::{plan, plan_auto, preview};
pub(crate) use reach::{some, with_the_way_on};
#[cfg(windows)]
pub(crate) use target::admit_parent;
use target::refuse_tracked_reserved;
pub(crate) use target::{check_new_branch, umask};
pub use target::{default_target, workspaces_dir, SLOT_PREFIX};
#[cfg(windows)]
pub(crate) use windows::access;
#[cfg(windows)]
pub use windows::Access;
pub(crate) use work::cut_short;
use {execute::*, fast::*, flow::*, slow::*, target::*};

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
    /// `threads` was asked for (`--threads`). Otherwise the fast path may
    /// use more writers for a large tree ([`create::fast`]'s
    /// `writer_threads`).
    pub threads_explicit: bool,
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
    /// Of a resume: where its repository is now.
    pub(crate) reach: reach::Reach,
    /// A workspace of the project is ready and released (one a recycle
    /// could take), as the plan's listing of the registry found.
    pub released: bool,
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
    /// Who may use the workspace's folder; `None` when there is no workspace.
    #[cfg(windows)]
    pub access: Option<Access>,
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
        if let Some(grant) = self.opened_with() {
            o.set(
                "access",
                JsonValue::Object(JsonObject::from([
                    ("private", JsonValue::Bool(true)),
                    ("grant", JsonValue::from(grant.as_str())),
                ])),
            );
        } else if let Some(why) = self.access_changed() {
            o.set(
                "access",
                JsonValue::Object(JsonObject::from([
                    ("private", JsonValue::Bool(false)),
                    ("reason", JsonValue::from(why)),
                ])),
            );
        }
        JsonValue::Object(o)
    }

    /// On Windows `ws new` makes the workspace's folder private to the user
    /// and the system, which the folder beside it need not be: the command
    /// that lets another account, named in `ACCOUNT`'s place, read it. `None`
    /// elsewhere, and when the folder is not private (any more): see
    /// [`Self::access_changed`].
    pub fn opened_with(&self) -> Option<String> {
        #[cfg(windows)]
        if self.access == Some(Access::Private) {
            return Some(format!(
                "icacls {} /grant 'ACCOUNT:(OI)(CI)(RX)'",
                checkpoint_format::shell_quote(&self.record.path)
            ));
        }
        None
    }

    /// Why the workspace's folder is not private to the user, as `ws new` makes
    /// it on Windows: somebody changed that while the run was stopped.
    pub fn access_changed(&self) -> Option<&str> {
        #[cfg(windows)]
        if let Some(Access::Changed(why)) = &self.access {
            return Some(why);
        }
        None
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
    #[cfg(target_os = "macos")]
    darwin: Option<darwin::Creation>,
    /// The folder the workspace goes into, held since the run began or made it.
    #[cfg(windows)]
    parent: Option<PlatformRootedDir>,
}

impl Run<'_> {
    fn store_authority(&self) -> Result<PlatformRootedDir, CheckpointError> {
        #[cfg(target_os = "macos")]
        return self.darwin().store.try_clone();
        #[cfg(not(target_os = "macos"))]
        PlatformRootedDir::open(self.registry.store())
    }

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
        let Some(name) = self.staging_name() else {
            return Ok(false);
        };
        let parent = match PlatformRootedDir::open(&self.parent_path()) {
            Ok(parent) => parent,
            Err(_) if staging::gone(&self.parent_path().join(&name)) => return Ok(false),
            Err(err) => return Err(err),
        };
        if parent.metadata(&name)?.is_none() {
            return Ok(false);
        }
        // With its sentinel the tree may have been public (R3.1): never.
        if parent
            .metadata(&format!("{name}/{}", crate::register::evidence::SENTINEL))?
            .is_some()
        {
            return Err(fail(
                "ws/new-staging-refused",
                format!(
                    "{} holds a tree that was being placed; it is not removed",
                    self.parent_path().join(&name).display()
                ),
            ));
        }
        // Private since it was made (B5): a container whose owner or access
        // list changed since is reported, never emptied, and so is one that
        // something was mounted on.
        let container = staging::reopen_to_empty(&parent, &self.parent_path(), &name)?;
        crate::reclaim::delete::remove_contents(&container, &mut |_| {})?;
        drop(container);
        staging::remove_emptied(&parent, &name)?;
        Ok(true)
    }
}

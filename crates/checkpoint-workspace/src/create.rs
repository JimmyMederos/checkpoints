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
//! at the target with its marker: `--continue` attaches git (resuming the
//! `ws restore` attach where it stopped; the index is then filled by `git
//! read-tree`, never from stat data this run did not take) and readies the
//! record; `--abandon` refuses (the tree is in place: finish, then reclaim
//! it). A plain rerun names the interrupted operation and refuses.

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
    CREATE_DONE, CREATE_INTENT, CREATE_TAKING_BACK, MARKER_FILE, STATE_CREATING, STATE_READY,
    STATE_RECLAIMED,
};
use crate::restore::git::{Attach, GitOutcome, Scratch};
use import::{GitTree, TreeVerdict};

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
    tree: Option<GitTree>,
    cached: Option<(String, TreeManifest)>,
    repo: Option<GitRepo>,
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

fn new_hex(bytes: usize) -> Result<String, CheckpointError> {
    Ok(random_bytes_from(&GetrandomSource, bytes)?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn git_text(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).trim().to_string()
}

/// The reader's limits for `ws new`: generous time and memory (the import
/// reads every blob), the default object cap.
fn limits() -> Limits {
    Limits {
        time: Duration::from_secs(600),
        ..Limits::default()
    }
}

/// The default target: `<project parent>/<project name>.ws/<name>`.
pub fn default_target(project_root: &Path, name: &str) -> Option<PathBuf> {
    let base = project_root.file_name()?.to_str()?;
    Some(project_root.with_file_name(format!("{base}.ws")).join(name))
}

/// The parent must be a directory other users cannot rename entries in.
fn refuse_unsafe_parent(parent: &Path) -> Result<(), CheckpointError> {
    let meta = std::fs::metadata(parent).map_err(|err| {
        fail(
            "ws/new-no-parent",
            format!(
                "{} does not exist or cannot be read ({err}); ws new creates only the \
                 workspace directory itself (and the default <project>.ws directory)",
                parent.display()
            ),
        )
    })?;
    if !meta.is_dir() {
        return Err(fail(
            "ws/new-no-parent",
            format!("{} is not a directory", parent.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.mode();
        let me = std::fs::metadata("/proc/self").ok().map(|m| m.uid());
        let foreign_owner = me.is_some_and(|me| meta.uid() != me && meta.uid() != 0);
        let world_renames = mode & 0o002 != 0 && mode & 0o1000 == 0;
        if foreign_owner || world_renames {
            return Err(fail(
                "ws/new-parent-unsafe",
                format!(
                    "{} is {}, so another user could rename the new tree or its staging \
                     directory while it is written; choose a directory only you control",
                    parent.display(),
                    if foreign_owner {
                        "owned by another user"
                    } else {
                        "writable by everyone without the sticky bit"
                    }
                ),
            ));
        }
    }
    Ok(())
}

/// `<raw>` absolute, its parent's symlinks resolved, its own name kept.
fn resolve_target(raw: &Path) -> Result<(PathBuf, bool), CheckpointError> {
    let absolute = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| fail("ws/new-target-invalid", e.to_string()))?
            .join(raw)
    };
    let lexical = lexical_resolve(&absolute);
    let (Some(parent), Some(name)) = (lexical.parent(), lexical.file_name()) else {
        return Err(fail(
            "ws/new-target-invalid",
            format!("{} names no new directory", raw.display()),
        ));
    };
    if name.to_str().is_none() {
        return Err(fail(
            "ws/new-target-invalid",
            format!("{} is not valid UTF-8", raw.display()),
        ));
    }
    match std::fs::canonicalize(parent) {
        Ok(real) => Ok((real.join(name), false)),
        Err(_) => {
            // The default `.ws` directory may not exist yet: its own parent
            // must.
            let grand = parent.parent().and_then(|g| std::fs::canonicalize(g).ok());
            match (grand, parent.file_name()) {
                (Some(grand), Some(dir)) => Ok((grand.join(dir).join(name), true)),
                _ => Err(fail(
                    "ws/new-no-parent",
                    format!("{} does not exist", parent.display()),
                )),
            }
        }
    }
}

/// The current process umask (git applies it to every file it creates).
fn umask() -> u32 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(value) = line.strip_prefix("Umask:") {
                    if let Ok(mask) = u32::from_str_radix(value.trim(), 8) {
                        return mask & 0o777;
                    }
                }
            }
        }
    }
    0o022
}

/// `git rev-parse` for what the in-process reader does not evaluate.
fn rev_parse(root: &Path, rev: &str) -> Result<Option<String>, CheckpointError> {
    let spec = format!("{rev}^{{commit}}");
    match git_run(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
    ) {
        Ok(out) => {
            let text = git_text(out);
            // SHA-1 (40) or SHA-256 (64) object ids.
            if (text.len() == 40 || text.len() == 64) && text.bytes().all(|c| c.is_ascii_hexdigit())
            {
                Ok(Some(text))
            } else {
                Ok(None)
            }
        }
        Err(crate::git::GitError::Failed { .. }) => Ok(None),
        Err(err) => Err(fail(
            "ws/new-git-unavailable",
            format!("git could not resolve {rev:?}: {}", err.reason()),
        )),
    }
}

/// Refuse a new branch `git worktree add -b` would refuse; see the plan.
fn check_new_branch(project: &Path, branch: &str) -> Result<(), CheckpointError> {
    let refuse = |code: &'static str, why: String| {
        refusal(
            code,
            why,
            JsonObject::from([("branch", JsonValue::from(branch))]),
        )
    };
    match git_run(project, &["check-ref-format", "--branch", branch]) {
        Ok(out) if String::from_utf8_lossy(&out).trim() == branch => {}
        Ok(_) | Err(crate::git::GitError::Failed { .. }) => {
            return Err(refuse(
                "ws/new-bad-branch",
                format!(
                    "{branch:?} is not a branch name git accepts as written; name one with \
                     --branch, or use --detach"
                ),
            ))
        }
        Err(err) => {
            return Err(fail(
                "ws/new-git-unavailable",
                format!("git could not check the branch name: {}", err.reason()),
            ))
        }
    }
    // The branch itself and every ref below it (`for-each-ref` matches a
    // pattern and everything under it), and each of its ancestors.
    let full = format!("refs/heads/{branch}");
    let mut patterns = vec![full.clone()];
    let mut at = full.as_str();
    while let Some((up, _)) = at.rsplit_once('/') {
        if up == "refs/heads" {
            break;
        }
        patterns.push(up.to_string());
        at = up;
    }
    let mut args = vec!["for-each-ref", "--format=%(refname)"];
    args.extend(patterns.iter().map(String::as_str));
    let out = git_run(project, &args).map_err(|err| {
        fail(
            "ws/new-git-unavailable",
            format!("git could not list the branches: {}", err.reason()),
        )
    })?;
    for line in git_text(out).lines() {
        if line == full {
            return Err(refuse(
                "ws/new-branch-exists",
                format!(
                    "branch {branch} already exists; name a new one with --branch <name>, or \
                     use --detach"
                ),
            ));
        }
        if line.starts_with(&format!("{full}/")) || full.starts_with(&format!("{line}/")) {
            return Err(refuse(
                "ws/new-branch-conflict",
                format!(
                    "branch {branch} cannot be created next to the existing ref {line} (one \
                     would have to be a directory of the other); name another with --branch, \
                     or use --detach"
                ),
            ));
        }
    }
    let out = git_run(project, &["worktree", "list", "--porcelain"]).map_err(|err| {
        fail(
            "ws/new-git-unavailable",
            format!("git could not list the worktrees: {}", err.reason()),
        )
    })?;
    if git_text(out)
        .lines()
        .any(|l| l.strip_prefix("branch ") == Some(full.as_str()))
    {
        return Err(refuse(
            "ws/new-branch-exists",
            format!("branch {branch} is checked out (unborn) in another worktree"),
        ));
    }
    Ok(())
}

/// Plan `ws new` (reads only; writes nothing).
pub fn plan(registry: &Registry, request: NewRequest) -> Result<NewPlan, CheckpointError> {
    let started = Instant::now();
    validate_name(&request.name)?;
    let listing = registry.list()?;
    let interrupted = listing
        .records
        .iter()
        .find(|r| r.name == request.name && r.state == STATE_CREATING)
        .cloned();
    if let Some(record) = listing
        .records
        .iter()
        .find(|r| r.name == request.name && r.state != STATE_RECLAIMED && r.state != STATE_CREATING)
    {
        return Err(refusal(
            "ws/name-taken",
            format!(
                "a workspace named `{}` is already registered ({}, {})",
                record.name, record.workspace_id, record.state
            ),
            JsonObject::from([("name", JsonValue::from(record.name.as_str()))]),
        ));
    }
    match (&interrupted, request.resume) {
        (Some(record), Resume::No) => {
            let create = record.create.as_ref();
            return Err(refusal(
                "ws/new-interrupted",
                format!(
                    "an earlier `ws new {}` (into {}) did not finish. Run `ckpt ws new {} \
                     --continue` to finish it, or `ckpt ws new {} --abandon` to undo it",
                    record.name, record.path, record.name, record.name
                ),
                JsonObject::from([
                    (
                        "workspace_id",
                        JsonValue::from(record.workspace_id.as_str()),
                    ),
                    (
                        "op",
                        create.map_or(JsonValue::Null, |c| JsonValue::from(c.op.as_str())),
                    ),
                ]),
            ));
        }
        (None, Resume::Continue | Resume::Abandon) => {
            return Err(fail(
                "ws/new-nothing-to-resume",
                format!(
                    "no unfinished `ws new {}` is recorded; nothing to continue or abandon",
                    request.name
                ),
            ));
        }
        _ => {}
    }
    if let (Some(record), Some(create)) = (
        &interrupted,
        interrupted.as_ref().and_then(|r| r.create.clone()),
    ) {
        // Resuming: everything comes from the record.
        let method = if create.method == "fast" {
            Method::Fast
        } else {
            Method::Git {
                reason: "the interrupted run used git".to_string(),
            }
        };
        let mut plan = NewPlan {
            rev: create.rev.clone(),
            commit: create.commit.clone(),
            branch: create.branch.clone(),
            new_branch: create.new_branch,
            common_dir: PathBuf::from(&create.common_dir),
            target: PathBuf::from(&record.path),
            // The default workspaces directory, if the interrupted run did
            // not get as far as making it.
            make_parent: Path::new(&record.path)
                .parent()
                .is_some_and(|p| std::fs::symlink_metadata(p).is_err()),
            method,
            tree: None,
            cached: None,
            repo: None,
            resume: Some(record.clone()),
            notes: Vec::new(),
            plan_ms: 0,
            plan_steps: Vec::new(),
            request,
        };
        if plan.request.resume == Resume::Continue && plan.method == Method::Fast {
            let root = PlatformRootedDir::open(&plan.request.project_root)?;
            let repo = GitRepo::open(&root, limits()).map_err(|e| {
                fail(
                    "ws/new-resume-unreadable",
                    format!("the repository cannot be read to finish ({e})"),
                )
            })?;
            let commit = Oid::from_hex(create.commit.as_bytes()).ok_or_else(|| {
                fail(
                    "ws/new-resume-unreadable",
                    "the recorded commit is not an id",
                )
            })?;
            match import::read_tree(&repo, commit)? {
                TreeVerdict::Ok(tree) => {
                    // A tree not yet written is judged again: a conversion
                    // configured since the interrupted run would make the
                    // fast path write the wrong bytes now.
                    let placed = PlatformRootedDir::open(Path::new(&record.path))
                        .ok()
                        .and_then(|t| read_marker_at(&t).ok().flatten())
                        .is_some_and(|m| m.workspace_id == record.workspace_id);
                    if !placed {
                        if let Some(why) = checkout_transforms(
                            &plan.request.project_root,
                            &plan.common_dir,
                            &tree,
                            Some({
                                let mut check = AttrCheck::start(
                                    &plan.request.project_root,
                                    &plan.request.store,
                                    tree.tree.to_hex(),
                                );
                                check.send_paths(&tree);
                                check
                            }),
                        ) {
                            return Err(fail(
                                "ws/new-resume-changed",
                                format!(
                                    "a checkout of this commit would now be converted ({why}); \
                                     `ckpt ws new {} --abandon`, then run ws new again",
                                    record.name
                                ),
                            ));
                        }
                    }
                    plan.cached = import::lookup(&plan.request.store, &repo, &tree);
                    plan.tree = Some(tree);
                }
                TreeVerdict::Fallback(why) => {
                    return Err(fail(
                        "ws/new-resume-unreadable",
                        format!("the commit's tree cannot be read to finish ({why})"),
                    ))
                }
            }
            plan.repo = Some(repo);
        }
        plan.plan_ms = started.elapsed().as_millis() as u64;
        return Ok(plan);
    }

    let project = &request.project_root;
    let rev = request.rev.clone().unwrap_or_else(|| "HEAD".to_string());
    let mut notes = Vec::new();
    let mut fallback: Option<String> = None;
    let repo = match PlatformRootedDir::open(project)
        .map_err(|e| e.message)
        .and_then(|root| {
            GitRepo::open(&root, limits()).map_err(|e| {
                if e.reason == Reason::Sha256 {
                    "the repository uses SHA-256 object ids (extensions.objectFormat = sha256), \
                     which the in-process reader does not read"
                        .to_string()
                } else {
                    e.to_string()
                }
            })
        }) {
        Ok(repo) => Some(repo),
        Err(why) => {
            fallback = Some(format!("the repository cannot be read in-process ({why})"));
            None
        }
    };
    // 1. The commit. What the reader cannot answer (other syntax, a
    // pseudo-ref, a name it does not find) git answers.
    let no_such = || {
        refusal(
            "ws/new-no-such-rev",
            format!("{rev:?} names no commit in {}", project.display()),
            JsonObject::from([("rev", JsonValue::from(rev.as_str()))]),
        )
    };
    let commit = match repo.as_ref().map(|r| r.resolve_commit(&rev)) {
        Some(Ok(Some(oid))) => oid.to_hex(),
        Some(Err(err)) if err.reason != Reason::Unsupported => {
            // The reader refuses this repository form: git answers instead.
            fallback.get_or_insert(format!(
                "the revision cannot be read in-process ({}: {})",
                err.reason.code(),
                err.detail
            ));
            rev_parse(project, &rev)?.ok_or_else(no_such)?
        }
        _ => {
            let found = rev_parse(project, &rev)?.ok_or_else(no_such)?;
            if repo.is_some() {
                notes.push(format!("{rev:?} was resolved by `git rev-parse`"));
            }
            found
        }
    };
    // The attribute question goes to git on its own thread now (it costs
    // tens of milliseconds) and is answered after the tree walk and the
    // cache lookup.
    let attr_check = match (&repo, &fallback) {
        (Some(repo), None) => Oid::from_hex(commit.as_bytes())
            .and_then(|oid| repo.commit_tree(&oid).ok())
            .map(|tree| AttrCheck::start(project, &request.store, tree.to_hex())),
        _ => None,
    };
    // 2. The branch: a name git accepts, that no ref holds, that is not
    // the prefix or the extension of a ref (`agent` against `agent/x`),
    // and that no worktree has checked out (an unborn branch): everything
    // `git worktree add -b` would refuse, refused here before anything is
    // written.
    let (branch, new_branch) = match &request.branch {
        BranchChoice::Detach => (None, false),
        BranchChoice::Default => (Some(request.name.clone()), true),
        BranchChoice::Named(b) => (Some(b.clone()), true),
    };
    // Three git calls: asked on a thread of their own, answered at the end
    // of the plan.
    let branch_check = branch.clone().map(|branch| {
        let project = project.clone();
        std::thread::spawn(move || check_new_branch(&project, &branch))
    });
    // 3. The repository's common directory.
    let common_dir = match &repo {
        Some(repo) => {
            let text = &repo.location().common_dir_text;
            let path = Path::new(text);
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                project.join(path)
            };
            std::fs::canonicalize(&path).unwrap_or(path)
        }
        None => {
            let out = git_run(
                project,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .map_err(|e| {
                fail(
                    "ws/new-not-git",
                    format!(
                        "{} is not a git work tree git can read ({})",
                        project.display(),
                        e.reason()
                    ),
                )
            })?;
            PathBuf::from(git_text(out))
        }
    };
    // 4. The target.
    let raw = match &request.path {
        Some(path) => path.clone(),
        None => default_target(project, &request.name).ok_or_else(|| {
            fail(
                "ws/new-target-invalid",
                "the project directory has no name to derive the workspaces directory from; \
                 give --path",
            )
        })?,
    };
    let (target, make_parent) = resolve_target(&raw)?;
    if make_parent && request.path.is_some() {
        return Err(fail(
            "ws/new-no-parent",
            format!(
                "{} does not exist; ws new creates only the workspace directory itself",
                target.parent().unwrap_or(&target).display()
            ),
        ));
    }
    if std::fs::symlink_metadata(&target).is_ok() {
        return Err(refusal(
            "ws/new-target-exists",
            format!(
                "{} already exists; ws new never writes into or replaces anything; choose \
                 another name or --path",
                target.display()
            ),
            JsonObject::from([("target", JsonValue::from(target.to_string_lossy().as_ref()))]),
        ));
    }
    let parent = target.parent().unwrap_or(&target).to_path_buf();
    if make_parent {
        refuse_unsafe_parent(parent.parent().unwrap_or(&parent))?;
    } else {
        refuse_unsafe_parent(&parent)?;
    }
    let store_real = std::fs::canonicalize(&request.store).unwrap_or(request.store.clone());
    if target.starts_with(&store_real) {
        return Err(fail(
            "ws/new-target-in-store",
            format!(
                "{} is inside the store; a tree is never written there",
                target.display()
            ),
        ));
    }
    if target.to_str().is_none() {
        return Err(fail(
            "ws/path-not-utf8",
            "the registry stores paths as UTF-8 text",
        ));
    }
    let mut steps = vec![("plan.git", started.elapsed().as_millis() as u64)];
    let step = Instant::now();
    // A staging directory a crashed run left before its record was written
    // is named by no record: inert, and named here with its removal.
    if let Ok(entries) = std::fs::read_dir(&parent) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(rest) = name.strip_prefix(STAGING_PREFIX) else {
                continue;
            };
            let id: String = rest.chars().take(3 + 16).collect();
            if !listing.records.iter().any(|r| r.workspace_id == id) {
                let path = parent.join(&name);
                notes.push(format!(
                    "{} was left by an interrupted `ws new` that recorded nothing; nothing \
                     reads it: `rm -rf -- {}`",
                    path.display(),
                    crate::restore::git::q(&path.to_string_lossy())
                ));
            }
        }
    }
    // 5. Fast or slow.
    let mut tree = None;
    if fallback.is_none() {
        if let Some(repo) = &repo {
            let oid = Oid::from_hex(commit.as_bytes())
                .ok_or_else(|| fail("ws/new-no-such-rev", "the commit id does not parse"))?;
            match import::read_tree(repo, oid)? {
                TreeVerdict::Ok(t) => tree = Some(t),
                TreeVerdict::Fallback(why) => fallback = Some(why),
            }
        }
    }
    steps.push(("plan.tree", step.elapsed().as_millis() as u64));
    let step = Instant::now();
    let mut attr_check = attr_check;
    if let (None, Some(t), Some(check)) = (&fallback, &tree, attr_check.as_mut()) {
        check.send_paths(t);
    }
    // Looked up while git answers; dropped if it says to fall back.
    let mut cached = match (&fallback, &tree, &repo) {
        (None, Some(t), Some(repo)) => import::lookup(&request.store, repo, t),
        _ => None,
    };
    steps.push(("plan.cache", step.elapsed().as_millis() as u64));
    let step = Instant::now();
    if let (None, Some(t)) = (&fallback, &tree) {
        fallback = checkout_transforms(project, &common_dir, t, attr_check.take());
    }
    steps.push(("plan.attributes", step.elapsed().as_millis() as u64));
    if fallback.is_none() && !cfg!(target_os = "linux") {
        fallback = Some("the fast path is built for Linux only".to_string());
    }
    let method = match fallback {
        None => Method::Fast,
        Some(reason) => Method::Git { reason },
    };
    if method != Method::Fast {
        cached = None;
    }
    if let Some(check) = branch_check {
        check
            .join()
            .unwrap_or_else(|_| Err(fail("ws/new-bad-branch", "the branch check panicked")))?;
    }
    let plan_ms = started.elapsed().as_millis() as u64;
    Ok(NewPlan {
        rev,
        commit,
        branch,
        new_branch,
        common_dir,
        target,
        make_parent,
        method,
        tree,
        cached,
        repo,
        resume: None,
        notes,
        plan_ms,
        plan_steps: steps,
        request,
    })
}

/// Why a `git checkout` of `tree` could write something other than the raw
/// blobs, or `None`. The configuration comes from `git config -l -z` (see
/// [`attrs::parse_git_config`]); the attributes from git itself ([`AttrCheck`]:
/// `git check-attr --cached` over every path of the tree, through a private
/// index of exactly that tree), so every source git reads (each
/// `.gitattributes` of the tree, `info/attributes`, the global and system
/// files, macros) is judged by git, on any git version (HAZARDS H145).
fn checkout_transforms(
    project: &Path,
    common_dir: &Path,
    tree: &GitTree,
    attrs_asked: Option<AttrCheck>,
) -> Option<String> {
    if std::env::var_os("GIT_ATTR_SOURCE").is_some() {
        return Some("GIT_ATTR_SOURCE is set".to_string());
    }
    let config = match git_run(project, &["config", "-l", "-z", "--includes"]) {
        Ok(out) => attrs::parse_git_config(&String::from_utf8_lossy(&out), common_dir),
        Err(err) => {
            return Some(format!(
                "git's configuration could not be read ({})",
                err.reason()
            ))
        }
    };
    if let Some(why) = config.autocrlf.clone().or(config.other.clone()) {
        return Some(why);
    }
    for (path, _, mode) in &tree.attributes {
        if *mode == MODE_LINK {
            return Some(format!("{path} is a symbolic link"));
        }
    }
    let Some(check) = attrs_asked else {
        return Some("git was not asked about the attributes".to_string());
    };
    match check.answer(tree) {
        Ok(answers) => answers.iter().find_map(|(path, attr, value)| {
            attrs::checked_reason(attr, value, config.eol_crlf).map(|why| format!("{path}: {why}"))
        }),
        Err(why) => Some(format!("git could not report the attributes ({why})")),
    }
}

/// The attributes that change what a checkout writes, asked of git.
const CONVERSION_ATTRIBUTES: [&str; 6] = [
    "filter",
    "ident",
    "working-tree-encoding",
    "eol",
    "text",
    "crlf",
];

/// Every non-trivial answer (`path`, `attribute`, `value`) of `git
/// check-attr --cached` for the conversion attributes over a tree's paths.
type AttrAnswers = Vec<(String, String, String)>;

/// `git check-attr --cached` of every path of a tree, through a private
/// index of exactly that tree (in the store's `tmp/`, removed after), on a
/// thread of its own: [`Self::start`] begins with `git read-tree`,
/// [`Self::send_paths`] hands it the paths, [`Self::answer`] waits.
struct AttrCheck {
    paths: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    handle: std::thread::JoinHandle<Result<(usize, AttrAnswers), String>>,
}

impl AttrCheck {
    fn start(project: &Path, store: &Path, tree_hex: String) -> AttrCheck {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let project = project.to_path_buf();
        let store = store.to_path_buf();
        let handle = std::thread::spawn(move || {
            let tmp = store.join("tmp");
            std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
            let index = tmp.join(format!(
                "wsnew-index-{:x}-{}.tmp",
                std::process::id(),
                new_hex(8).map_err(|e| e.message)?
            ));
            let result = (|| {
                crate::git::run_on_index(&project, &index, None, &["read-tree", &tree_hex])
                    .map_err(|e| e.reason())?;
                let input = rx.recv().map_err(|_| "no paths were given".to_string())?;
                let mut args = vec!["check-attr", "--cached", "--stdin", "-z"];
                args.extend(CONVERSION_ATTRIBUTES);
                let out = crate::git::run_on_index(&project, &index, Some(input), &args)
                    .map_err(|e| e.reason())?;
                let mut fields = out.split(|b| *b == 0);
                let mut seen = 0usize;
                let mut answers = Vec::new();
                while let Some(path) = fields.next() {
                    if path.is_empty() {
                        break;
                    }
                    let (Some(attr), Some(value)) = (fields.next(), fields.next()) else {
                        return Err("its output does not parse".to_string());
                    };
                    seen += 1;
                    if value != b"unspecified" && value != b"unset" {
                        answers.push((
                            String::from_utf8_lossy(path).into_owned(),
                            String::from_utf8_lossy(attr).into_owned(),
                            String::from_utf8_lossy(value).into_owned(),
                        ));
                    }
                }
                Ok((seen, answers))
            })();
            let _ = std::fs::remove_file(&index);
            let _ = std::fs::remove_file(index.with_extension("tmp.lock"));
            result
        });
        AttrCheck {
            paths: Some(tx),
            handle,
        }
    }

    fn send_paths(&mut self, tree: &GitTree) {
        let mut input = Vec::with_capacity(tree.rows.len() * 48);
        for path in tree.rows.iter().map(|r| &r.path).chain(&tree.gitlinks) {
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        if let Some(tx) = self.paths.take() {
            let _ = tx.send(input);
        }
    }

    fn answer(self, tree: &GitTree) -> Result<AttrAnswers, String> {
        drop(self.paths);
        let (seen, answers) = self
            .handle
            .join()
            .map_err(|_| "the attribute check panicked".to_string())??;
        let want = (tree.rows.len() + tree.gitlinks.len()) * CONVERSION_ATTRIBUTES.len();
        if seen != want {
            return Err(format!("it answered {seen} of {want} questions"));
        }
        Ok(answers)
    }
}

/// The manifest `ws new` writes: the checkpoint's, with git's file modes
/// under the current umask (0666 / 0777 less the umask, as git creates
/// them).
fn manifest_for_checkout(
    manifest: &TreeManifest,
    umask: u32,
) -> Result<TreeManifest, CheckpointError> {
    let entries = manifest
        .entries()
        .iter()
        .map(|entry| match entry {
            ManifestEntry::File {
                path,
                hash,
                size,
                mode,
            } => ManifestEntry::File {
                path: path.clone(),
                hash: hash.clone(),
                size: *size,
                mode: Some(if mode.unwrap_or(0o644) & 0o111 != 0 {
                    0o777 & !umask
                } else {
                    0o666 & !umask
                }),
            },
            other => other.clone(),
        })
        .collect();
    TreeManifest::new(
        manifest.root_id().map(str::to_string),
        Vec::new(),
        None,
        entries,
    )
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

    /// Record `phase` in this operation's `create` object (durably, under the
    /// store lock); refuses when the record is no longer this operation's.
    fn set_phase(&mut self, phase: &str) -> Result<(), CheckpointError> {
        let op = self.create().op.clone();
        let (record, ()) = self
            .registry
            .update("ws-new", &self.record.workspace_id, |r| {
                if r.state != STATE_CREATING || r.create.as_ref().map(|c| &c.op) != Some(&op) {
                    return Err(fail("ws/busy", "the ws new record changed under this run"));
                }
                if let Some(c) = r.create.as_mut() {
                    c.phase = phase.to_string();
                }
                Ok(())
            })?;
        self.record = record;
        Ok(())
    }

    /// A take-back that stopped part way (a crash, a failed put-back) left
    /// the placed tree in the staging container: it goes back to the target,
    /// whatever is in it, and the phase back to `intent`. Nothing is deleted.
    /// When the target is taken meanwhile, both are kept and the run refuses.
    fn recover_take_back(&mut self) -> Result<Option<String>, CheckpointError> {
        if self.create().phase != CREATE_TAKING_BACK {
            return Ok(None);
        }
        let parent = PlatformRootedDir::open(&self.parent_path())?;
        let target = self.target_name();
        let aside = self.staging_name().map(|s| format!("{s}/tree"));
        let mut note = None;
        if let Some(aside) = aside.filter(|a| parent.metadata(a).ok().flatten().is_some()) {
            if parent.metadata(&target)?.is_some() {
                return Err(fail(
                    "ws/new-take-back-stranded",
                    format!(
                        "an interrupted take-back left the workspace's tree in {} and something \
                         else is now at {}; nothing was touched. Move one of them away, then run \
                         the command again",
                        self.parent_path().join(&aside).display(),
                        self.plan.target.display()
                    ),
                ));
            }
            parent.rename_noreplace(&aside, &target)?;
            if let Some(sname) = self.staging_name() {
                let _ = parent.remove_empty_dir(&sname);
            }
            note = Some(format!(
                "an interrupted take-back had moved the tree aside; it is back at {}",
                self.plan.target.display()
            ));
        }
        self.set_phase(CREATE_INTENT)?;
        Ok(note)
    }

    /// Remove this operation's staging container, through handles, when it
    /// is there. `Ok(false)`: nothing was there. Only ever a tree that was
    /// never placed: while a take-back is recorded the container's `tree` is
    /// the placed one, and this refuses (see [`Self::recover_take_back`]).
    fn remove_staging(&self) -> Result<bool, CheckpointError> {
        if self.create().phase == CREATE_TAKING_BACK {
            return Err(fail(
                "ws/new-take-back-stranded",
                "the staging directory holds a placed tree a take-back moved aside; it is not \
                 removed",
            ));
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

/// The accounting a take-back may delete by, when the tree under `tree`
/// holds exactly `manifest`'s files and links, byte for byte (modes are not
/// compared: they can be made again), and nothing else but the workspace
/// marker and empty directories; `None` otherwise. Every file is hashed; the
/// witnesses (each file's stat and digest, each link's target) are what the
/// delete compares every entry with again, on its handle, just before it
/// unlinks it.
fn exact_import(
    tree_path: &Path,
    tree: &PlatformRootedDir,
    store: &Path,
    manifest: &TreeManifest,
) -> Result<Option<crate::reclaim::delete::Known>, CheckpointError> {
    let root = lexical_resolve(tree_path);
    let policy = crate::classify::Policy {
        ignore: checkpoint_capture::IgnoreSet::explicit(None, Vec::new()),
        boundary: checkpoint_capture::Boundary::new(&root).with_store_root(lexical_resolve(store)),
    };
    let walked = crate::observe::observe_files(tree, &policy)?;
    if !walked.cannot_tell.is_empty()
        || !walked.mounts.is_empty()
        || !walked.ignored_roots.is_empty()
        || walked.protected.iter().any(|p| p != MARKER_FILE)
    {
        return Ok(None);
    }
    let mut hashes = std::collections::HashMap::new();
    let modeless = TreeManifest::new(
        None,
        Vec::new(),
        None,
        manifest
            .entries()
            .iter()
            .map(|e| match e {
                ManifestEntry::File {
                    path, hash, size, ..
                } => {
                    if let Some(hash) = hash {
                        hashes.insert(path.clone(), hash.clone());
                    }
                    ManifestEntry::File {
                        path: path.clone(),
                        hash: hash.clone(),
                        size: *size,
                        mode: None,
                    }
                }
                other => other.clone(),
            })
            .collect(),
    )?;
    let mut hasher = |paths: &[String]| -> Vec<crate::saved::HashOutcome> {
        checkpoint_capture::stat_cache::hash_files_cached_stamped(
            &root,
            tree,
            paths,
            None,
            checkpoint_fs::ByteBudget::FILES_CONTENT,
            "ws-new",
            None,
        )
        .into_iter()
        .map(|outcome| outcome.map_err(|err| err.code.to_string()))
        .collect()
    };
    let comparison = crate::saved::compare(&walked.entries, &modeless, &policy, &mut hasher);
    if !comparison.changes.is_empty() || !comparison.unreadable.is_empty() {
        return Ok(None);
    }
    Ok(Some(crate::reclaim::delete::Known::from_walk(
        &walked, &hashes,
    )))
}

/// What a take-back did.
enum TakeBack {
    /// The tree was exactly the import and is gone.
    Removed,
    /// The tree is at the target, kept; why.
    Kept(String),
}

/// Take a placed tree that git never got to back out (HAZARDS H148): no
/// `.git` in it and none in the git scratch. The phase `taking-back` is
/// recorded first; the tree is renamed into this run's private container,
/// compared there with the import (every file hashed), and deleted only
/// through the witnesses of that comparison (`remove_known`: every entry is
/// looked at again on its handle just before it is unlinked, and anything
/// the comparison did not see, written meanwhile by a process with a handle
/// inside, stops the delete). A tree that is not exactly the import, or a
/// delete that met something new, is put back at the target with whatever
/// remains, and kept. A crash anywhere in between leaves the phase recorded,
/// and the next run puts the tree back before anything else
/// ([`Run::recover_take_back`]).
fn take_back_unattached(
    run: &mut Run<'_>,
    manifest: &TreeManifest,
) -> Result<TakeBack, CheckpointError> {
    let parent_path = run.parent_path();
    let parent = PlatformRootedDir::open(&parent_path)?;
    let target = run.target_name();
    if !run.placed() {
        return Ok(TakeBack::Kept(
            "it is not the tree this run placed".to_string(),
        ));
    }
    if parent.metadata(&format!("{target}/.git"))?.is_some() {
        return Ok(TakeBack::Kept("git has registered it".to_string()));
    }
    let scratch_git = format!("{}/{target}/.git", run.git_temp_name());
    if parent.metadata(&scratch_git)?.is_some() {
        return Ok(TakeBack::Kept(format!(
            "git registered a worktree for it in {} (its .git was not moved in yet)",
            parent_path.join(run.git_temp_name()).display()
        )));
    }
    let Some(sname) = run.staging_name() else {
        return Ok(TakeBack::Kept(
            "the record names no staging directory".to_string(),
        ));
    };
    run.set_phase(CREATE_TAKING_BACK)?;
    let _ = parent.remove_empty_dir(&sname);
    let container = parent.create_child_root_exclusive(&sname)?;
    parent.chmod_dir(&sname, 0o700)?;
    drop(container);
    parent.rename_noreplace(&target, &format!("{sname}/tree"))?;
    crash_point("ws-new:taking-back-aside");
    let aside = parent_path.join(&sname).join("tree");
    let held = PlatformRootedDir::open(&aside)?;
    let put_back = |run: &mut Run<'_>, held: PlatformRootedDir| -> Result<(), CheckpointError> {
        drop(held);
        parent.rename_noreplace(&format!("{sname}/tree"), &target)?;
        let _ = parent.remove_empty_dir(&sname);
        run.set_phase(CREATE_INTENT)
    };
    let known = exact_import(&aside, &held, &run.plan.request.store, manifest).unwrap_or(None);
    let Some(known) = known else {
        put_back(run, held)?;
        return Ok(TakeBack::Kept(
            "it is no longer exactly what was written".to_string(),
        ));
    };
    checkpoint_store::seam::pause_point("ws-new:taking-back-compared");
    if let Err(err) = crate::reclaim::delete::remove_known(&held, &known, &mut |_| {}) {
        put_back(run, held)?;
        return Ok(TakeBack::Kept(format!(
            "something was written into it while it was being taken back ({}); what remains, \
             that included, is back at the target",
            err.message
        )));
    }
    drop(held);
    parent.remove_empty_dir(&format!("{sname}/tree"))?;
    parent.remove_empty_dir(&sname)?;
    Ok(TakeBack::Removed)
}

/// What git said, out of an attach outcome's detail.
fn git_said(detail: &str) -> &str {
    detail
        .split_once("git failed: ")
        .map(|(_, rest)| rest.split(')').next().unwrap_or(rest))
        .unwrap_or(detail)
}

/// The manifest of the checkpoint the record names, if it can be read.
fn recorded_manifest(run: &Run<'_>) -> Option<TreeManifest> {
    let id = run.create().checkpoint.clone()?;
    crate::saved::load_manifest(&StoreReader::new(&run.plan.request.store), &id).ok()
}

/// Run a planned `ws new`. See the module docs.
pub fn execute(registry: &Registry, mut plan: NewPlan) -> Result<NewReport, CheckpointError> {
    let started = Instant::now();
    // One run per interrupted workspace: the lock first, then the record
    // as it is now (another run may have finished or abandoned it).
    let mut _held = None;
    if let Some(stale) = plan.resume.clone() {
        _held = Some(registry.create_lock(&stale.workspace_id)?);
        let now = registry
            .list()?
            .records
            .into_iter()
            .find(|r| r.workspace_id == stale.workspace_id)
            .filter(|r| {
                r.state == STATE_CREATING
                    && r.create.as_ref().map(|c| &c.op) == stale.create.as_ref().map(|c| &c.op)
            })
            .ok_or_else(|| {
                fail(
                    "ws/busy",
                    format!(
                        "the unfinished `ws new {}` changed while this run started (another run \
                         finished or abandoned it); look with `ckpt ws list`",
                        stale.name
                    ),
                )
            })?;
        plan.resume = Some(now);
    }
    if plan.request.resume == Resume::Abandon {
        return abandon(registry, plan);
    }
    let resumed = plan.resume.is_some();
    let mut timings: Vec<(&'static str, u64)> = std::iter::once(("plan", plan.plan_ms))
        .chain(plan.plan_steps.iter().copied())
        .collect();
    let mut notes = plan.notes.clone();
    // The fast path's checkpoint comes first: the record names it, and an
    // import touches nothing outside the store.
    let mut source = None;
    if plan.method == Method::Fast && !resumed {
        let t = Instant::now();
        match source_for(&mut plan) {
            Ok(found) => source = Some(found),
            // Nothing outside the store was touched yet: a tree the reader
            // could list but not read (a blob over the size cap, a link
            // target that is not text, ...) is git's to check out.
            Err(err) if err.code == "ws/new-import-failed" => {
                let reason = format!("the import failed ({})", err.message);
                notes.push(format!("{reason}; git does the checkout"));
                plan.method = Method::Git { reason };
            }
            Err(err) => return Err(err),
        }
        timings.push(("import", t.elapsed().as_millis() as u64));
    }
    let record = match &plan.resume {
        Some(record) => record.clone(),
        None => new_record(
            &plan,
            match &source {
                Some(Source::Cached(id, _)) => Some(id.as_str()),
                _ => None,
            },
        )?,
    };
    // A fresh run holds its own workspace's lock from before its intent is
    // written: an `--abandon` or `--continue` of the name meanwhile is busy.
    if _held.is_none() {
        _held = Some(registry.create_lock(&record.workspace_id)?);
    }
    let mut run = Run {
        registry,
        timings,
        notes,
        plan,
        record,
    };
    let mut report = match run.plan.method.clone() {
        Method::Fast => fast(&mut run, resumed, source),
        Method::Git { reason } => {
            if !resumed {
                let t = Instant::now();
                registry.begin_create(&run.record)?;
                run.timings.push(("intent", t.elapsed().as_millis() as u64));
                crash_point("ws-new:intent-recorded");
            }
            slow(&mut run, &reason, resumed)
        }
    }?;
    report.timings.push((
        "total",
        started.elapsed().as_millis() as u64 + run.plan.plan_ms,
    ));
    Ok(report)
}

/// The checkpoint holding the plan's tree: the cached one, or a fresh
/// import. `.2`: imported by this call.
fn checkpoint_for(
    plan: &mut NewPlan,
    notes: &mut Vec<String>,
) -> Result<(String, TreeManifest, bool), CheckpointError> {
    if let Some((id, manifest)) = plan.cached.take() {
        return Ok((id, manifest, false));
    }
    let tree = plan.tree.as_ref().expect("a fast plan has its tree");
    let (done, manifest) = import::import(
        &plan.request.store,
        plan.request.project_id.as_deref().unwrap_or(""),
        plan.request.root_id.as_deref().unwrap_or(""),
        &plan.request.project_root,
        tree,
    )?;
    notes.push(import_note(tree, &done));
    Ok((done.checkpoint, manifest, true))
}

/// What the record writer of a fresh fast run did: the record as written
/// (with its checkpoint), and the import it published, if any.
type IntentDone = Result<(Record, Option<import::Imported>), CheckpointError>;

/// Where a fresh fast run's files come from.
enum Source {
    /// A checkpoint already holding the tree.
    Cached(String, TreeManifest),
    /// An import whose objects are stored and whose record is not written
    /// yet (it is written with the intent, in one store lock).
    Prepared(Box<import::Prepared>),
}

fn source_for(plan: &mut NewPlan) -> Result<Source, CheckpointError> {
    if let Some((id, manifest)) = plan.cached.take() {
        return Ok(Source::Cached(id, manifest));
    }
    let tree = plan.tree.as_ref().expect("a fast plan has its tree");
    Ok(Source::Prepared(Box::new(import::import_blobs(
        &plan.request.store,
        plan.request.root_id.as_deref().unwrap_or(""),
        &plan.request.project_root,
        tree,
    )?)))
}

fn import_note(tree: &GitTree, done: &import::Imported) -> String {
    format!(
        "imported tree {} into the store: {} file(s), {} byte(s) in {} ms",
        short(&tree.tree.to_hex()),
        done.files + done.links,
        done.bytes,
        done.elapsed_ms
    )
}

/// The `creating` record this run will write (not written here).
fn new_record(plan: &NewPlan, checkpoint: Option<&str>) -> Result<Record, CheckpointError> {
    let id = format!("ws-{}", new_hex(8)?);
    let op = new_hex(4)?;
    let nonce = new_hex(16)?;
    let parent = plan.target.parent().unwrap_or(&plan.target);
    let fast = plan.method == Method::Fast;
    let staging = fast.then(|| {
        parent
            .join(format!("{STAGING_PREFIX}{id}-{op}"))
            .to_string_lossy()
            .into_owned()
    });
    let git_temp = fast.then(|| {
        parent
            .join(format!("{STAGING_PREFIX}{id}-{op}-git"))
            .to_string_lossy()
            .into_owned()
    });
    let now = now_iso();
    Ok(Record {
        workspace_id: id,
        name: plan.request.name.clone(),
        path: plan.target.to_string_lossy().into_owned(),
        project_id: plan.request.project_id.clone(),
        base_checkpoint: checkpoint.map(str::to_string),
        base_vcs_rev: Some(plan.commit.clone()),
        policy_hash: None,
        backend: BACKEND_CREATED.to_string(),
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
            op,
            phase: CREATE_INTENT.to_string(),
            method: plan.method.word().to_string(),
            rev: plan.rev.clone(),
            commit: plan.commit.clone(),
            branch: plan.branch.clone(),
            new_branch: plan.new_branch,
            common_dir: plan.common_dir.to_string_lossy().into_owned(),
            checkpoint: checkpoint.map(str::to_string),
            staging,
            git_temp,
            marker_nonce: nonce,
            started_at: now,
            finished_at: None,
        }),
    })
}

/// `--abandon`: undo an interrupted `ws new` that placed nothing.
fn abandon(registry: &Registry, plan: NewPlan) -> Result<NewReport, CheckpointError> {
    let record = plan.resume.clone().expect("abandon plans carry the record");
    let mut run = Run {
        registry,
        timings: Vec::new(),
        notes: Vec::new(),
        plan,
        record,
    };
    // A take-back an earlier run left half done is undone first: the tree
    // goes back to the target, and is judged again below.
    let mut notes = Vec::new();
    if let Some(note) = run.recover_take_back()? {
        notes.push(note);
    }
    let create = run.create().clone();
    let mut taken_back = false;
    let mut kept_because = None;
    if run.placed() && create.method == "fast" {
        match recorded_manifest(&run) {
            Some(manifest) => match take_back_unattached(&mut run, &manifest)? {
                TakeBack::Removed => taken_back = true,
                TakeBack::Kept(why) => kept_because = Some(why),
            },
            None => kept_because = Some("the checkpoint it came from cannot be read".to_string()),
        }
    }
    if !taken_back && run.placed() {
        return Err(fail(
            "ws/new-abandon-placed",
            format!(
                "the workspace tree is in place at {} and is kept ({}); nothing of it was \
                 removed. Finish it with `ckpt ws new {} --continue`, then `ckpt ws reclaim {} \
                 --yes` if it is not wanted",
                run.plan.target.display(),
                kept_because.unwrap_or_else(|| "git has it".to_string()),
                run.record.name,
                run.record.name
            ),
        ));
    }
    if create.method == "git" && std::fs::symlink_metadata(&run.plan.target).is_ok() {
        return Err(fail(
            "ws/new-abandon-placed",
            format!(
                "{} exists (an interrupted `git worktree add`); nothing was removed. Look at \
                 it, then `git -C {} worktree remove --force {}` and run --abandon again",
                run.plan.target.display(),
                crate::restore::git::q(&create.common_dir),
                crate::restore::git::q(&run.plan.target.to_string_lossy())
            ),
        ));
    }
    // A tree just taken back already took its container with it.
    let removed = !taken_back && run.remove_staging()?;
    registry.discard_create(&run.record.workspace_id, &create.op)?;
    if removed {
        notes.push("removed the staging directory the interrupted run left".to_string());
    }
    if taken_back {
        notes.push(
            "the tree was in place but git never got to it; it was exactly the import, so it \
             was taken back out"
                .to_string(),
        );
    }
    let mut record = run.record.clone();
    record.state = "abandoned".to_string();
    Ok(NewReport {
        record,
        method: run.plan.method.clone(),
        commit: create.commit.clone(),
        branch: create.branch.clone(),
        checkpoint: create.checkpoint.clone(),
        imported: false,
        files: 0,
        links: 0,
        bytes: 0,
        synced: false,
        resumed: true,
        git: GitOutcome {
            kind: "none",
            detail: "abandoned before git was touched".to_string(),
            commands: Vec::new(),
        },
        index_prepared: false,
        timings: Vec::new(),
        notes,
    })
}

/// One index row to stat: path, git mode, blob id, the size written.
type StatRow = (Vec<u8>, u32, [u8; 20], Option<u64>);

/// Stat of every entry of `rows` under `root`, in parallel, each checked
/// against what was written.
#[cfg(unix)]
fn stat_rows(
    root: &Path,
    rows: &[StatRow],
    threads: usize,
) -> Result<Vec<index::IndexEntry>, CheckpointError> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let chunk = rows.len().div_ceil(threads.max(1)).max(256);
    let parts: Vec<Result<Vec<index::IndexEntry>, CheckpointError>> = std::thread::scope(|s| {
        let handles: Vec<_> = rows
            .chunks(chunk)
            .map(|part| {
                s.spawn(move || {
                    let mut out = Vec::with_capacity(part.len());
                    for (path, mode, oid, size) in part {
                        let full = root.join(std::ffi::OsStr::from_bytes(path));
                        let meta = std::fs::symlink_metadata(&full).map_err(|e| {
                            fail(
                                "ws/new-index",
                                format!(
                                    "{} could not be read back for the index: {e}",
                                    String::from_utf8_lossy(path)
                                ),
                            )
                        })?;
                        // What is there must be what was just written: the
                        // index is about to say so.
                        let kind_ok = match *mode {
                            MODE_LINK => meta.file_type().is_symlink(),
                            MODE_GITLINK => meta.is_dir(),
                            m => {
                                meta.file_type().is_file()
                                    && (meta.permissions().mode() & 0o111 != 0)
                                        == (m == checkpoint_gitread::MODE_EXEC)
                            }
                        };
                        if !kind_ok || size.is_some_and(|n| n != meta.len()) {
                            return Err(fail(
                                "ws/new-index",
                                format!(
                                    "{} is not what was just written (type, mode or size); \
                                     nothing was placed",
                                    String::from_utf8_lossy(path)
                                ),
                            ));
                        }
                        out.push(index::IndexEntry {
                            path: path.clone(),
                            mode: *mode,
                            oid: *oid,
                            stat: index::EntryStat::of(&meta),
                        });
                    }
                    Ok(out)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(fail("ws/new-index", "a stat thread panicked")))
            })
            .collect()
    });
    let mut all = Vec::with_capacity(rows.len());
    for part in parts {
        all.extend(part?);
    }
    Ok(all)
}

#[cfg(not(unix))]
fn stat_rows(
    _root: &Path,
    _rows: &[StatRow],
    _threads: usize,
) -> Result<Vec<index::IndexEntry>, CheckpointError> {
    Err(fail("ws/new-index", "the index is built on Unix only"))
}

/// The fast path.
fn fast(
    run: &mut Run<'_>,
    resumed: bool,
    source: Option<Source>,
) -> Result<NewReport, CheckpointError> {
    let durable = run.plan.request.durability == Durability::Durable;
    let mut imported = false;
    let mut files = 0;
    let mut links = 0;
    let mut bytes = 0;
    let mut synced = false;
    let mut prepared: Option<Arc<Vec<u8>>> = None;
    if resumed {
        if let Some(note) = run.recover_take_back()? {
            run.notes.push(note);
        }
    }
    let placed_before = resumed && run.placed();
    let written_manifest: Option<TreeManifest>;
    let checkpoint;
    if placed_before {
        checkpoint = run.create().checkpoint.clone();
        written_manifest = recorded_manifest(run);
        run.notes
            .push("the tree was already in place; finishing git and the record".to_string());
    } else {
        if resumed && run.remove_staging()? {
            run.notes
                .push("removed the staging directory the interrupted run left".to_string());
        }
        if resumed && std::fs::symlink_metadata(&run.plan.target).is_ok() {
            return Err(fail(
                "ws/new-target-exists",
                format!(
                    "{} now holds something that is not this workspace's tree; nothing was \
                     touched. Move it away, or `ckpt ws new {} --abandon`",
                    run.plan.target.display(),
                    run.record.name
                ),
            ));
        }
        // 1. The checkpoint. A fresh run found it in the cache, or stored
        // its objects already (its record is written below, with the
        // intent); a resumed run looks again.
        let source = match source {
            Some(source) => source,
            None => {
                let t = Instant::now();
                let mut notes = Vec::new();
                let (id, manifest, fresh) = checkpoint_for(&mut run.plan, &mut notes)?;
                run.notes.extend(notes);
                run.timings.push(("import", t.elapsed().as_millis() as u64));
                imported = fresh;
                if run.create().checkpoint.as_deref() != Some(id.as_str()) {
                    let op = run.create().op.clone();
                    let (updated, ()) =
                        run.registry
                            .update("ws-new", &run.record.workspace_id, |r| {
                                if r.state != STATE_CREATING
                                    || r.create.as_ref().map(|c| &c.op) != Some(&op)
                                {
                                    return Err(fail(
                                        "ws/busy",
                                        "the ws new record changed under this run",
                                    ));
                                }
                                r.base_checkpoint = Some(id.clone());
                                if let Some(c) = r.create.as_mut() {
                                    c.checkpoint = Some(id.clone());
                                }
                                Ok(())
                            })?;
                    run.record = updated;
                }
                Source::Cached(id, manifest)
            }
        };
        let manifest = match &source {
            Source::Cached(_, manifest) => manifest.clone(),
            Source::Prepared(prepared) => prepared.manifest.clone(),
        };
        written_manifest = Some(manifest.clone());
        // 2. Stage, mark, stat, sync. A fresh run writes its record (and,
        // after an import, the import's record and head, in the same store
        // lock) while the tree is written; both are durable before the
        // rename.
        let t = Instant::now();
        let tree = run.plan.tree.clone().expect("a fast plan has its tree");
        let registry = run.registry.clone();
        let mut record = run.record.clone();
        let request = run.plan.request.clone();
        let intent_work = move || -> IntentDone {
            match source {
                Source::Cached(id, _) => {
                    record.base_checkpoint = Some(id.clone());
                    if let Some(c) = record.create.as_mut() {
                        c.checkpoint = Some(id);
                    }
                    if !resumed {
                        registry.begin_create(&record)?;
                    }
                    Ok((record, None))
                }
                Source::Prepared(prepared) => {
                    let done = import::publish(
                        &request.store,
                        request.project_id.as_deref().unwrap_or(""),
                        request.root_id.as_deref().unwrap_or(""),
                        *prepared,
                        &mut |id| {
                            record.base_checkpoint = Some(id.to_string());
                            if let Some(c) = record.create.as_mut() {
                                c.checkpoint = Some(id.to_string());
                            }
                            registry.begin_create_locked(&record)
                        },
                    )?;
                    Ok((record, Some(done)))
                }
            }
        };
        // With crash seams armed the records are written first, on this
        // thread, so each seam names one state (and a seam never fires on a
        // thread that cannot write its announcement).
        let armed = std::env::var("CHECKPOINT_ALLOW_CRASH_POINTS").as_deref() == Ok("1");
        let mut serial: Option<(IntentDone, u64)> = None;
        let mut pending = Some(intent_work);
        if armed {
            let t = Instant::now();
            let work = pending.take().expect("set above");
            let done = work();
            let failed = done.is_err();
            serial = Some((done, t.elapsed().as_millis() as u64));
            if failed {
                let (done, _) = serial.take().expect("set above");
                done?;
            }
            if !resumed {
                crash_point("ws-new:intent-recorded");
            }
        }
        let (written, intent_done) = std::thread::scope(|scope| {
            let handle = pending.take().map(|work| {
                scope.spawn(move || {
                    let t = Instant::now();
                    let done = work();
                    (done, t.elapsed().as_millis() as u64)
                })
            });
            let mut handle = handle;
            let mut intent_done = serial.take();
            let mut before_place = || -> Result<(), CheckpointError> {
                if let Some(handle) = handle.take() {
                    intent_done = Some(handle.join().unwrap_or_else(|_| {
                        (Err(fail("ws/new-intent", "the record writer panicked")), 0)
                    }));
                }
                match &intent_done {
                    Some((Err(err), _)) => Err(err.clone()),
                    _ => Ok(()),
                }
            };
            let written = stage_and_place(run, &tree, &manifest, durable, &mut before_place);
            // A failure before the join: still wait for the writer, so its
            // record is known to exist (or not) before it is discarded.
            let _ = before_place();
            (written, intent_done)
        });
        let mut intent_ms = None;
        if let Some((done, ms)) = intent_done {
            intent_ms = Some(ms);
            match done {
                Ok((record, done)) => {
                    run.record = record;
                    if let Some(done) = done {
                        imported = true;
                        run.notes.push(import_note(&tree, &done));
                    }
                }
                Err(err) => {
                    let _ = run.remove_staging();
                    return Err(err);
                }
            }
        }
        checkpoint = run.create().checkpoint.clone();
        if let Some(ms) = intent_ms {
            run.timings.push(("intent", ms));
        }
        let (report, index_bytes, laps) = match written {
            Ok(done) => done,
            Err(err) => {
                // A stored tree that is not git's is forgotten: the next run
                // imports it again.
                if err.code == "ws/new-content-mismatch" {
                    import::forget(&run.plan.request.store, &tree);
                }
                // Nothing placed: the container goes, and so does the record
                // (it never was a workspace).
                let _ = run.remove_staging();
                let op = run.create().op.clone();
                let _ = run.registry.discard_create(&run.record.workspace_id, &op);
                return Err(err);
            }
        };
        run.timings.push(("write", t.elapsed().as_millis() as u64));
        run.timings.extend(laps);
        files = report.0;
        links = report.1;
        bytes = report.2;
        synced = report.3;
        prepared = Some(Arc::new(index_bytes));
    }
    crash_point("ws-new:placed-git-unattached");

    // 3. Git.
    let t = Instant::now();
    let parent = PlatformRootedDir::open(&run.parent_path())?;
    let mut new_branch = run.plan.new_branch;
    if resumed && new_branch {
        // An interrupted run may have created the branch already.
        if let Some(branch) = &run.plan.branch {
            let full = format!("refs/heads/{branch}");
            if let Ok(out) = git_run(
                &run.plan.common_dir,
                &["rev-parse", "--verify", "--quiet", &full],
            ) {
                if git_text(out) == run.plan.commit {
                    new_branch = false;
                }
            }
        }
    }
    let attach = Attach {
        common_dir: run.plan.common_dir.clone(),
        branch: run.plan.branch.clone(),
        head: run.plan.commit.clone(),
        new_branch,
        prepared_index: prepared.clone(),
        durable,
        cwd: Some(run.plan.request.project_root.clone()),
    };
    let scratch = Scratch {
        name: run.git_temp_name(),
        tree: run.target_name(),
    };
    let git = crate::restore::git::attach(&attach, &parent, &run.plan.target, &scratch);
    run.timings.push(("git", t.elapsed().as_millis() as u64));
    if git.kind != "attached" {
        // Git refused before the tree had its `.git` (a branch created
        // meanwhile, say): the tree is exactly the import and nobody's work,
        // so it is taken back out and the run leaves nothing behind.
        let mut kept = None;
        if let Some(manifest) = written_manifest.as_ref() {
            match take_back_unattached(run, manifest) {
                Ok(TakeBack::Removed) => {
                    let op = run.create().op.clone();
                    let _ = run.registry.discard_create(&run.record.workspace_id, &op);
                    return Err(refusal(
                        "ws/new-git-failed",
                        format!(
                            "git refused to register the new worktree ({}). The tree was taken \
                             back out and nothing of this run is left",
                            git_said(&git.detail)
                        ),
                        JsonObject::new(),
                    ));
                }
                Ok(TakeBack::Kept(why)) => kept = Some(why),
                Err(err) => kept = Some(format!("taking it back failed: {}", err.message)),
            }
        }
        let kept = kept
            .map(|why| format!(" The tree is kept ({why})."))
            .unwrap_or_default();
        return Err(refusal(
            "ws/new-git-failed",
            format!(
                "the files are in place at {}, but registering them with git did not finish: \
                 {}.{kept} The workspace is recorded as `creating`; fix what git reported, then \
                 `ckpt ws new {} --continue`, or `--abandon`",
                run.plan.target.display(),
                git.detail,
                run.record.name
            ),
            JsonObject::from([(
                "commands",
                JsonValue::Array(
                    git.commands
                        .iter()
                        .map(|c| JsonValue::from(c.as_str()))
                        .collect(),
                ),
            )]),
        ));
    }
    crash_point("ws-new:attached-record-unfinished");

    // 4. Ready.
    let t = Instant::now();
    let record = ready(run, checkpoint.clone())?;
    run.timings.push(("record", t.elapsed().as_millis() as u64));
    Ok(NewReport {
        record,
        method: Method::Fast,
        commit: run.plan.commit.clone(),
        branch: run.plan.branch.clone(),
        checkpoint,
        imported,
        files,
        links,
        bytes,
        synced,
        resumed,
        index_prepared: prepared.is_some(),
        git,
        timings: run.timings.clone(),
        notes: run.notes.clone(),
    })
}

/// Files, links, bytes, synced; the index; where the time went.
type Staged = ((u64, u64, u64, bool), Vec<u8>, Vec<(&'static str, u64)>);

/// Lap times.
struct Laps {
    at: Instant,
    laps: Vec<(&'static str, u64)>,
}

impl Laps {
    fn new() -> Laps {
        Laps {
            at: Instant::now(),
            laps: Vec::new(),
        }
    }

    fn lap(&mut self, name: &'static str) {
        self.laps.push((name, self.at.elapsed().as_millis() as u64));
        self.at = Instant::now();
    }
}

fn stage_and_place(
    run: &Run<'_>,
    tree: &GitTree,
    manifest: &TreeManifest,
    durable: bool,
    before_place: &mut dyn FnMut() -> Result<(), CheckpointError>,
) -> Result<Staged, CheckpointError> {
    let parent_path = run.parent_path();
    if run.plan.make_parent {
        match std::fs::create_dir(&parent_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(fail(
                    "ws/new-no-parent",
                    format!("cannot create {}: {err}", parent_path.display()),
                ))
            }
        }
        refuse_unsafe_parent(&parent_path)?;
    }
    let mut laps = Laps::new();
    let parent = PlatformRootedDir::open(&parent_path)?;
    let sname = run
        .staging_name()
        .ok_or_else(|| fail("ws/new-staging", "the record names no staging directory"))?;
    let container = parent.create_child_root_exclusive(&sname).map_err(|err| {
        fail(
            "ws/new-staging",
            format!(
                "cannot create {}: {}",
                parent_path.join(&sname).display(),
                err.message
            ),
        )
    })?;
    parent.chmod_dir(&sname, 0o700)?;
    if container.identity().device != parent.identity().device {
        return Err(fail(
            "ws/new-staging",
            format!(
                "the staging directory is on another volume than {}",
                parent_path.display()
            ),
        ));
    }
    let mut fresh = container.create_fresh_tree("tree")?;
    let checkout = manifest_for_checkout(manifest, umask())?;
    let reader = StoreReader::new(&run.plan.request.store);
    let rplan = fresh_plan(&checkout, fresh.name_semantics())?;
    // Every file's mtime is pinned to the last instant of the second before
    // the write began. The index is written after, in this second or a
    // later one, so git's racy-clean rule (an entry whose mtime is not older
    // than the index, compared in whole seconds by default builds) never
    // applies and `git status` trusts the stat data instead of re-reading
    // every file (HAZARDS H147).
    let pinned = pinned_mtime(std::time::SystemTime::now());
    let options = FreshOptions {
        durability: run.plan.request.durability,
        threads: run.plan.request.threads,
        mtime: Some(pinned),
        ..FreshOptions::default()
    };
    let sync_each = durable && !checkpoint_fs::FILESYSTEM_SYNC_AVAILABLE;
    laps.lap("write.plan");
    // Every blob is checked against the git object id the index will name
    // for its path as it is written: the index is true by construction,
    // whatever the cache or the checkpoint says (HAZARDS H146).
    let checked = GitChecked::new(&reader.blobs, tree, &checkout)?;
    let written = write_fresh_tree(&mut fresh, &rplan, &checked, &options, sync_each)?;
    laps.lap("write.files");
    if let Some((path, _)) = written.inert.first() {
        return Err(fail(
            "ws/new-write-failed",
            format!("{path} lies inside a protected boundary and was not written"),
        ));
    }
    // Gitlinks: the empty directory git makes for each.
    if !tree.gitlinks.is_empty() {
        let mut dirs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for gitlink in &tree.gitlinks {
            let mut prefix = String::new();
            for part in gitlink.split('/') {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                dirs.insert(prefix.clone());
            }
        }
        let missing: Vec<&str> = dirs
            .iter()
            .map(String::as_str)
            .filter(|d| fresh.root().metadata(d).ok().flatten().is_none())
            .collect();
        fresh.create_dirs(missing.iter().copied())?;
    }
    let root = fresh.finish();
    let marker = run
        .registry
        .marker_bytes(&run.record.workspace_id, &run.create().marker_nonce)?;
    root.durable_write(
        MARKER_FILE,
        &marker,
        if durable {
            PublishOptions::DURABLE
        } else {
            PublishOptions::ATOMIC_ONLY
        },
    )?;
    laps.lap("write.marker");
    // The index, from the stat of each entry in the private container.
    let sizes: std::collections::HashMap<&str, u64> = checkout
        .entries()
        .iter()
        .filter_map(|e| match e {
            ManifestEntry::File { path, size, .. } => size.map(|n| (path.as_str(), n)),
            ManifestEntry::Link { path, target } => Some((path.as_str(), target.len() as u64)),
        })
        .collect();
    let mut rows: Vec<StatRow> = tree
        .rows
        .iter()
        .map(|r| {
            (
                r.path.as_bytes().to_vec(),
                r.mode,
                r.oid.0,
                sizes.get(r.path.as_str()).copied(),
            )
        })
        .collect();
    for (gitlink, oid) in &tree.gitlink_oids {
        // Gitlinks keep their commit id; git never compares their stat.
        rows.push((gitlink.as_bytes().to_vec(), MODE_GITLINK, oid.0, None));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let tree_path = parent_path.join(&sname).join("tree");
    let entries = stat_rows(&tree_path, &rows, run.plan.request.threads.clamp(1, 8))?;
    let index_bytes = index::encode(&entries)?;
    laps.lap("write.index");
    let mut synced = false;
    if durable {
        synced = root.sync_filesystem().map_err(|err| {
            fail(
                "ws/new-not-durable",
                format!(
                    "the new tree could not be made durable ({}); it was not placed",
                    err.message
                ),
            )
        })?;
    }
    drop(root);
    // The record naming this container (and the tree's marker) is durable
    // before the tree can appear at the target.
    before_place()?;
    crash_point("ws-new:staged-unplaced");
    // Place: one no-replace rename. Whatever appeared at the target wins.
    let target_name = run.target_name();
    if let Err(err) = container.rename_noreplace_into("tree", &parent, &target_name) {
        return Err(match std::fs::symlink_metadata(&run.plan.target) {
            Ok(_) => fail(
                "ws/new-target-appeared",
                format!(
                    "{} appeared while the workspace was being written; nothing at it was \
                     touched and the tree was not placed",
                    run.plan.target.display()
                ),
            ),
            Err(_) => fail(
                "ws/new-place-failed",
                format!("could not rename the tree into place: {}", err.message),
            ),
        });
    }
    drop(container);
    if durable {
        let _ = parent.sync_directory("");
    }
    let _ = parent.remove_empty_dir(&sname);
    laps.lap("write.place");
    Ok((
        (written.files, written.links, written.bytes, synced),
        index_bytes,
        laps.laps,
    ))
}

/// The store's blobs, each also hashed as a git blob and compared with the
/// id the commit's tree has at the paths that name it.
struct GitChecked<'a> {
    inner: &'a checkpoint_cas::BlobReader,
    /// Content address -> git blob id.
    expect: std::collections::HashMap<String, Oid>,
}

fn content_mismatch(why: String) -> CheckpointError {
    fail(
        "ws/new-content-mismatch",
        format!(
            "the stored copy of this commit's tree does not match git's ({why}); nothing was \
             placed. Run `ckpt ws new` again: the tree is imported afresh"
        ),
    )
}

impl<'a> GitChecked<'a> {
    /// The expectations, refused before anything is written when the
    /// manifest and the tree do not name the same paths, a link's target is
    /// not its blob, or one content address stands for two git blobs.
    fn new(
        inner: &'a checkpoint_cas::BlobReader,
        tree: &GitTree,
        manifest: &TreeManifest,
    ) -> Result<GitChecked<'a>, CheckpointError> {
        let rows: std::collections::HashMap<&str, &import::Row> =
            tree.rows.iter().map(|r| (r.path.as_str(), r)).collect();
        if rows.len() != manifest.entries().len() {
            return Err(content_mismatch(format!(
                "{} paths in the tree, {} in the checkpoint",
                rows.len(),
                manifest.entries().len()
            )));
        }
        let mut expect: std::collections::HashMap<String, Oid> =
            std::collections::HashMap::with_capacity(rows.len());
        for entry in manifest.entries() {
            let row = rows
                .get(entry.path())
                .ok_or_else(|| content_mismatch(format!("{} is not in the tree", entry.path())))?;
            match entry {
                ManifestEntry::Link { target, .. } => {
                    let oid = checkpoint_gitread::hash_object("blob", target.as_bytes())
                        .map_err(|e| content_mismatch(e.to_string()))?;
                    if row.mode != MODE_LINK || oid != row.oid {
                        return Err(content_mismatch(format!("the link {}", row.path)));
                    }
                }
                ManifestEntry::File { hash, .. } => {
                    let hash = hash
                        .clone()
                        .ok_or_else(|| content_mismatch(format!("{} has no address", row.path)))?;
                    if row.mode == MODE_LINK {
                        return Err(content_mismatch(format!("{} is a link in git", row.path)));
                    }
                    if let Some(other) = expect.insert(hash, row.oid) {
                        if other != row.oid {
                            return Err(content_mismatch(format!(
                                "{} shares a content address with a different git blob",
                                row.path
                            )));
                        }
                    }
                }
            }
        }
        Ok(GitChecked { inner, expect })
    }
}

impl checkpoint_reconcile::VerifiedBlobs for GitChecked<'_> {
    fn read_verified(
        &self,
        hash: &checkpoint_format::ContentHash,
        limit: u64,
    ) -> Result<Vec<u8>, CheckpointError> {
        let bytes = self.inner.read_verified(hash, limit)?;
        let want = self
            .expect
            .get(hash.as_str())
            .ok_or_else(|| content_mismatch(format!("{} is not expected", hash.as_str())))?;
        let got = checkpoint_gitread::hash_object("blob", &bytes)
            .map_err(|e| content_mismatch(e.to_string()))?;
        if &got != want {
            return Err(content_mismatch(format!(
                "content {} is git blob {}, the tree names {}",
                &hash.as_str()[..12],
                got.to_hex(),
                want.to_hex()
            )));
        }
        Ok(bytes)
    }

    fn size_hint(&self, hash: &checkpoint_format::ContentHash) -> Option<u64> {
        self.inner.size_hint(hash)
    }
}

/// The last instant of the whole second before `now`.
fn pinned_mtime(now: std::time::SystemTime) -> std::time::SystemTime {
    let secs = now
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    std::time::UNIX_EPOCH + Duration::from_secs(secs) - Duration::from_nanos(1)
}

/// The slow path: `git worktree add` does the checkout.
fn slow(run: &mut Run<'_>, reason: &str, resumed: bool) -> Result<NewReport, CheckpointError> {
    run.notes.push(format!(
        "checked out by `git worktree add` (slower): {reason}"
    ));
    let target = run.plan.target.clone();
    let placed = resumed && run.placed();
    let t = Instant::now();
    if !placed {
        if std::fs::symlink_metadata(&target).is_ok() {
            return Err(fail(
                "ws/new-target-exists",
                format!(
                    "{} exists but holds no marker of this workspace (an interrupted `git \
                     worktree add`?); nothing was touched. Look at it, remove it with `git \
                     worktree remove --force`, then `ckpt ws new {} --continue`",
                    target.display(),
                    run.record.name
                ),
            ));
        }
        if run.plan.make_parent {
            let parent = run.parent_path();
            if let Err(err) = std::fs::create_dir(&parent) {
                if err.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(fail(
                        "ws/new-no-parent",
                        format!("cannot create {}: {err}", parent.display()),
                    ));
                }
            }
            refuse_unsafe_parent(&parent)?;
        }
        let target_text = target.to_string_lossy().into_owned();
        let mut args: Vec<&str> = vec!["worktree", "add", "--quiet"];
        let mut new_branch = run.plan.new_branch;
        if resumed && new_branch {
            if let Some(branch) = &run.plan.branch {
                let full = format!("refs/heads/{branch}");
                if run_git_ok(
                    &run.plan.common_dir,
                    &["rev-parse", "--verify", "--quiet", &full],
                ) {
                    new_branch = false;
                }
            }
        }
        let commit = run.plan.commit.clone();
        match &run.plan.branch {
            Some(branch) if new_branch => {
                args.extend(["-b", branch.as_str(), target_text.as_str(), commit.as_str()])
            }
            Some(branch) => args.extend([target_text.as_str(), branch.as_str()]),
            None => args.extend(["--detach", target_text.as_str(), commit.as_str()]),
        }
        if let Err(err) = run_writing(&run.plan.request.project_root, &args) {
            let op = run.create().op.clone();
            if std::fs::symlink_metadata(&target).is_err() {
                let _ = run.registry.discard_create(&run.record.workspace_id, &op);
            }
            return Err(fail(
                "ws/new-git-failed",
                format!("`git worktree add` failed: {}", err.reason()),
            ));
        }
        let tree = PlatformRootedDir::open(&target)?;
        let marker = run
            .registry
            .marker_bytes(&run.record.workspace_id, &run.create().marker_nonce)?;
        tree.durable_write(MARKER_FILE, &marker, PublishOptions::DURABLE)?;
        crate::registry::exclude_marker_from_git(&target);
    }
    run.timings.push(("git", t.elapsed().as_millis() as u64));
    crash_point("ws-new:attached-record-unfinished");
    let t = Instant::now();
    let record = ready(run, None)?;
    run.timings.push(("record", t.elapsed().as_millis() as u64));
    Ok(NewReport {
        record,
        method: Method::Git {
            reason: reason.to_string(),
        },
        commit: run.plan.commit.clone(),
        branch: run.plan.branch.clone(),
        checkpoint: None,
        imported: false,
        files: 0,
        links: 0,
        bytes: 0,
        synced: false,
        resumed,
        git: GitOutcome {
            kind: "attached",
            detail: "checked out by git worktree add".to_string(),
            commands: Vec::new(),
        },
        index_prepared: false,
        timings: run.timings.clone(),
        notes: run.notes.clone(),
    })
}

fn run_git_ok(root: &Path, args: &[&str]) -> bool {
    git_run(root, args).is_ok()
}

/// The record becomes `ready`.
fn ready(run: &Run<'_>, checkpoint: Option<String>) -> Result<Record, CheckpointError> {
    let op = run.create().op.clone();
    let policy = crate::policy::effective_hash(&run.plan.target, &run.plan.request.store);
    let now = now_iso();
    let (record, ()) = run
        .registry
        .update("ws-new", &run.record.workspace_id, |r| {
            if r.state != STATE_CREATING || r.create.as_ref().map(|c| &c.op) != Some(&op) {
                return Err(fail("ws/busy", "the ws new record changed under this run"));
            }
            r.state = STATE_READY.to_string();
            r.policy_hash = policy.clone();
            r.last_seen_at = now.clone();
            if checkpoint.is_some() {
                r.base_checkpoint = checkpoint.clone();
            }
            if let Some(c) = r.create.as_mut() {
                c.phase = CREATE_DONE.to_string();
                c.finished_at = Some(now.clone());
                c.staging = None;
                c.git_temp = None;
            }
            Ok(())
        })?;
    Ok(record)
}

//! `ckpt ws restore`: bring a reclaimed workspace back from its rescue.
//!
//! `ws reclaim` (and the purge of `ws reclaim --stale`) saves a working tree
//! onto the workspace's head, verifies it, deletes the tree and leaves the
//! record `reclaimed`. Restore is the way back: park, then unpark. It holds
//! to the reverse promise: it creates a tree, it never changes one that
//! exists.
//!
//! ```text
//! ckpt ws restore <name|id> [--to <dir>] [--name <n>] [--dry-run] [--yes] [--json]
//! ```
//!
//! **Source.** The checkpoint the reclaim recorded as its verified rescue
//! (`reclaim.rescue_checkpoint`). Before anything is written, every object
//! its manifest names is read back and re-hashed (the reclaim's own
//! `verify_objects`); a missing or corrupt one refuses `ws/rescue-unverified`.
//! A rescue split over two checkpoints (files changed while a delete was
//! under way) refuses `ws/restore-split-rescue`: restoring either alone would
//! present half the tree as the whole.
//!
//! **Target.** The recorded path, or `--to`. It must not exist, or be an
//! empty directory that is not a mount point; anything else refuses
//! (`ws/restore-target-exists`). Its parent must exist (restore creates no
//! parents) and must not be one other users can rename in. It may not be, lie
//! inside, or hold another live workspace, nor the store.
//!
//! **State.** Only a `reclaimed` record (or a `restoring` one an interrupted
//! run left) is restored. A quarantined or held workspace still has its tree,
//! in the trash area: `ws reclaim <ws> --move-back` returns it as it is. A
//! workspace whose `ws run` session is live is refused.
//!
//! **Steps** (each has a crash seam `ws-restore:*`, and each leaves the
//! record and the disk in a state the next run understands):
//!
//! 1. *Intent*, under the store lock and the workspace's restore lock (one
//!    restore per workspace at a time): `reclaimed -> restoring`, with the
//!    operation id, target, checkpoint, name and a fresh marker nonce; and
//!    the head's rescue stamp removed in the same turn, so GC retention
//!    cannot age the rescue out while it is being restored.
//! 2. *Stage*: a private container `<parent>/.ckpt-restore-<ws>-<rand>/`
//!    (mode 700, its path written to the record BEFORE it is made) holds
//!    `tree/`, into which the checkpoint is materialized by the fresh-tree
//!    writer `ckpt materialize` uses (`checkpoint_reconcile::fresh`:
//!    handle-relative, never-follow, every file created exclusively at its
//!    final name, every blob verified as it is read).
//! 3. *Verify* `tree/` against the checkpoint exactly: walked with nothing
//!    ignored, every file re-hashed, modes and links compared, nothing extra
//!    allowed; then a mount scan and one filesystem barrier (`syncfs`), so
//!    what is placed is on disk.
//! 4. *Mark and record*: the marker (fresh nonce) is written into the tree
//!    and the tree's identity (`device:inode:birth time`; ext4 hands a freed
//!    inode number out again at once) is recorded (`phase: staged`).
//! 5. *Place*: one `renameat2(RENAME_NOREPLACE)` of `tree` from the held
//!    container into the held parent. Whatever appeared at the target wins:
//!    the rename fails, nothing is replaced, the restore is abandoned. An
//!    empty target directory is removed with `rmdir` (which cannot remove
//!    content) just before; on Windows it refuses, as any other entry does.
//! 6. *Git* (see [`git`]): a linked worktree is registered again when its
//!    branch is still at the recorded commit and free; otherwise files only,
//!    with the commands that re-attach printed.
//! 7. *Ready*, under the store lock: the record takes the target path, the
//!    name and the fresh nonce, `released_at` and an ended session are
//!    cleared, the rescue stamp stays off (the head is the workspace's live
//!    save line again), and `restore.phase = done` keeps what was done.
//!
//! **Interrupted.** A crash before step 5 leaves the target untouched and
//! the record `restoring`; the next `ws restore --yes` starts a new attempt
//! in a new container and names the earlier one (with the command that
//! removes it: a run never deletes a container it did not make itself). A
//! crash after step 5 leaves the whole verified tree in place; the next run
//! recognises it by its identity and the operation's nonce and finishes
//! steps 6 and 7. A failure (not a crash) before step 5 removes this run's
//! own container through its handle and puts the record back to
//! `reclaimed` (with the rescue stamp back on).
//!
//! **Not restored.** What `.ckptignore` names was never rescued (build
//! output, caches: rebuild it); empty directories, directory modes,
//! ownership, extended attributes and timestamps are not either.

pub mod git;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use checkpoint_capture::{Boundary, IgnoreSet};
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{lexical_resolve, ByteBudget, PlatformRootedDir, PublishOptions};
use checkpoint_history::StoreReader;
use checkpoint_reconcile::{fresh_plan, write_fresh_tree, FreshOptions};
use checkpoint_store::seam::{crash_point, pause_point};
use checkpoint_store::{random_bytes_from, GetrandomSource, HeadStore, Publisher};

use crate::classify::Policy;
use crate::observe::observe_files;
use crate::reclaim::{advice, public_record, Blocker};
use crate::registry::{
    now_iso, read_marker_at, Record, Registry, RestoreInfo, MARKER_FILE, RESTORE_ABANDONED,
    RESTORE_DONE, RESTORE_INTENT, RESTORE_PLACED, RESTORE_STAGED, STATE_DAMAGED, STATE_HELD,
    STATE_PRESERVED, STATE_QUARANTINED, STATE_READY, STATE_RECLAIMED, STATE_RECLAIMING,
    STATE_RESTORING,
};
use crate::saved;
use git::{GitOutcome, GitPlan};

mod attach;
mod plan;
mod run;
#[cfg(windows)]
mod windows;

pub use plan::plan;

/// The name every staging container starts with: `.ckpt-restore-<ws>-<rand>`.
/// `ws reclaim` and `ws status` treat any entry so named as private (H136,
/// H139): never rescued as itself, never deleted as build output.
pub const STAGING_PREFIX: &str = ".ckpt-restore-";

/// Document schema of the plan and report JSON.
pub const RESTORE_SCHEMA: i64 = 1;

/// What the owner asked for.
#[derive(Debug, Clone, Default)]
pub struct RestoreOptions {
    /// Restore here instead of the recorded path.
    pub to: Option<PathBuf>,
    /// Give the workspace this name (when its old one is taken).
    pub name: Option<String>,
    /// Restore the files without git, asking git nothing (the owner's
    /// explicit choice when git cannot say whether the commit is there:
    /// R3.3).
    pub files_only: bool,
}

/// What is at the target now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetState {
    /// Nothing: the path will be created.
    Absent,
    /// An empty directory: it will be removed and replaced.
    EmptyDir,
    /// The tree an earlier run of this operation placed.
    Placed,
}

impl TargetState {
    fn word(self) -> &'static str {
        match self {
            TargetState::Absent => "absent",
            TargetState::EmptyDir => "empty_dir",
            TargetState::Placed => "placed",
        }
    }
}

/// A restore, planned. Writes nothing.
#[derive(Debug, Clone)]
pub struct RestorePlan {
    pub record: Record,
    /// The unfinished operation this run continues, if any.
    pub resume: Option<RestoreInfo>,
    pub op: String,
    pub target: PathBuf,
    pub name: String,
    pub head: String,
    /// The last of `checkpoints`.
    pub checkpoint: String,
    /// Every checkpoint the rescue is made of, oldest first.
    pub checkpoints: Vec<String>,
    pub files: u64,
    pub bytes: u64,
    pub objects_verified: u64,
    pub bytes_verified: u64,
    pub target_state: TargetState,
    pub git: GitPlan,
    /// Staging containers earlier attempts left that are still there.
    pub leftovers: Vec<String>,
    pub notes: Vec<String>,
    pub blockers: Vec<Blocker>,
}

fn count(value: u64) -> JsonValue {
    JsonValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn strings(items: &[String]) -> JsonValue {
    JsonValue::Array(items.iter().map(|s| JsonValue::from(s.as_str())).collect())
}

/// The exact command that removes a staging container a run left.
pub fn leftover_command(path: &str) -> String {
    advice::remove_folder(path)
}

/// Can the container at `path` hold a tree that stood at its target? Its mark
/// says so ([`crate::register::engine::keep_public_mark`]).
#[cfg(windows)]
pub fn may_hold_yours(path: &str) -> bool {
    let holds = |name: &str| std::fs::symlink_metadata(Path::new(path).join(name)).is_ok();
    holds("tree") && holds(crate::register::evidence::SENTINEL)
}

impl RestorePlan {
    /// `ok`, `refused` or `cannot_tell`: what the CLI exits on.
    pub fn verdict(&self) -> &'static str {
        if self.blockers.iter().any(|b| b.cannot_tell) {
            "cannot_tell"
        } else if self.blockers.is_empty() {
            "ok"
        } else {
            "refused"
        }
    }

    /// Where this run's staging container goes (beside the target).
    pub fn staging_parent(&self) -> PathBuf {
        self.target
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf)
    }

    /// The sentence about what does not come back.
    pub fn not_restored(&self) -> String {
        let freed = self
            .record
            .reclaim
            .as_ref()
            .filter(|info| info.ignored_files > 0)
            .map(|info| {
                format!(
                    " ({} file(s), {} byte(s) were freed unsaved when it was reclaimed)",
                    info.ignored_files, info.ignored_bytes
                )
            })
            .unwrap_or_default();
        format!(
            "what .ckptignore names (build output, caches) was never in the rescue and is not \
             restored{freed}: rebuild it. Empty directories, {} are not restored either",
            if cfg!(windows) {
                "access lists, attributes (read-only, hidden), named data streams and times"
            } else {
                "directory modes, ownership, extended attributes and timestamps"
            }
        )
    }

    /// The `ws restore --dry-run --json` document (schema 1).
    ///
    /// ```text
    /// { "schema": 1, "action": "restore", "dry_run": bool, "executed": false,
    ///   "verdict": "ok" | "refused" | "cannot_tell",
    ///   "workspace": { <registry record without marker_nonce> },
    ///   "operation": "<op>", "resumed": bool, "name": "<name>",
    ///   "head": "<head>", "checkpoint": "<id>", "target": "<path>",
    ///   "target_state": "absent" | "empty_dir" | "placed",
    ///   "staging_parent": "<dir>", "files": n, "bytes": n,
    ///   "objects_verified": n, "bytes_verified": n,
    ///   "git": { "kind": "none" | "attach" | "files_only", "layout", .. },
    ///   "not_restored": "<sentence>", "leftovers": [..], "notes": [..],
    ///   "blockers": [ { "code", "message", "cannot_tell" } ] }
    /// ```
    pub fn to_json(&self, dry_run: bool) -> JsonValue {
        let mut o = JsonObject::new();
        o.set("schema", JsonValue::Int(RESTORE_SCHEMA));
        o.set("action", JsonValue::from("restore"));
        o.set("dry_run", JsonValue::Bool(dry_run));
        o.set("executed", JsonValue::Bool(false));
        o.set("verdict", JsonValue::from(self.verdict()));
        o.set("workspace", JsonValue::Object(public_record(&self.record)));
        o.set("operation", JsonValue::from(self.op.as_str()));
        o.set("resumed", JsonValue::Bool(self.resume.is_some()));
        o.set("name", JsonValue::from(self.name.as_str()));
        o.set("head", JsonValue::from(self.head.as_str()));
        o.set("checkpoint", JsonValue::from(self.checkpoint.as_str()));
        o.set("checkpoints", strings(&self.checkpoints));
        o.set(
            "target",
            JsonValue::from(self.target.to_string_lossy().as_ref()),
        );
        o.set("target_state", JsonValue::from(self.target_state.word()));
        o.set(
            "staging_parent",
            JsonValue::from(self.staging_parent().to_string_lossy().as_ref()),
        );
        o.set("files", count(self.files));
        o.set("bytes", count(self.bytes));
        o.set("objects_verified", count(self.objects_verified));
        o.set("bytes_verified", count(self.bytes_verified));
        o.set("git", self.git.to_json());
        o.set(
            "not_restored",
            JsonValue::from(self.not_restored().as_str()),
        );
        o.set("leftovers", strings(&self.leftovers));
        o.set("notes", strings(&self.notes));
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

fn fail(code: &'static str, message: impl Into<String>, record: &Record) -> CheckpointError {
    refusal(
        code,
        message,
        JsonObject::from([(
            "workspace_id",
            JsonValue::from(record.workspace_id.as_str()),
        )]),
    )
}

fn new_hex(bytes: usize) -> Result<String, CheckpointError> {
    let raw = random_bytes_from(&GetrandomSource, bytes)?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// `device:inode[:birth ns]` of the directory `name` in `parent`, from one
/// no-follow stat. The birth time is there where the filesystem has one: a
/// directory created after another was removed can get its inode number.
pub(crate) fn identity_of(parent: &PlatformRootedDir, name: &str) -> Option<String> {
    let meta = parent.metadata(name).ok()??;
    if meta.kind != checkpoint_fs::EntryKind::Dir {
        return None;
    }
    let from_handle = || {
        parent
            .open_child_root(name)
            .ok()
            .map(|dir| crate::reclaim::identity_text(dir.identity()))
    };
    match meta.facts {
        Some(facts) => match (facts.device, facts.inode) {
            (Some(device), Some(inode)) => Some(match facts.birth_ns {
                Some(birth) => format!("{device}:{inode}:{birth}"),
                None => format!("{device}:{inode}"),
            }),
            _ => from_handle(),
        },
        None => from_handle(),
    }
}

/// Is the tree at `target` the one `op` placed? Its identity is the recorded
/// one and its marker names this workspace with the operation's nonce.
#[cfg(not(windows))]
fn is_placed(target: &Path, workspace_id: &str, op: &RestoreInfo) -> Result<bool, CheckpointError> {
    let Some(want) = &op.tree_identity else {
        return Ok(false);
    };
    let (Some(parent), Some(name)) = (target.parent(), target.file_name().and_then(|n| n.to_str()))
    else {
        return Ok(false);
    };
    let Ok(parent) = PlatformRootedDir::open(parent) else {
        return Ok(false);
    };
    if identity_of(&parent, name).as_deref() != Some(want.as_str()) {
        return Ok(false);
    }
    let Ok(tree) = parent.open_child_root(name) else {
        return Ok(false);
    };
    Ok(matches!(read_marker_at(&tree), Ok(Some(m))
        if m.workspace_id == workspace_id && m.marker_nonce == op.marker_nonce))
}

#[cfg(windows)]
use windows::is_placed;

/// The quarantine refusal: the tree still exists, in the trash area.
fn quarantined(store: &Path, record: &Record) -> CheckpointError {
    let trash = record
        .reclaim
        .as_ref()
        .map_or(String::new(), |i| i.trash_path.clone());
    fail(
        "ws/restore-quarantined",
        format!(
            "{} is {} and its tree is still in the trash area at {trash}; nothing needs \
             restoring. {} returns it to {} as it is",
            record.name,
            record.state,
            advice::move_back_command(store, &record.name),
            record.path
        ),
        record,
    )
}

/// Where `path` really leads: its parent made canonical (every link on the
/// way resolved) with its own name kept as it is (a link AT the path is the
/// thing found there, never followed), else the path made lexically
/// absolute. Plain where the plain form names the same place
/// ([`checkpoint_fs::ntfs::real_path`]): a recorded path is plain, and a
/// verbatim answer never equalled it, so every Windows restore read as "the
/// parent moved".
pub(crate) fn real_path(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => match checkpoint_fs::ntfs::real_path(parent) {
            Ok(real) => real.join(name),
            Err(_) => lexical_resolve(path),
        },
        _ => lexical_resolve(path),
    }
}

fn components(path: &Path, fold: bool) -> Vec<String> {
    path.components()
        .map(|c| {
            let text = c.as_os_str().to_string_lossy().into_owned();
            if fold {
                text.to_lowercase()
            } else {
                text
            }
        })
        .collect()
}

/// `inner` is `outer` or lies beneath it, comparing names case-folded where
/// the filesystem folds them; on Windows as NTFS compares them, whatever
/// `fold` says (docs/HAZARDS.md W31).
fn within(inner: &Path, outer: &Path, fold: bool) -> bool {
    if cfg!(windows) {
        return checkpoint_fs::ntfs::path_within(inner, outer);
    }
    let (inner, outer) = (components(inner, fold), components(outer, fold));
    inner.len() >= outer.len() && inner[..outer.len()] == outer[..]
}

fn same_path(a: &Path, b: &Path, fold: bool) -> bool {
    if cfg!(windows) {
        return checkpoint_fs::ntfs::same_path(a, b);
    }
    components(a, fold) == components(b, fold)
}

/// The places another live record holds, each as written and as it really
/// leads now: its path, the target of a restore it has under way, and the
/// trash area its tree waits in (a tree restored there would be carried
/// along by `--move-back` or deleted by a purge, review F8).
fn claims_of(other: &Record) -> Vec<(PathBuf, &'static str)> {
    let mut raw: Vec<(PathBuf, &'static str)> = vec![(PathBuf::from(&other.path), "the path")];
    if let Some(op) = other.restore.as_ref().filter(|op| op.in_progress()) {
        raw.push((PathBuf::from(&op.target), "the restore target"));
    }
    if let Some(info) = &other.reclaim {
        raw.push((PathBuf::from(&info.trash_path), "the trash area"));
    }
    let mut out = Vec::new();
    for (path, what) in raw {
        // Also when a folder above it is gone, or is a link by now.
        #[cfg(windows)]
        let real = crate::registry::resolved(&path);
        #[cfg(not(windows))]
        let real = real_path(&path);
        if real != path {
            out.push((real, what));
        }
        out.push((path, what));
    }
    out
}

/// `device:inode[:birth ns]` of the directory at `dir` (see [`identity_of`]),
/// read through its parent.
pub(crate) fn dir_identity(dir: &Path) -> Option<String> {
    let (parent, name) = (dir.parent()?, dir.file_name()?.to_str()?);
    identity_of(&PlatformRootedDir::open(parent).ok()?, name)
}

/// Two identity texts name the same directory: equal, or (one of them
/// without a birth time, as a record can be) the same `device:inode`.
fn same_identity(a: &str, b: &str) -> bool {
    let (pa, pb): (Vec<&str>, Vec<&str>) = (a.split(':').collect(), b.split(':').collect());
    if pa.len() == pb.len() {
        return a == b;
    }
    pa.len() >= 2 && pb.len() >= 2 && pa[..2] == pb[..2]
}

/// The directory at `path` is owned by the user running this.
fn owned_by_me(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let me = checkpoint_fs::account::effective_uid();
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && Some(m.uid()) == me)
    }
    #[cfg(windows)]
    {
        let owner = PlatformRootedDir::open(path).and_then(|dir| dir.owner_sid(""));
        let mine = |sid: &str| checkpoint_fs::windows_owner_is_mine(sid).unwrap_or(false);
        owner.is_ok_and(|owner| owner.as_deref().is_some_and(mine))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        false
    }
}

/// Files (and links) and bytes `manifest` holds.
fn totals_of(manifest: &checkpoint_reconcile::TreeManifest) -> (u64, u64) {
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    for entry in manifest.entries() {
        files += 1;
        if let checkpoint_reconcile::manifest::ManifestEntry::File { size, .. } = entry {
            bytes = bytes.saturating_add(size.unwrap_or(0));
        }
    }
    (files, bytes)
}

/// The tree a rescue made of `parts` (oldest first) stands for: the first
/// part's entries, each later part's entries replacing or adding to them
/// (what a delete under way had not yet removed, and what was written
/// meanwhile). Refuses a combination that is not a tree: a path that is a
/// file in one part and a directory in another.
fn source_manifest(
    reader: &StoreReader,
    parts: &[String],
) -> Result<checkpoint_reconcile::TreeManifest, String> {
    use checkpoint_reconcile::manifest::ManifestEntry;
    let mut manifests = Vec::new();
    for part in parts {
        manifests.push(
            saved::load_manifest(reader, part)
                .map_err(|why| format!("checkpoint {}: {why}", short(part)))?,
        );
    }
    let Some(first) = manifests.first() else {
        return Err("no checkpoint".to_string());
    };
    if manifests.len() == 1 {
        return Ok(first.clone());
    }
    let mut merged: std::collections::BTreeMap<String, ManifestEntry> =
        std::collections::BTreeMap::new();
    for manifest in &manifests {
        if manifest.scope().is_some() {
            return Err("a checkpoint is scoped to part of the tree".to_string());
        }
        for entry in manifest.entries() {
            merged.insert(entry.path().to_string(), entry.clone());
        }
    }
    let paths: HashSet<&str> = merged.keys().map(String::as_str).collect();
    for path in merged.keys() {
        let mut ancestor = Path::new(path.as_str()).parent();
        while let Some(dir) = ancestor.filter(|d| !d.as_os_str().is_empty()) {
            if paths.contains(dir.to_string_lossy().as_ref()) {
                return Err(format!(
                    "{} is a file in one checkpoint and a directory holding {path} in another",
                    dir.display()
                ));
            }
            ancestor = dir.parent();
        }
    }
    let mut entries: Vec<ManifestEntry> = merged.into_values().collect();
    entries.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(a.path(), b.path()));
    checkpoint_reconcile::TreeManifest::new(
        first.root_id().map(str::to_string),
        first.ignore_patterns().to_vec(),
        None,
        entries,
    )
    .map_err(|err| err.message)
}

/// `--to`, made absolute against the working directory, its parent
/// resolved (symlinks too) and its own name kept as typed.
fn resolve_target(raw: &Path) -> Result<PathBuf, CheckpointError> {
    let absolute = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| {
                refusal(
                    "ws/path-unreadable",
                    format!("the working directory cannot be read: {err}"),
                    JsonObject::new(),
                )
            })?
            .join(raw)
    };
    let lexical = lexical_resolve(&absolute);
    let (Some(parent), Some(name)) = (lexical.parent(), lexical.file_name()) else {
        return Err(refusal(
            "ws/restore-no-parent",
            format!("{} names no directory to restore into", raw.display()),
            JsonObject::new(),
        ));
    };
    match checkpoint_fs::ntfs::real_path(parent) {
        Ok(real) => Ok(real.join(name)),
        // Kept as typed: the plan refuses a missing parent by name.
        Err(_) => Ok(lexical.clone()),
    }
}

/// The target's parent must exist, be a directory, and not be one other
/// users can rename entries in (the staging container and the placed tree
/// live there): owned by this user or root, and not writable by everyone
/// unless sticky. Group write is accepted (a user-private group is the
/// common case, umask 002); the residual is H139.
fn parent_blocker(parent: &Path) -> Option<Blocker> {
    let meta = match std::fs::metadata(parent) {
        Ok(meta) if meta.is_dir() => meta,
        Ok(_) => {
            return Some(Blocker::verdict(
                "ws/restore-no-parent",
                format!("{} is not a directory", parent.display()),
            ))
        }
        Err(err) => {
            return Some(Blocker::verdict(
                "ws/restore-no-parent",
                format!(
                    "{} does not exist or cannot be read ({err}); restore creates no parent \
                     directories, make it first or choose another place with --to",
                    parent.display()
                ),
            ))
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.mode();
        let me = checkpoint_fs::account::effective_uid();
        let foreign_owner = me.is_some_and(|me| meta.uid() != me && meta.uid() != 0);
        let world_renames = mode & 0o002 != 0 && mode & 0o1000 == 0;
        if foreign_owner || world_renames {
            return Some(Blocker::verdict(
                "ws/restore-parent-unsafe",
                format!(
                    "{} is {}, so another user could rename the restored tree or its staging \
                     directory while the restore works; restore somewhere only you control \
                     with --to",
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
    #[cfg(not(unix))]
    let _ = meta;
    None
}

/// What is at `target`, or why the restore cannot go there. A directory
/// there that carries a workspace marker is named as that workspace's tree,
/// with the way out (review F7: a ckpt that predates `ws restore` can adopt
/// a tree an interrupted restore placed).
fn target_state(store: &Path, target: &Path, workspace_id: &str) -> Result<TargetState, Blocker> {
    if let Some(marker) = PlatformRootedDir::open(target)
        .ok()
        .and_then(|dir| read_marker_at(&dir).ok().flatten())
    {
        return Err(Blocker::verdict(
            "ws/restore-target-adopted",
            format!(
                "{} holds a workspace tree already: its marker names {}{}. Nothing was \
                 written. If it is the tree an interrupted restore placed and something (an \
                 older ckpt's `ws adopt`) registered it since, it is safe where it is: \
                 {} lets go of this restore, and the rescue stays restorable elsewhere with \
                 --to",
                target.display(),
                marker.workspace_id,
                if marker.workspace_id == workspace_id {
                    " (this workspace, under another nonce: not a tree this restore placed)"
                } else {
                    ""
                },
                advice::restore_by_id_command(store, workspace_id, "--abandon")
            ),
        ));
    }
    #[cfg(not(windows))]
    let exists = |what: String| {
        Blocker::verdict(
            "ws/restore-target-exists",
            format!(
                "{} {what}; a restore never writes into or over anything. Move it away, or \
                 restore somewhere else with --to",
                target.display()
            ),
        )
    };
    match std::fs::symlink_metadata(target) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(TargetState::Absent),
        // Nothing can have this name, which the plan refuses itself.
        #[cfg(windows)]
        Err(err) if err.kind() == std::io::ErrorKind::InvalidFilename => Ok(TargetState::Absent),
        Err(err) => Err(Blocker::cannot_tell(
            "ws/path-unreadable",
            format!("{} cannot be looked at: {err}", target.display()),
        )),
        #[cfg(windows)]
        Ok(meta) => Err(windows::taken(target, &meta)),
        #[cfg(not(windows))]
        Ok(meta) if meta.file_type().is_symlink() => Err(exists("is a symbolic link".into())),
        #[cfg(not(windows))]
        Ok(meta) if meta.is_dir() => {
            if checkpoint_fs::mounts::is_mount_point(target).unwrap_or(true) {
                return Err(exists(
                    "is a mount point (or cannot be shown not to be)".into(),
                ));
            }
            match std::fs::read_dir(target) {
                Ok(mut entries) => match entries.next() {
                    None => Ok(TargetState::EmptyDir),
                    Some(_) => Err(exists("exists and is not empty".into())),
                },
                Err(err) => Err(Blocker::cannot_tell(
                    "ws/path-unreadable",
                    format!("{} cannot be listed: {err}", target.display()),
                )),
            }
        }
        #[cfg(not(windows))]
        Ok(_) => Err(exists("exists and is not a directory".into())),
    }
}

/// What a restore did.
#[derive(Debug, Clone)]
pub struct RestoreReport {
    pub record: Record,
    pub resumed: bool,
    pub target: PathBuf,
    pub checkpoint: String,
    pub files: u64,
    pub bytes: u64,
    pub git: GitOutcome,
    pub leftovers: Vec<String>,
    pub notes: Vec<String>,
}

impl RestoreReport {
    /// The `ws restore --yes --json` document (schema 1).
    ///
    /// ```text
    /// { "schema": 1, "action": "restored", "executed": true, "resumed": bool,
    ///   "workspace": { <the ready record without marker_nonce> },
    ///   "target": "<path>", "checkpoint": "<id>", "files": n, "bytes": n,
    ///   "git": { "kind": "none" | "attached" | "files_only" | "partial",
    ///            "detail", "commands": [..] },
    ///   "leftovers": [..], "notes": [..] }
    /// ```
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("schema", JsonValue::Int(RESTORE_SCHEMA)),
            ("action", JsonValue::from("restored")),
            ("executed", JsonValue::Bool(true)),
            ("resumed", JsonValue::Bool(self.resumed)),
            ("workspace", JsonValue::Object(public_record(&self.record))),
            (
                "target",
                JsonValue::from(self.target.to_string_lossy().as_ref()),
            ),
            ("checkpoint", JsonValue::from(self.checkpoint.as_str())),
            ("files", count(self.files)),
            ("bytes", count(self.bytes)),
            ("git", self.git.to_json()),
            ("leftovers", strings(&self.leftovers)),
            ("notes", strings(&self.notes)),
        ]))
    }
}

/// The staging container this run made, held open.
struct Staging {
    name: String,
    path: PathBuf,
    container: PlatformRootedDir,
}

struct Run<'a> {
    registry: &'a Registry,
    store: PathBuf,
    plan: RestorePlan,
    /// The operation as recorded now.
    op: RestoreInfo,
    parent: Option<PlatformRootedDir>,
    staging: Option<Staging>,
}

/// Run a restore. The plan must have no blockers (the caller shows and
/// refuses them first), and the caller must hold
/// [`Registry::restore_lock`] for this workspace for the whole call.
pub fn execute(registry: &Registry, plan: RestorePlan) -> Result<RestoreReport, CheckpointError> {
    if let Some(blocker) = plan.blockers.first() {
        return Err(refusal(
            blocker.code,
            blocker.message.clone(),
            JsonObject::new(),
        ));
    }
    #[cfg(windows)]
    {
        let id = plan.record.workspace_id.clone();
        run_plan(registry, plan).map_err(|err| windows::with_the_way_on(registry, &id, err))
    }
    #[cfg(not(windows))]
    run_plan(registry, plan)
}

fn run_plan(registry: &Registry, plan: RestorePlan) -> Result<RestoreReport, CheckpointError> {
    if let Some(op) = &plan.resume {
        attach::check_staging_paths(&plan.record, op)?;
    }
    let placed = plan.target_state == TargetState::Placed;
    let mut run = Run {
        store: registry.store().to_path_buf(),
        op: RestoreInfo {
            op: plan.op.clone(),
            phase: RESTORE_INTENT.to_string(),
            target: plan.target.to_string_lossy().into_owned(),
            name: plan.name.clone(),
            checkpoint: plan.checkpoint.clone(),
            checkpoints: plan.checkpoints.clone(),
            from_reclaim: None,
            marker_nonce: String::new(),
            staging: Vec::new(),
            tree_identity: None,
            git_temp: None,
            reclaim_op: plan.record.reclaim.as_ref().map(|i| i.op.clone()),
            started_at: now_iso(),
            restored_at: None,
            git: None,
            note: None,
            register: None,
        },
        registry,
        plan,
        parent: None,
        staging: None,
    };
    run.claim(placed)?;
    crash_point("ws-restore:intent-recorded-nothing-staged");
    pause_point("ws-restore:intent-recorded-before-staging");
    // A linked worktree comes back through the atomic registration.
    if let GitPlan::Attach(attach) = run.plan.git.clone() {
        return run.attached(attach);
    }
    if !placed {
        if let Err(err) = run.stage_and_place() {
            return Err(run.abandon(err));
        }
    }
    run.finish()
}

/// The history state a restore of `record` came from, and goes back to when
/// it is let go of: `recycled` when the rescue it restores is the one a
/// recycle recorded (its `reclaim.op` is the recycle's), else `reclaimed`.
fn history_state(record: &Record) -> &'static str {
    match (&record.recycle, &record.reclaim) {
        (Some(recycle), Some(info))
            if (recycle.phase == crate::registry::RECYCLE_DONE
                || recycle.phase == crate::registry::RECYCLE_ABANDONED)
                && recycle.op == info.op =>
        {
            crate::registry::STATE_RECYCLED
        }
        _ => STATE_RECLAIMED,
    }
}

/// Put a `restoring` record back to `reclaimed` (only while it is still the
/// operation `op`, when one is named) with its rescue stamped again FIRST:
/// a crash between the two leaves a `restoring` record with a stamped
/// rescue, which ages like any rescue and which the next run handles, never
/// a reclaimed one whose rescue silently stopped ageing (review F10).
fn let_go(
    registry: &Registry,
    id: &str,
    op: Option<&str>,
    note: &str,
) -> Result<(), CheckpointError> {
    registry.with_store_lock("ws-restore", || {
        let Some(mut record) = registry
            .list()?
            .records
            .into_iter()
            .find(|r| r.workspace_id == id)
        else {
            return Ok(());
        };
        if record.state != STATE_RESTORING
            || op.is_some_and(|op| record.restore.as_ref().is_none_or(|r| r.op != op))
        {
            return Ok(());
        }
        if let Some(head) = &record.rescue_head {
            let publisher = Publisher::open(registry.store())?;
            let heads = HeadStore::new(&publisher);
            if heads.exists(head)? {
                heads.stamp_workspace_rescue(head, id)?;
            }
        }
        if let Some(info) = record.restore.as_mut() {
            // A kept container that may hold a tree that was public keeps
            // that history in itself before the phase that said so is
            // overwritten (finding 3).
            if crate::register::evidence::may_have_been_public(&info.phase, false) {
                for path in &info.staging {
                    crate::register::engine::keep_public_mark(Path::new(path))?;
                }
            }
            info.phase = RESTORE_ABANDONED.to_string();
            info.staging
                .retain(|p| std::fs::symlink_metadata(p).is_ok());
            info.note = Some(note.to_string());
        }
        record.state = history_state(&record).to_string();
        record.last_seen_at = now_iso();
        registry.write_locked(&record)?;
        Ok(())
    })
}

/// `ckpt ws restore <ws> --abandon`: let go of a restore that stopped and
/// will not be finished, or of a `restoring` record that lost its operation
/// (an older ckpt rewrote it). Deletes nothing: the record goes back to
/// `reclaimed` and its rescue is stamped again (retention ages it from now);
/// staging an attempt left is named for the owner to remove. Refused while
/// the tree an earlier run placed stands at the target: that restore is
/// finished with `--yes` instead. The caller holds the restore lock.
pub fn abandon(registry: &Registry, record: &Record) -> Result<Record, CheckpointError> {
    if record.state != STATE_RESTORING {
        return Err(fail(
            "ws/not-restoring",
            format!(
                "{} is {}, not being restored; there is nothing to abandon",
                record.name, record.state
            ),
            record,
        ));
    }
    let mut note = "abandoned with `ws restore --abandon`".to_string();
    if let Some(op) = record.restore.as_ref().filter(|op| op.in_progress()) {
        attach::check_staging_paths(record, op)?;
        if op.register.is_some() {
            // A registration this restore was publishing: the state table
            // (design section 4, R3.1), never deleting a tree that may have
            // been public.
            for line in attach::abandon_attached(registry.store(), record, op)? {
                note.push_str(&format!("; {line}"));
            }
        } else if is_placed(Path::new(&op.target), &record.workspace_id, op)? {
            return Err(fail(
                "ws/restore-placed",
                format!(
                    "the restored tree of {} already stands at {}; finish the restore with {} \
                     instead",
                    record.name,
                    op.target,
                    advice::restore_command(registry.store(), record, &["--yes"])
                ),
                record,
            ));
        }
    }
    let_go(registry, &record.workspace_id, None, &note)?;
    registry.resolve(&record.workspace_id)
}

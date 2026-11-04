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
//!    content) just before.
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
use crate::reclaim::{public_record, Blocker};
use crate::registry::{
    now_iso, read_marker_at, Record, Registry, RestoreInfo, MARKER_FILE, RESTORE_ABANDONED,
    RESTORE_ATTACHING, RESTORE_DONE, RESTORE_INTENT, RESTORE_PLACED, RESTORE_STAGED, STATE_DAMAGED,
    STATE_HELD, STATE_PRESERVED, STATE_QUARANTINED, STATE_READY, STATE_RECLAIMED, STATE_RECLAIMING,
    STATE_RESTORING,
};
use crate::saved;
use git::{GitOutcome, GitPlan};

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
    format!("rm -rf -- {}", git::q(path))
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
             restored{freed}: rebuild it. Empty directories, directory modes, ownership, \
             extended attributes and timestamps are not restored either"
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
fn is_placed(target: &Path, workspace_id: &str, op: &RestoreInfo) -> bool {
    let Some(want) = &op.tree_identity else {
        return false;
    };
    let (Some(parent), Some(name)) = (target.parent(), target.file_name().and_then(|n| n.to_str()))
    else {
        return false;
    };
    let Ok(parent) = PlatformRootedDir::open(parent) else {
        return false;
    };
    if identity_of(&parent, name).as_deref() != Some(want.as_str()) {
        return false;
    }
    let Ok(tree) = parent.open_child_root(name) else {
        return false;
    };
    matches!(read_marker_at(&tree), Ok(Some(m))
        if m.workspace_id == workspace_id && m.marker_nonce == op.marker_nonce)
}

/// The quarantine refusal: the tree still exists, in the trash area.
fn quarantined(record: &Record) -> CheckpointError {
    let trash = record
        .reclaim
        .as_ref()
        .map_or(String::new(), |i| i.trash_path.clone());
    fail(
        "ws/restore-quarantined",
        format!(
            "{} is {} and its tree is still in the trash area at {trash}; nothing needs \
             restoring. `ckpt ws reclaim {} --move-back` returns it to {} as it is",
            record.name, record.state, record.name, record.path
        ),
        record,
    )
}

/// Where `path` really leads: its parent made canonical (every link on the
/// way resolved) with its own name kept as it is (a link AT the path is the
/// thing found there, never followed), else the path made lexically
/// absolute.
fn real_path(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => match std::fs::canonicalize(parent) {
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
/// the filesystem folds them.
fn within(inner: &Path, outer: &Path, fold: bool) -> bool {
    let (inner, outer) = (components(inner, fold), components(outer, fold));
    inner.len() >= outer.len() && inner[..outer.len()] == outer[..]
}

fn same_path(a: &Path, b: &Path, fold: bool) -> bool {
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
        let me = std::fs::metadata("/proc/self").ok().map(|m| m.uid());
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && Some(m.uid()) == me)
    }
    #[cfg(not(unix))]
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
    match std::fs::canonicalize(parent) {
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
        let me = std::fs::metadata("/proc/self").ok().map(|m| m.uid());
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
fn target_state(target: &Path, workspace_id: &str) -> Result<TargetState, Blocker> {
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
                 `ckpt ws restore {workspace_id} --abandon` lets go of this restore, and the \
                 rescue stays restorable elsewhere with --to",
                target.display(),
                marker.workspace_id,
                if marker.workspace_id == workspace_id {
                    " (this workspace, under another nonce: not a tree this restore placed)"
                } else {
                    ""
                }
            ),
        ));
    }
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
        Err(err) => Err(Blocker::cannot_tell(
            "ws/path-unreadable",
            format!("{} cannot be looked at: {err}", target.display()),
        )),
        Ok(meta) if meta.file_type().is_symlink() => Err(exists("is a symbolic link".into())),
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
        Ok(_) => Err(exists("exists and is not a directory".into())),
    }
}

/// Look at `record` and say what restoring it would do. Reads the store
/// (every object of the rescue is read back and re-hashed) and the disk;
/// writes nothing.
pub fn plan(
    registry: &Registry,
    record: Record,
    options: &RestoreOptions,
) -> Result<RestorePlan, CheckpointError> {
    if record.backend == "broker-linked-prototype" {
        return Err(fail(
            "ws/vcs-unsupported",
            "this workspace belongs to the explicit linked broker prototype",
            &record,
        ));
    }
    let resume =
        match record.state.as_str() {
            STATE_RECLAIMED | crate::registry::STATE_RECYCLED => None,
            STATE_RESTORING => match record.restore.clone().filter(RestoreInfo::in_progress) {
                Some(op) => Some(op),
                None => {
                    return Err(fail(
                        "ws/restore-record-damaged",
                        format!(
                            "{} says it is being restored but its record names no operation (a \
                             ckpt that predates `ws restore` rewrote it); `ckpt ws restore {} \
                             --abandon` puts it back to reclaimed with its rescue",
                            record.name, record.name
                        ),
                        &record,
                    ))
                }
            },
            STATE_QUARANTINED | STATE_HELD => return Err(quarantined(&record)),
            STATE_RECLAIMING if record.reclaim.as_ref().is_some_and(|i| i.due_at.is_some()) => {
                return Err(quarantined(&record))
            }
            STATE_RECLAIMING => {
                return Err(fail(
                    "ws/restore-reclaim-unfinished",
                    format!(
                        "the reclaim of {} has not finished; `ckpt ws reclaim {} --yes` finishes \
                     or reports it, then it can be restored",
                        record.name, record.name
                    ),
                    &record,
                ))
            }
            STATE_READY => {
                return Err(fail(
                    "ws/restore-not-reclaimed",
                    format!(
                        "{} is not reclaimed: it is a ready workspace at {}. There is nothing to \
                     restore",
                        record.name, record.path
                    ),
                    &record,
                ))
            }
            STATE_DAMAGED => {
                return Err(fail(
                    "ws/reclaim-damaged",
                    format!(
                    "the reclaim of {} ended with its rescue not whole ({}); it is not restored \
                     from here. Look first: `ckpt restore-files {} --root <empty dir> \
                     --accept-different-root --dry-run`",
                    record.name,
                    record
                        .reclaim
                        .as_ref()
                        .and_then(|i| i.note.as_deref())
                        .unwrap_or("no detail was recorded"),
                    record.rescue_head.as_deref().unwrap_or("<head>")
                ),
                    &record,
                ))
            }
            STATE_PRESERVED => return Err(fail(
                "ws/preserved",
                "this workspace is preserved with retained artifacts; it is not restored in place",
                &record,
            )),
            other => {
                return Err(fail(
                    "ws/restore-not-reclaimed",
                    format!("{} is {other}; there is nothing to restore", record.name),
                    &record,
                ))
            }
        };

    // A recycle that has not readied the workspace it made: finish it first
    // (its `--continue` reads this record).
    if let (crate::registry::STATE_RECYCLED, Some(recycle)) =
        (record.state.as_str(), &record.recycle)
    {
        if registry.list()?.records.iter().any(|r| {
            r.workspace_id == recycle.into_id && r.state == crate::registry::STATE_CREATING
        }) {
            return Err(fail(
                "ws/recycle-unfinished",
                format!(
                    "the recycle of {} into `{}` has not finished; `ckpt ws new {} --continue` \
                     finishes it, then this restore can run",
                    record.name, recycle.into_name, recycle.into_name
                ),
                &record,
            ));
        }
    }
    let store = registry.store().to_path_buf();
    let mut blockers: Vec<Blocker> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    let info = record.reclaim.as_ref();
    // ---- the target ---------------------------------------------------
    // Every target is judged by where it REALLY leads: its parent resolved
    // (symlinks too), the name kept. The recorded path was canonical when it
    // was recorded; a symlink put in place of a directory on it since
    // (H139, review F2) would otherwise carry the tree somewhere else
    // (inside another workspace, into the store) under checks made on text.
    let asked = match (&options.to, &resume) {
        (Some(to), _) => Some(resolve_target(to)?),
        _ => None,
    };
    let recorded_target = match &resume {
        Some(op) => PathBuf::from(&op.target),
        None => PathBuf::from(&record.path),
    };
    let target = match &asked {
        Some(asked) => asked.clone(),
        None => real_path(&recorded_target),
    };
    let placed = resume
        .as_ref()
        .is_some_and(|op| is_placed(Path::new(&op.target), &record.workspace_id, op));
    if let (true, Some(op)) = (placed, &resume) {
        if target != Path::new(&op.target) {
            blockers.push(Blocker::verdict(
                "ws/restore-path-differs",
                format!(
                    "an earlier run of this restore already placed the tree at {}; finish it \
                     without --to",
                    op.target
                ),
            ));
        }
    }
    if asked.is_none() && !placed {
        let to_command = format!(
            "ckpt ws restore {} --to {} --dry-run",
            record.workspace_id,
            git::q(&target.to_string_lossy())
        );
        if target != recorded_target {
            blockers.push(Blocker::verdict(
                "ws/restore-parent-moved",
                format!(
                    "{} now leads to {} (a directory on the way was replaced, by a symbolic \
                     link or otherwise), so it is not the place the workspace was reclaimed \
                     from. Nothing was written. If that is where it belongs, say so: \
                     `{to_command}` (then --yes)",
                    recorded_target.display(),
                    target.display(),
                ),
            ));
        } else if let Some(want) = info.and_then(|i| i.parent_identity.as_deref()) {
            // The same real path, but maybe another directory: tooling that
            // empties and recreates `.worktrees/`, say (review N4). One that is
            // yours alone (and passes the parent rule below) is accepted, with
            // a note; any other refuses, with the exact command.
            let parent = target.parent().unwrap_or(Path::new("/"));
            let now = dir_identity(parent);
            let same = now.as_deref().is_some_and(|now| same_identity(want, now));
            if !same {
                if owned_by_me(parent) {
                    notes.push(format!(
                        "{} is not the directory the workspace was reclaimed from (it was \
                         made again since, at the same path); it is yours, so the workspace \
                         goes back into it",
                        parent.display()
                    ));
                } else {
                    blockers.push(Blocker::verdict(
                        "ws/restore-parent-moved",
                        format!(
                            "{} is not the directory the workspace was reclaimed from (it was \
                             replaced since) and it is not yours. Nothing was written. If that \
                             is where it belongs, say so: `{to_command}` (then --yes)",
                            parent.display()
                        ),
                    ));
                }
            }
        }
    }
    let leftovers: Vec<String> = resume
        .iter()
        .chain(record.restore.iter())
        .flat_map(|op| op.staging.iter())
        .filter(|path| std::fs::symlink_metadata(path).is_ok())
        .cloned()
        .collect::<std::collections::BTreeSet<String>>()
        .into_iter()
        .collect();

    let name = match (&options.name, &resume) {
        (Some(name), _) => {
            crate::registry::validate_name(name)?;
            name.clone()
        }
        (None, Some(op)) => op.name.clone(),
        (None, None) => record.name.clone(),
    };

    // ---- the source ---------------------------------------------------
    let head = record.rescue_head.clone().ok_or_else(|| {
        fail(
            "ws/restore-no-rescue",
            format!(
                "{} has no rescue head recorded; there is nothing to restore from",
                record.name
            ),
            &record,
        )
    })?;
    let checkpoints: Vec<String> = match (&resume, info) {
        (Some(op), _) if !op.checkpoints.is_empty() => op.checkpoints.clone(),
        (Some(op), _) => vec![op.checkpoint.clone()],
        (None, Some(info)) => info.rescue_parts(),
        (None, None) => Vec::new(),
    };
    let Some(checkpoint) = checkpoints.last().cloned() else {
        return Err(fail(
            "ws/restore-no-rescue",
            format!(
                "the reclaim of {} recorded no rescue checkpoint; there is nothing to restore \
                 from",
                record.name
            ),
            &record,
        ));
    };
    let by_hand = |what: &str| {
        format!(
            "{what}. Nothing was written. Look at every checkpoint of the head with `ckpt log \
             {head}`, and restore each by hand into an empty directory with `ckpt \
             restore-files <checkpoint> --root <empty dir> --accept-different-root --dry-run` \
             (then --yes)"
        )
    };
    // A record from before the parts were recorded: its note was the only
    // account of a split, and a later note could replace it (review F1).
    let legacy = info.is_some_and(|i| i.rescue_checkpoints.is_empty()) && resume.is_none();
    if let Some(note) = info
        .and_then(|i| i.note.as_deref())
        .filter(|n| legacy && n.contains(crate::reclaim::SPLIT_RESCUE_NOTE))
    {
        blockers.push(Blocker::verdict(
            "ws/restore-split-rescue",
            by_hand(&format!(
                "the rescue of {} is split over two checkpoints ({note}) and its record \
                 predates the list of them, so restoring one would present half the tree as \
                 the whole",
                record.name
            )),
        ));
    }
    let reader = StoreReader::new(&store);
    match reader.resolve(Some(head.as_str())) {
        Ok(tip) if tip.id != checkpoint => notes.push(format!(
            "head {head} has moved on to {} since the reclaim; the reclaim's verified rescue \
             {} is restored",
            short(&tip.id),
            short(&checkpoint)
        )),
        Ok(_) => {}
        Err(err) => {
            return Err(fail(
                "ws/restore-no-rescue",
                format!(
                    "the rescue head {head} of {} cannot be read ({}); nothing to restore from",
                    record.name,
                    err.code_string()
                ),
                &record,
            ))
        }
    }

    let (mut objects_verified, mut bytes_verified) = (0, 0);
    if !placed {
        // Everything the rescue names is read back and re-hashed BEFORE
        // anything is written, by the reclaim's own verification.
        let mut done = HashSet::new();
        for part in &checkpoints {
            let proven = crate::reclaim::verify_objects(&store, part, &mut done)?;
            objects_verified += proven.objects;
            bytes_verified += proven.bytes;
        }
    }
    let manifest = match source_manifest(&reader, &checkpoints) {
        Ok(manifest) => manifest,
        Err(why) => {
            blockers.push(Blocker::verdict(
                "ws/restore-split-conflict",
                by_hand(&format!(
                    "the rescue's checkpoints cannot be combined into one tree: {why}"
                )),
            ));
            saved::load_manifest(&reader, &checkpoint).map_err(|why| {
                fail(
                    "ws/rescue-unverified",
                    format!("the rescue's manifest could not be read: {why}"),
                    &record,
                )
            })?
        }
    };
    let (files, bytes) = totals_of(&manifest);
    if checkpoints.len() > 1 {
        notes.push(format!(
            "the rescue is split over {} checkpoints ({}): files changed while its delete was \
             under way, so a later checkpoint saved what was left then. They are restored as \
             one tree, the later checkpoint winning where both hold a path. A file a writer \
             deleted (or renamed) between them comes back too (the old name beside the new): \
             look before you build on it",
            checkpoints.len(),
            checkpoints
                .iter()
                .map(|c| short(c))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // The record's tip is the checkpoint its delete was verified against: it
    // must be the last part, or the parts are not the rescue (review N1).
    if let Some(info) = info.filter(|i| resume.is_none() && !i.rescue_checkpoints.is_empty()) {
        if info.rescue_checkpoint.as_deref() != info.rescue_checkpoints.last().map(String::as_str) {
            blockers.push(Blocker::verdict(
                "ws/restore-rescue-mismatch",
                by_hand(&format!(
                    "the reclaim's rescue tip {} is not the last of its recorded parts ({}), so \
                     which checkpoints make the tree cannot be told",
                    info.rescue_checkpoint.as_deref().map_or("(none)", short),
                    info.rescue_checkpoints
                        .iter()
                        .map(|c| short(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            ));
        }
    }
    // The first part is the tree the reclaim verified whole: its counts are
    // the ones the reclaim recorded. Anything else is not that rescue. A
    // record from before the parts were listed kept its intent-time counts
    // even when the tip legitimately moved before anything was deleted
    // (review N3): there, only FEWER files than recorded refuses (the half
    // of a split looks like that); more, or other bytes, is a caution.
    if let (Some(info), Some(first)) = (info.filter(|_| resume.is_none()), checkpoints.first()) {
        let held = crate::reclaim::manifest_totals(&store, first);
        let recorded = (info.saved_files, info.saved_bytes);
        let legacy_ok = legacy && held.is_some_and(|(files, _)| files >= recorded.0);
        if held != Some(recorded) {
            let what = format!(
                "checkpoint {} holds {}, but the reclaim recorded saving {} file(s), {} byte(s)",
                short(first),
                held.map_or("nothing readable".to_string(), |(f, b)| format!(
                    "{f} file(s), {b} byte(s)"
                )),
                recorded.0,
                recorded.1
            );
            if legacy_ok {
                notes.push(format!(
                    "{what}; the record predates the list of rescue parts, and a tree that \
                     changed between its rescue and its move explains that. Look at the plan \
                     before --yes (`ckpt log {head}` lists the head's checkpoints)"
                ));
            } else {
                blockers.push(Blocker::verdict(
                    "ws/restore-rescue-mismatch",
                    by_hand(&format!(
                        "{what}, so it cannot be shown to be the whole rescue"
                    )),
                ));
            }
        }
    }

    // ---- where it goes ------------------------------------------------
    let mut state = TargetState::Placed;
    if !placed {
        match target.parent() {
            Some(parent) => blockers.extend(parent_blocker(parent)),
            None => blockers.push(Blocker::verdict(
                "ws/restore-no-parent",
                format!("{} has no parent directory", target.display()),
            )),
        }
        match target_state(&target, &record.workspace_id) {
            Ok(found) => state = found,
            Err(blocker) => {
                state = TargetState::Absent;
                blockers.push(blocker);
            }
        }
        if target.to_str().is_none() {
            blockers.push(Blocker::verdict(
                "ws/path-not-utf8",
                "the registry stores paths as UTF-8 text; this target is not",
            ));
        }
        if target
            .components()
            .any(|c| c.as_os_str() == crate::reclaim::TRASH_DIR)
        {
            blockers.push(Blocker::verdict(
                "ws/restore-inside-trash",
                format!(
                    "{} is inside a reclaim's trash area; a tree there is moved back or \
                     deleted with it. Restore it somewhere else with --to",
                    target.display()
                ),
            ));
        }
    }
    let fold = target
        .parent()
        .is_some_and(|p| checkpoint_fs::name_semantics_at(p).folds_boundaries());
    let store_real = real_path(&store);
    if within(&store_real, &target, fold) || within(&target, &store_real, fold) {
        blockers.push(Blocker::verdict(
            "ws/restore-inside-store",
            format!(
                "{} and the store {} overlap; a workspace never lives in its store or holds it",
                target.display(),
                store_real.display()
            ),
        ));
    }
    let listing = registry.list()?;
    for other in listing
        .records
        .iter()
        .filter(|r| r.workspace_id != record.workspace_id && !crate::registry::is_history(&r.state))
    {
        for (claimed, what) in claims_of(other) {
            let (code, how) = if same_path(&claimed, &target, fold) {
                ("ws/restore-path-claimed", "is")
            } else if within(&target, &claimed, fold) {
                // The one nesting allowed: back inside the workspace it lay in
                // when it was reclaimed, at its own recorded path (review F6).
                let original = asked.is_none()
                    && resume.is_none()
                    && target == Path::new(&record.path)
                    && what == "the path"
                    && info.and_then(|i| i.inside_workspace.as_deref())
                        == Some(other.workspace_id.as_str());
                if original {
                    notes.push(format!(
                        "it goes back inside workspace {} ({}), where it was when it was \
                         reclaimed; that workspace's reclaim refuses while it is there",
                        other.name, other.workspace_id
                    ));
                    continue;
                }
                ("ws/restore-inside-workspace", "lies inside")
            } else if within(&claimed, &target, fold) {
                ("ws/restore-contains-workspace", "would hold")
            } else {
                continue;
            };
            blockers.push(Blocker::verdict(
                code,
                format!(
                    "{} {how} {what} of the {} workspace {} ({}): a workspace inside another \
                     is saved by the outer one and blocks its reclaim, and a tree in a trash \
                     area goes wherever that tree goes. Restore it somewhere else with --to",
                    target.display(),
                    other.state,
                    other.name,
                    other.workspace_id
                ),
            ));
        }
        if other.name == name {
            blockers.push(Blocker::verdict(
                "ws/restore-name-taken",
                format!(
                    "another workspace ({}, {}) is now named `{name}`; restore under another \
                     name with --name",
                    other.workspace_id, other.state
                ),
            ));
        }
    }

    // ---- a session ----------------------------------------------------
    if let Some(session) = &record.session {
        use crate::session::{session_state, ScopeState};
        match session_state(session) {
            ScopeState::Running { processes } => blockers.push(Blocker::verdict(
                "ws/session-active",
                format!(
                    "{}'s `ws run` session is still running ({processes} process(es) in {}); \
                     a restore under a running agent would hand it a tree mid-write. Stop it, \
                     then restore",
                    record.name, session.unit
                ),
            )),
            ScopeState::CannotTell(why) => blockers.push(Blocker::cannot_tell(
                "ws/cannot-tell",
                format!(
                    "whether {}'s `ws run` session ({}) ended cannot be told: {why}",
                    record.name, session.unit
                ),
            )),
            ScopeState::Ended => notes.push(format!(
                "its `ws run` session ({}) has ended; the restored workspace has none",
                session.unit
            )),
        }
    }

    let recorded_git = record.reclaim.as_ref().and_then(|i| i.git.as_ref());
    let attaching = resume
        .as_ref()
        .is_some_and(|op| placed && op.phase == RESTORE_ATTACHING);
    let git = match attaching.then(|| git::resume_plan(recorded_git)).flatten() {
        Some(resumed) => resumed,
        None => git::plan(
            recorded_git,
            record.reclaim.as_ref().and_then(|i| i.vcs_cleanup.as_ref()),
            &target,
        ),
    };
    let op = match &resume {
        Some(op) => op.op.clone(),
        None => new_hex(8)?,
    };
    Ok(RestorePlan {
        record,
        resume,
        op,
        target,
        name,
        head,
        checkpoint,
        checkpoints,
        files,
        bytes,
        objects_verified,
        bytes_verified,
        target_state: state,
        git,
        leftovers,
        notes,
        blockers,
    })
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
        },
        registry,
        plan,
        parent: None,
        staging: None,
    };
    run.claim(placed)?;
    crash_point("ws-restore:intent-recorded-nothing-staged");
    pause_point("ws-restore:intent-recorded-before-staging");
    if !placed {
        if let Err(err) = run.stage_and_place() {
            return Err(run.abandon(err));
        }
    }
    run.finish()
}

impl Run<'_> {
    fn id(&self) -> &str {
        &self.plan.record.workspace_id
    }

    fn target_name(&self) -> Result<String, CheckpointError> {
        self.plan
            .target
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .ok_or_else(|| git::no_parent(&self.plan.target))
    }

    fn parent_path(&self) -> Result<PathBuf, CheckpointError> {
        self.plan
            .target
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| git::no_parent(&self.plan.target))
    }

    /// Step 1, under the store lock: the record is still what the plan saw;
    /// nothing else claims the target or the name; the head's rescue stamp
    /// comes off; the record says `restoring`.
    fn claim(&mut self, placed: bool) -> Result<(), CheckpointError> {
        let id = self.id().to_string();
        let resume = self.plan.resume.clone();
        let target = self.op.target.clone();
        let name = self.op.name.clone();
        let head = self.plan.head.clone();
        let mut op = self.op.clone();
        let store = self.store.clone();
        let nonce = match &resume {
            Some(earlier) => earlier.marker_nonce.clone(),
            None => new_hex(16)?,
        };
        let recorded = self.registry.with_store_lock("ws-restore", || {
            let listing = self.registry.list()?;
            let mut record = listing
                .records
                .iter()
                .find(|r| r.workspace_id == id)
                .cloned()
                .ok_or_else(|| {
                    refusal(
                        "ws/no-such-workspace",
                        format!("workspace {id} is no longer registered"),
                        JsonObject::new(),
                    )
                })?;
            let same = match &resume {
                None => crate::registry::is_history(&record.state),
                Some(earlier) => {
                    record.state == STATE_RESTORING
                        && record.restore.as_ref().is_some_and(|r| r.op == earlier.op)
                }
            };
            if !same || record.marker_nonce != self.plan.record.marker_nonce {
                return Err(refusal(
                    "ws/busy",
                    format!(
                        "{} changed after the restore looked at it (it is {} now); nothing was \
                         written. Run the restore again",
                        record.name, record.state
                    ),
                    JsonObject::new(),
                ));
            }
            for other in listing
                .records
                .iter()
                .filter(|r| r.workspace_id != id && !crate::registry::is_history(&r.state))
            {
                let theirs = other
                    .restore
                    .as_ref()
                    .filter(|o| o.in_progress())
                    .map(|o| o.target.as_str());
                if other.path == target || theirs == Some(target.as_str()) || other.name == name {
                    return Err(refusal(
                        "ws/busy",
                        format!(
                            "workspace {} ({}) claimed {} or the name `{name}` after the \
                             restore looked; nothing was written",
                            other.name, other.workspace_id, target
                        ),
                        JsonObject::new(),
                    ));
                }
            }
            if let Some(earlier) = &resume {
                op.staging = earlier.staging.clone();
                op.started_at = earlier.started_at.clone();
                op.tree_identity = earlier.tree_identity.clone();
                op.git_temp = earlier.git_temp.clone();
                op.phase = if placed {
                    earlier.phase.clone()
                } else {
                    RESTORE_INTENT.to_string()
                };
            } else if let Some(abandoned) = record
                .restore
                .as_ref()
                .filter(|r| r.phase == RESTORE_ABANDONED)
            {
                // Leftovers an abandoned attempt could not remove stay named.
                op.staging = abandoned
                    .staging
                    .iter()
                    .filter(|p| std::fs::symlink_metadata(p).is_ok())
                    .cloned()
                    .collect();
            }
            op.marker_nonce = nonce.clone();
            record.state = STATE_RESTORING.to_string();
            record.restore = Some(op.clone());
            record.last_seen_at = now_iso();
            self.registry.write_locked(&record)?;
            // The rescue is this restore's only source: unstamped, GC
            // retention never closes it (a workspace head without the stamp
            // is a live save line). AFTER the record: a crash between the two
            // leaves a `restoring` record (which `ws list` shows, and whose
            // next run unstamps), never a reclaimed one whose rescue silently
            // stopped ageing (review F10). Stamped again if abandoned.
            let publisher = Publisher::open(&store)?;
            HeadStore::new(&publisher).unstamp_workspace_rescue(&head, &id)?;
            Ok(record)
        })?;
        let fallback = self.op.clone();
        self.op = recorded.restore.clone().unwrap_or(fallback);
        self.plan.record = recorded;
        Ok(())
    }

    /// Write `self.op` to the record, under the store lock, if the record is
    /// still this operation's.
    fn record_op(&mut self) -> Result<(), CheckpointError> {
        let op = self.op.clone();
        let (record, ()) =
            self.registry
                .update("ws-restore", &self.plan.record.workspace_id, |r| {
                    match r.restore.as_ref() {
                        Some(current) if r.state == STATE_RESTORING && current.op == op.op => {
                            r.restore = Some(op.clone());
                            Ok(())
                        }
                        _ => Err(refusal(
                            "ws/busy",
                            "the restore record changed under this run",
                            JsonObject::new(),
                        )),
                    }
                })?;
        self.plan.record = record;
        Ok(())
    }

    /// Steps 2 to 5.
    fn stage_and_place(&mut self) -> Result<(), CheckpointError> {
        let parent_path = self.parent_path()?;
        let target_name = self.target_name()?;
        let parent = PlatformRootedDir::open(&parent_path)?;
        let sname = format!("{STAGING_PREFIX}{}-{}", self.id(), new_hex(4)?);
        let spath = parent_path.join(&sname);
        // Named in the record BEFORE it exists: a crash after the mkdir
        // leaves a container the record still names.
        self.op.staging.push(spath.to_string_lossy().into_owned());
        self.record_op()?;
        let container = parent.create_child_root_exclusive(&sname).map_err(|err| {
            refusal(
                "ws/restore-staging-unavailable",
                format!("cannot create {}: {}", spath.display(), err.message),
                JsonObject::new(),
            )
        })?;
        parent.chmod_dir(&sname, 0o700)?;
        if container.identity().device != parent.identity().device {
            return Err(refusal(
                "ws/restore-staging-unavailable",
                format!(
                    "{} is on another volume than {}, so a tree built there could not be \
                     renamed into place atomically",
                    spath.display(),
                    parent_path.display()
                ),
                JsonObject::new(),
            ));
        }
        self.staging = Some(Staging {
            name: sname.clone(),
            path: spath.clone(),
            container: container.try_clone()?,
        });
        self.parent = Some(parent.try_clone()?);
        // `tree` is made here, exclusively, so it is this run's own directory
        // and not one somebody made in the moment before the chmod.
        let mut fresh = container.create_fresh_tree("tree")?;

        // 2. Materialize: the fresh-tree writer `ckpt materialize` uses
        // (each directory made once, entries written a directory at a time
        // through one reopened and identity-checked handle, each file created
        // at its final name, every blob verified as it is read), under the
        // name rules of the staging tree's own filesystem.
        let reader = StoreReader::new(&self.store);
        let manifest = source_manifest(&reader, &self.plan.checkpoints).map_err(|why| {
            refusal(
                "ws/rescue-unverified",
                format!("the rescue's manifest could not be read: {why}"),
                JsonObject::new(),
            )
        })?;
        let rplan = fresh_plan(&manifest, fresh.name_semantics())?;
        let written = write_fresh_tree(
            &mut fresh,
            &rplan,
            &reader.blobs,
            &FreshOptions::default(),
            !checkpoint_fs::FILESYSTEM_SYNC_AVAILABLE,
        );
        if let Err(error) = written {
            let code = if error.code.starts_with("cas/") {
                "ws/rescue-unverified"
            } else {
                "ws/restore-write-failed"
            };
            let path = error
                .detail
                .get("path")
                .and_then(JsonValue::as_str)
                .unwrap_or("a file")
                .to_string();
            return Err(refusal(
                code,
                format!(
                    "writing {path} into the staging tree failed: {}",
                    error.message
                ),
                JsonObject::from([("code", JsonValue::from(error.code))]),
            ));
        }
        crash_point("ws-restore:files-written-unverified");

        // 3. Verify exactly, look for mounts, make it durable. The tree's
        // root handle is the one opened when it was created, before anything
        // was written into it, so the barrier below reports a writeback error
        // any of those writes met (H132).
        let tree = fresh.finish();
        verify_tree(
            &self.store,
            &spath.join("tree"),
            &tree,
            &manifest,
            &self.plan.checkpoint,
        )?;
        refuse_mounts(&spath)?;
        match tree.sync_filesystem() {
            Ok(_) => {}
            Err(err) => {
                return Err(refusal(
                    "ws/restore-not-durable",
                    format!(
                        "the restored files could not be made durable ({}); nothing was placed",
                        err.message
                    ),
                    JsonObject::new(),
                ))
            }
        }

        // 4. Marker and identity.
        let marker = self
            .registry
            .marker_bytes(self.id(), &self.op.marker_nonce)?;
        tree.durable_write(MARKER_FILE, &marker, PublishOptions::DURABLE)?;
        let identity = identity_of(&container, "tree").ok_or_else(|| {
            refusal(
                "ws/restore-staging-unavailable",
                "the staged tree's identity cannot be read",
                JsonObject::new(),
            )
        })?;
        self.op.tree_identity = Some(identity.clone());
        self.op.phase = RESTORE_STAGED.to_string();
        self.record_op()?;
        crash_point("ws-restore:staged-recorded-unplaced");
        pause_point("ws-restore:staged-before-rename");

        // 5. Place.
        refuse_mounts(&spath)?;
        if identity_of(&container, "tree").as_deref() != Some(identity.as_str()) {
            return Err(refusal(
                "ws/restore-staging-tampered",
                format!(
                    "the staged tree in {} is not the one that was verified; nothing was placed",
                    spath.display()
                ),
                JsonObject::new(),
            ));
        }
        // The parent path still leads, with no link on the way, to the
        // directory held since the start: the record will name this path.
        let still = std::fs::canonicalize(&parent_path).ok().as_deref() == Some(&parent_path)
            && PlatformRootedDir::open(&parent_path)
                .map(|p| p.identity() == parent.identity())
                .unwrap_or(false);
        if !still {
            return Err(refusal(
                "ws/restore-parent-moved",
                format!(
                    "{} is no longer the directory the restore began in; nothing was placed",
                    parent_path.display()
                ),
                JsonObject::new(),
            ));
        }
        let appeared = |what: &str| {
            refusal(
                "ws/restore-target-appeared",
                format!(
                    "{} {what} while the restore was being prepared. Nothing at it was \
                     touched or replaced; the restored tree was not placed",
                    self.plan.target.display()
                ),
                JsonObject::new(),
            )
        };
        match target_state(&self.plan.target, &self.plan.record.workspace_id) {
            Ok(TargetState::Absent) => {}
            Ok(TargetState::EmptyDir) => parent
                .remove_empty_dir(&target_name)
                .map_err(|_| appeared("now holds something"))?,
            Ok(TargetState::Placed) | Err(_) => return Err(appeared("appeared")),
        }
        if let Err(err) = container.rename_noreplace_into("tree", &parent, &target_name) {
            return Err(match std::fs::symlink_metadata(&self.plan.target) {
                Ok(_) => appeared("appeared"),
                Err(_) => refusal(
                    "ws/restore-place-failed",
                    format!(
                        "could not rename the restored tree to {}: {}",
                        self.plan.target.display(),
                        err.message
                    ),
                    JsonObject::new(),
                ),
            });
        }
        // Placed: from here nothing is abandoned.
        self.staging = None;
        let _ = parent.sync_directory("");
        crash_point("ws-restore:placed-record-unfinished");
        // The container is empty now; `rmdir` removes nothing else.
        let _ = parent.remove_empty_dir(&sname);
        self.op.phase = RESTORE_PLACED.to_string();
        let _ = self.record_op();
        Ok(())
    }

    /// Steps 6 and 7: git, then the ready record.
    fn finish(mut self) -> Result<RestoreReport, CheckpointError> {
        let target_name = self.target_name()?;
        let parent = match self.parent.take() {
            Some(parent) => parent,
            None => PlatformRootedDir::open(&self.parent_path()?)?,
        };
        if identity_of(&parent, &target_name) != self.op.tree_identity {
            return Err(refusal(
                "ws/restore-place-failed",
                format!(
                    "{} is not the tree this restore placed (its identity changed); nothing \
                     more was done. The record stays `restoring`; look at the directory, then \
                     run `ckpt ws restore {} --yes` again",
                    self.plan.target.display(),
                    self.plan.record.name
                ),
                JsonObject::new(),
            ));
        }
        let git_plan = self.plan.git.clone();
        let git = match &git_plan {
            // An earlier run put git back and stopped before the record:
            // nothing is run again (the owner may have staged work since,
            // review F3).
            GitPlan::Attach(_) if self.op.git.as_deref() == Some("attached") => GitOutcome {
                kind: "attached",
                detail: "registered with the repository again by an earlier run".to_string(),
                commands: Vec::new(),
            },
            GitPlan::Attach(attach) => {
                let scratch = git::Scratch {
                    name: format!("{STAGING_PREFIX}{}-{}-git", self.id(), self.op.op),
                    tree: target_name.clone(),
                };
                let temp = self
                    .parent_path()?
                    .join(&scratch.name)
                    .to_string_lossy()
                    .into_owned();
                if self.op.git_temp.as_deref() != Some(temp.as_str())
                    || self.op.phase != RESTORE_ATTACHING
                {
                    self.op.git_temp = Some(temp);
                    self.op.phase = RESTORE_ATTACHING.to_string();
                    self.record_op()?;
                }
                let outcome = git::attach(attach, &parent, &self.plan.target, &scratch);
                if outcome.kind == "attached" {
                    self.op.git = Some("attached".to_string());
                    let _ = self.record_op();
                }
                outcome
            }
            other => GitOutcome::from_plan(other),
        };
        crash_point("ws-restore:git-attached-record-unfinished");

        let id = self.id().to_string();
        let op = self.op.clone();
        let head = self.plan.head.clone();
        let store = self.store.clone();
        let git_kind = git.kind.to_string();
        let now = now_iso();
        let record = self.registry.with_store_lock("ws-restore", || {
            let mut record = self
                .registry
                .list()?
                .records
                .into_iter()
                .find(|r| r.workspace_id == id)
                .ok_or_else(|| {
                    refusal(
                        "ws/no-such-workspace",
                        format!("workspace {id} is no longer registered"),
                        JsonObject::new(),
                    )
                })?;
            if record.state != STATE_RESTORING
                || record.restore.as_ref().is_none_or(|r| r.op != op.op)
            {
                return Err(refusal(
                    "ws/busy",
                    "the restore record changed under this run",
                    JsonObject::new(),
                ));
            }
            let publisher = Publisher::open(&store)?;
            HeadStore::new(&publisher).unstamp_workspace_rescue(&head, &id)?;
            let mut done = op.clone();
            // The reclaim it undid stays on the record: its rescue parts
            // are the only pointer to the earlier checkpoints (review F1).
            done.from_reclaim = record.reclaim.clone().or(op.from_reclaim.clone());
            done.phase = RESTORE_DONE.to_string();
            done.restored_at = Some(now.clone());
            done.git = Some(git_kind.clone());
            done.git_temp = None;
            record.state = STATE_READY.to_string();
            record.path = op.target.clone();
            record.name = op.name.clone();
            record.marker_nonce = op.marker_nonce.clone();
            record.released_at = None;
            record.session = None;
            record.reclaim = None;
            record.last_seen_at = now.clone();
            record.restore = Some(done);
            self.registry.write_locked(&record)?;
            Ok(record)
        })?;
        // A container an interrupted attempt left EMPTY (it crashed after
        // its rename) goes: `rmdir` cannot remove content. Anything else is
        // named and left.
        for path in &op.staging {
            let _ = std::fs::remove_dir(path);
        }
        let leftovers: Vec<String> = op
            .staging
            .iter()
            .filter(|p| std::fs::symlink_metadata(p).is_ok())
            .cloned()
            .collect();
        let mut notes = self.plan.notes.clone();
        if !leftovers.is_empty() {
            notes.push(format!(
                "staging left by an earlier attempt is still there: {}; nothing removes it for \
                 you: look, then `{}`",
                leftovers.join(", "),
                leftover_command(&leftovers[0])
            ));
        }
        Ok(RestoreReport {
            record,
            resumed: self.plan.resume.is_some(),
            target: self.plan.target.clone(),
            checkpoint: self.plan.checkpoint.clone(),
            files: self.plan.files,
            bytes: self.plan.bytes,
            git,
            leftovers,
            notes,
        })
    }

    /// A failure before anything was placed: remove this run's own staging
    /// through the handle it holds (never across a mount), put the record
    /// back to `reclaimed` and the rescue stamp back on. Returns `err`, with
    /// what could not be undone added.
    fn abandon(&mut self, err: CheckpointError) -> CheckpointError {
        let mut left: Vec<String> = Vec::new();
        if let (Some(staging), Some(parent)) = (self.staging.take(), self.parent.as_ref()) {
            let removed = crate::reclaim::delete::remove_contents(&staging.container, &mut |_| {})
                .and_then(|_| {
                    drop(staging.container);
                    parent.remove_empty_dir(&staging.name)
                });
            if removed.is_err() {
                left.push(staging.path.to_string_lossy().into_owned());
            }
        }
        let rolled = let_go(self.registry, self.id(), Some(&self.op.op), &err.message);
        let mut message = err.message.clone();
        if !left.is_empty() {
            message.push_str(&format!(
                ". The staging directory {} could not be removed: look, then `{}`",
                left.join(", "),
                leftover_command(&left[0])
            ));
        }
        if rolled.is_err() {
            message.push_str(
                ". The record could not be put back to `reclaimed`; `ckpt ws restore --yes` \
                 retries the restore",
            );
        }
        CheckpointError { message, ..err }
    }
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
    if let Some(op) = record.restore.as_ref().filter(|op| op.in_progress()) {
        if is_placed(Path::new(&op.target), &record.workspace_id, op) {
            return Err(fail(
                "ws/restore-placed",
                format!(
                    "the restored tree of {} already stands at {}; finish the restore with \
                     `ckpt ws restore {} --yes` instead",
                    record.name, op.target, record.name
                ),
                record,
            ));
        }
    }
    let_go(
        registry,
        &record.workspace_id,
        None,
        "abandoned with `ws restore --abandon`",
    )?;
    registry.resolve(&record.workspace_id)
}

/// The staged tree is the checkpoint exactly: walked with nothing ignored,
/// every file re-hashed and its mode compared, every link's target compared,
/// nothing missing, nothing extra, nothing unreadable, no protected metadata
/// (a `.git`, a marker, a store) and no mount inside.
fn verify_tree(
    store: &Path,
    tree_path: &Path,
    tree: &PlatformRootedDir,
    manifest: &checkpoint_reconcile::TreeManifest,
    checkpoint: &str,
) -> Result<(), CheckpointError> {
    let bad = |why: String| {
        refusal(
            "ws/restore-verify-failed",
            format!(
                "the staged tree does not match checkpoint {}: {why}. Nothing was placed",
                short(checkpoint)
            ),
            JsonObject::new(),
        )
    };
    let root = lexical_resolve(tree_path);
    let policy = Policy {
        ignore: IgnoreSet::explicit(None, Vec::new()),
        boundary: Boundary::new(&root).with_store_root(lexical_resolve(store)),
    };
    let walked = observe_files(tree, &policy)?;
    if let Some(first) = walked.cannot_tell.first() {
        return Err(bad(format!(
            "{} path(s) could not be read, first {} ({})",
            walked.cannot_tell.len(),
            first.path,
            first.code
        )));
    }
    if let Some(first) = walked.protected.first().or(walked.mounts.first()) {
        return Err(bad(format!("it holds {first}, which no rescue holds")));
    }
    let mut hasher = |paths: &[String]| -> Vec<saved::HashOutcome> {
        checkpoint_capture::stat_cache::hash_files_cached_stamped(
            &root,
            tree,
            paths,
            None,
            ByteBudget::FILES_CONTENT,
            "ws-restore",
            None,
        )
        .into_iter()
        .map(|outcome| outcome.map_err(|err| err.code.to_string()))
        .collect()
    };
    let comparison = saved::compare(&walked.entries, manifest, &policy, &mut hasher);
    if let Some(first) = comparison.unreadable.first() {
        return Err(bad(format!(
            "{} file(s) could not be read back, first {} ({})",
            comparison.unreadable.len(),
            first.path,
            first.code
        )));
    }
    if !comparison.changes.is_empty() {
        let shown: Vec<&str> = comparison
            .changes
            .iter()
            .take(3)
            .map(|(path, _)| path.as_str())
            .collect();
        return Err(bad(format!(
            "{} path(s) differ: {}",
            comparison.changes.len(),
            shown.join(", ")
        )));
    }
    Ok(())
}

/// A mount point inside the staging container is somebody else's data: it is
/// never moved into a workspace.
fn refuse_mounts(container: &Path) -> Result<(), CheckpointError> {
    let findings = crate::reclaim::mounts::scan_tree(container);
    let blockers = findings.blockers(false);
    let Some(first) = blockers.first() else {
        return Ok(());
    };
    Err(refusal(
        if first.cannot_tell {
            first.code
        } else {
            "ws/restore-nested-mount"
        },
        format!(
            "{} The restore stopped before anything was placed",
            first.message
        ),
        JsonObject::new(),
    ))
}

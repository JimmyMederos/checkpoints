//! `ws verify`: check that a tree `ws new` wrote without a sync holds git's
//! bytes, and make it durable (HAZARDS H168 (c)).
//!
//! `ws new` does not sync a new tree by default. A power loss soon after can
//! leave a file of it empty or torn while its name and the stat data the
//! index holds survive, and then git calls the file unmodified: its stat
//! check never reads the bytes. git has no command that compares a worktree
//! with its index by content, so this one does, for exactly the files git
//! calls unmodified:
//!
//! 1. `git ls-files -s` names every tracked regular file and its blob;
//!    `git diff-files` names the ones git already sees as changed (those are
//!    edits, or tears git sees anyway: `git status` shows them).
//! 2. Every other one is hashed as git would store it (`git hash-object
//!    --stdin-paths`, the repository's filters applied) and compared with
//!    its blob. A mismatch that `git diff-files` still does not see is a
//!    torn file. Nothing is changed then: the files are named, with how to
//!    restore each from the index.
//! 3. Otherwise each checked file's bytes are made durable (`fdatasync`;
//!    `FlushFileBuffers` on Windows) and, where the platform can, each
//!    directory holding one, so no later power loss can tear what was just
//!    checked; then the record keeps `create.tree_verified_at` and the
//!    workspace is no longer flagged ([`crate::registry::Record::torn_risk`]).
//!
//! Before a restart the bytes read come from the page cache and are the
//! ones `ws new` wrote; the sync in step 3 is what makes them safe. After a
//! restart they come from the disk, and step 2 is what finds a tear.

use std::collections::BTreeSet;
use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::PlatformRootedDir;

use crate::git;
use crate::registry::{liveness, now_iso, MarkerState, PathState, Record, Registry, STATE_READY};

/// What `ws verify` found and did.
#[derive(Debug)]
pub struct VerifyOutcome {
    /// The record after the run: `create.tree_verified_at` set when
    /// [`VerifyOutcome::verified`].
    pub record: Record,
    /// Nothing needed checking: the tree was synced when it was made, was
    /// verified before, or was not made by `ws new`.
    pub nothing_to_do: bool,
    /// Every file git calls unmodified holds git's bytes and is durable.
    pub verified: bool,
    /// Files hashed and compared with their blob.
    pub checked: u64,
    /// Tracked files git already sees as changed: left to `git status`.
    pub modified: u64,
    /// Files whose bytes were made durable.
    pub synced: u64,
    /// Files git calls unmodified that do not hold git's bytes.
    pub torn: Vec<String>,
}

fn fail(code: &'static str, message: String, record: &Record) -> CheckpointError {
    refusal(
        code,
        message,
        JsonObject::from([
            (
                "workspace_id",
                JsonValue::from(record.workspace_id.as_str()),
            ),
            ("path", JsonValue::from(record.path.as_str())),
        ]),
    )
}

fn git_failed(record: &Record, what: &str, err: &git::GitError) -> CheckpointError {
    fail(
        "ws/verify-git-failed",
        format!(
            "{what} in {} failed ({}); nothing was changed",
            record.path,
            err.reason()
        ),
        record,
    )
}

/// Check the tree of `record` (see the module docs).
pub fn verify_tree(registry: &Registry, record: &Record) -> Result<VerifyOutcome, CheckpointError> {
    if record.state != STATE_READY {
        return Err(fail(
            "ws/not-ready",
            format!(
                "workspace {} is {}, not ready: only a ready workspace's tree can be verified",
                record.name, record.state
            ),
            record,
        ));
    }
    let needs = record.create.as_ref().is_some_and(|create| {
        create.tree_synced == Some(false) && create.tree_verified_at.is_none()
    });
    let mut outcome = VerifyOutcome {
        record: record.clone(),
        nothing_to_do: !needs,
        verified: false,
        checked: 0,
        modified: 0,
        synced: 0,
        torn: Vec::new(),
    };
    if !needs {
        return Ok(outcome);
    }
    let live = liveness(record);
    if live.path != PathState::Ok || live.marker != MarkerState::Ok {
        return Err(fail(
            "ws/verify-not-here",
            format!(
                "the tree of workspace {} at {} is not there with its marker; nothing was checked",
                record.name, record.path
            ),
            record,
        ));
    }
    let root = Path::new(&record.path);

    let listed = git::run(root, &["ls-files", "-z", "-s"])
        .map_err(|e| git_failed(record, "`git ls-files`", &e))?;
    let changed = changed_paths(root, record)?;
    let tree = PlatformRootedDir::open(root)?;
    let mut candidates: Vec<(String, String)> = Vec::new();
    for entry in listed.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let Some((mode, blob, stage, path)) = parse_stage_entry(entry) else {
            continue;
        };
        // Regular files only, merged: a link is its target text and a
        // gitlink a commit, neither of which a power loss tears unseen.
        if stage != "0" || !(mode == "100644" || mode == "100755") {
            continue;
        }
        if changed.contains(&path) {
            outcome.modified += 1;
            continue;
        }
        // A path git calls unmodified that is not a file here is skipped
        // (sparse checkout, skip-worktree): git's own view of it decides.
        if !matches!(std::fs::symlink_metadata(root.join(&path)), Ok(m) if m.is_file()) {
            continue;
        }
        candidates.push((path, blob));
    }

    let hashes = hash_files(root, record, &candidates)?;
    outcome.checked = candidates.len() as u64;
    let mismatched: Vec<String> = candidates
        .iter()
        .zip(&hashes)
        .filter(|((_, blob), hash)| blob != *hash)
        .map(|((path, _), _)| path.clone())
        .collect();
    if !mismatched.is_empty() {
        // A file edited while it was being hashed changes its stat, and git
        // sees it now: that is an edit, not a tear.
        let changed_now = changed_paths(root, record)?;
        let (edited, torn): (Vec<String>, Vec<String>) = mismatched
            .into_iter()
            .partition(|path| changed_now.contains(path));
        outcome.modified += edited.len() as u64;
        outcome.torn = torn;
        // Torn files, or files edited meanwhile: either way not every file
        // was checked equal to git's, so nothing is synced or recorded.
        return Ok(outcome);
    }

    let paths: Vec<&str> = candidates.iter().map(|(path, _)| path.as_str()).collect();
    outcome.synced = sync_files(&tree, root, record, &paths)?;
    sync_directories(&tree, record, &paths)?;

    let (updated, ()) = registry.update("ws verify", &record.workspace_id, |current| {
        if current.state != STATE_READY || current.marker_nonce != record.marker_nonce {
            return Err(fail(
                "ws/verify-changed",
                format!(
                    "workspace {} changed while its tree was being verified (it is {} now); run \
                     `ckpt ws verify` again",
                    current.name, current.state
                ),
                current,
            ));
        }
        if let Some(create) = current.create.as_mut() {
            create.tree_verified_at = Some(now_iso());
        }
        Ok(())
    })?;
    outcome.record = updated;
    outcome.verified = true;
    Ok(outcome)
}

/// `<mode> <blob> <stage>\t<path>` from `git ls-files -s -z`.
fn parse_stage_entry(entry: &[u8]) -> Option<(String, String, String, String)> {
    let text = std::str::from_utf8(entry).ok()?;
    let (meta, path) = text.split_once('\t')?;
    let mut fields = meta.split(' ');
    let mode = fields.next()?.to_string();
    let blob = fields.next()?.to_string();
    let stage = fields.next()?.to_string();
    Some((mode, blob, stage, path.to_string()))
}

/// The tracked paths whose stat git sees as changed from the index.
fn changed_paths(root: &Path, record: &Record) -> Result<BTreeSet<String>, CheckpointError> {
    let out = git::run(root, &["diff-files", "-z", "--name-only"])
        .map_err(|e| git_failed(record, "`git diff-files`", &e))?;
    Ok(git::parse_nul_paths(&out).into_iter().collect())
}

/// The blob id git would store for each path, in order. `--stdin-paths`
/// takes one path per line, so a path holding a newline is hashed alone.
fn hash_files(
    root: &Path,
    record: &Record,
    files: &[(String, String)],
) -> Result<Vec<String>, CheckpointError> {
    let mut ids: Vec<Option<String>> = vec![None; files.len()];
    let batch: Vec<usize> = (0..files.len())
        .filter(|&i| !files[i].0.contains('\n'))
        .collect();
    if !batch.is_empty() {
        let mut input = Vec::new();
        for &i in &batch {
            input.extend_from_slice(files[i].0.as_bytes());
            input.push(b'\n');
        }
        let out = git::run_raw(
            root,
            &[],
            &[],
            None,
            Some(input),
            &["hash-object", "--stdin-paths"],
        )
        .map_err(|e| git_failed(record, "`git hash-object`", &e))?;
        if out.code != 0 {
            return Err(git_failed(
                record,
                "`git hash-object`",
                &git::GitError::Failed { stderr: out.stderr },
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() != batch.len() {
            return Err(fail(
                "ws/verify-git-failed",
                format!(
                    "`git hash-object` in {} answered {} ids for {} files; nothing was changed",
                    record.path,
                    lines.len(),
                    batch.len()
                ),
                record,
            ));
        }
        for (&i, id) in batch.iter().zip(lines) {
            ids[i] = Some(id.trim().to_string());
        }
    }
    for (i, slot) in ids.iter_mut().enumerate() {
        if slot.is_none() {
            let out = git::run(root, &["hash-object", "--", &files[i].0])
                .map_err(|e| git_failed(record, "`git hash-object`", &e))?;
            *slot = Some(String::from_utf8_lossy(&out).trim().to_string());
        }
    }
    Ok(ids.into_iter().map(Option::unwrap_or_default).collect())
}

fn not_durable(record: &Record, rel: &str, why: String) -> CheckpointError {
    fail(
        "ws/verify-not-durable",
        format!(
            "{rel} in {} could not be made durable ({why}); the workspace stays flagged: run \
             `ckpt ws verify` again",
            record.path
        ),
        record,
    )
}

/// Make the bytes of every file at `paths` durable, a few at a time, with
/// writeback started for all of them first. Never a filesystem-wide sync.
fn sync_files(
    tree: &PlatformRootedDir,
    root: &Path,
    record: &Record,
    paths: &[&str],
) -> Result<u64, CheckpointError> {
    const THREADS: usize = 8;
    // Windows flushes a file only through a handle that may write.
    let open = |rel: &str| -> Result<std::fs::File, CheckpointError> {
        if cfg!(windows) {
            let _ = tree;
            std::fs::OpenOptions::new()
                .write(true)
                .open(root.join(rel))
                .map_err(|e| not_durable(record, rel, e.to_string()))
        } else {
            tree.open_regular_file(rel)
                .map_err(|e| not_durable(record, rel, e.message))?
                .ok_or_else(|| not_durable(record, rel, "it is not there".to_string()))
        }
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
                        .map_err(|e| not_durable(record, rel, e.to_string()))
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

/// fsync every directory holding one of `paths`, and the root, where the
/// platform can (directory fsync is a no-op on Windows).
fn sync_directories(
    tree: &PlatformRootedDir,
    record: &Record,
    paths: &[&str],
) -> Result<(), CheckpointError> {
    let mut dirs: BTreeSet<&str> = BTreeSet::new();
    dirs.insert("");
    for path in paths {
        let mut rest = *path;
        while let Some((parent, _)) = rest.rsplit_once('/') {
            if !dirs.insert(parent) {
                break;
            }
            rest = parent;
        }
    }
    for dir in dirs {
        tree.sync_directory(dir)
            .map_err(|e| not_durable(record, if dir.is_empty() { "." } else { dir }, e.message))?;
    }
    Ok(())
}

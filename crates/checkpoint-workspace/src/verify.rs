//! `ws verify`: check that a tree `ws new` wrote without a sync holds git's
//! bytes, and make it durable (HAZARDS H168 (c)).
//!
//! `ws new` does not sync a new tree by default. A power loss soon after can
//! leave a file of it empty or torn while its name and the stat data the
//! index holds survive, and then git calls the file unmodified: its stat
//! check never reads the bytes. git has no command that compares a worktree
//! with its index by content, so this one does, for exactly the files git
//! calls unmodified and watches:
//!
//! 1. `git ls-files -s -v` names every tracked regular file, its blob and
//!    whether git watches it; `git diff-files` names the ones git already
//!    sees as changed (edits, or tears git sees anyway: `git status` shows
//!    them). Files git was told not to watch (skip-worktree,
//!    assume-unchanged) are left out: a local edit there is expected.
//! 2. Every other one is hashed as git would store it now (`git hash-object`,
//!    the repository's current filters and line-ending rules applied) and
//!    compared with its blob. A mismatch that `git diff-files` still does
//!    not see DIFFERS. That is what a tear looks like, but so does a write
//!    git's stat check missed (same size, mtime put back, with
//!    `core.trustctime` off) or a changed conversion rule, so nothing is
//!    changed and the advice keeps the current bytes.
//! 3. Otherwise each checked file's bytes are made durable (`fdatasync`;
//!    `FlushFileBuffers` on Windows) and, where the platform can, each
//!    directory holding one. Then every checked file's identity (inode,
//!    size, times) and the index's blob for it are compared with what was
//!    hashed: anything that moved means the bytes made durable may not be
//!    the ones checked, and nothing is recorded. Only then does the record
//!    keep `create.tree_verified_at`, which clears the flag
//!    ([`crate::registry::Record::torn_risk`]).
//!
//! Before a restart the bytes read come from the page cache and are the
//! ones `ws new` wrote; the sync in step 3 is what makes them safe. After a
//! restart they come from the disk, and step 2 is what finds a tear.
//!
//! Any tracked name that is not UTF-8, and any file that cannot be looked
//! at, refuses: no file is ever skipped while the tree is called verified.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::git;
use crate::registry::{liveness, now_iso, MarkerState, PathState, Record, Registry, STATE_READY};

/// What one `ws verify` run came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyAction {
    /// The tree was synced when it was made, was verified before, or was not
    /// made by `ws new`.
    NothingToDo,
    /// Every file checked holds git's bytes and is durable; recorded.
    Verified,
    /// Files git calls unmodified do not match its index. Nothing changed.
    Differs,
    /// Files or the index changed while they were being checked: nothing
    /// was recorded; a run on a quiet tree decides.
    Changed,
}

impl VerifyAction {
    pub fn word(self) -> &'static str {
        match self {
            VerifyAction::NothingToDo => "nothing_to_do",
            VerifyAction::Verified => "verified",
            VerifyAction::Differs => "differs",
            VerifyAction::Changed => "changed",
        }
    }
}

/// What `ws verify` found and did.
#[derive(Debug)]
pub struct VerifyOutcome {
    pub action: VerifyAction,
    /// The record after the run: `create.tree_verified_at` set when
    /// verified.
    pub record: Record,
    /// Files hashed and compared with their blob.
    pub checked: u64,
    /// Tracked files git already sees as changed: left to `git status`.
    pub modified: u64,
    /// Tracked files git was told not to watch (skip-worktree,
    /// assume-unchanged): not checked.
    pub unwatched: u64,
    /// Files whose bytes were made durable.
    pub synced: u64,
    /// Files git calls unmodified whose bytes do not match its index.
    pub differs: Vec<String>,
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

/// One tracked entry of `git ls-files -s -v`.
struct Entry {
    tag: String,
    mode: String,
    blob: String,
    stage: String,
    path: String,
}

/// A file checked: its path, the blob it must match, and what it was when
/// it was hashed (so a change before the record is written is seen).
struct Checked {
    path: String,
    blob: String,
    identity: Identity,
}

/// What a write to a file always changes: on Unix its ctime (which no
/// user-space call can set back), with inode, size and mtime; on Windows
/// its size and last-write time.
#[derive(Debug, PartialEq, Eq)]
struct Identity(Vec<i128>);

fn identity(meta: &std::fs::Metadata) -> Identity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Identity(vec![
            i128::from(meta.dev()),
            i128::from(meta.ino()),
            i128::from(meta.size()),
            i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        ])
    }
    #[cfg(not(unix))]
    {
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(-1, |d| d.as_nanos() as i128);
        Identity(vec![i128::from(meta.len()), modified])
    }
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
        action: VerifyAction::NothingToDo,
        record: record.clone(),
        checked: 0,
        modified: 0,
        unwatched: 0,
        synced: 0,
        differs: Vec::new(),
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

    let entries = list_entries(root, record)?;
    let changed = changed_paths(root, record)?;
    let mut candidates: Vec<Checked> = Vec::new();
    for entry in &entries {
        // Regular files only, merged: a link is its target text and a
        // gitlink a commit, neither of which a power loss tears unseen.
        if entry.stage != "0" || !(entry.mode == "100644" || entry.mode == "100755") {
            continue;
        }
        // `S`: skip-worktree; a lowercase tag: assume-unchanged. git was told
        // not to look at these, so a local edit there is expected.
        if entry.tag == "S" || entry.tag.chars().all(|c| c.is_ascii_lowercase()) {
            outcome.unwatched += 1;
            continue;
        }
        if changed.contains(&entry.path) {
            outcome.modified += 1;
            continue;
        }
        match std::fs::symlink_metadata(root.join(&entry.path)) {
            Ok(meta) if meta.is_file() => candidates.push(Checked {
                path: entry.path.clone(),
                blob: entry.blob.clone(),
                identity: identity(&meta),
            }),
            // git would list a watched file that is gone or of another kind
            // as changed: it changed after git looked.
            Ok(_) => return Ok(changed_outcome(outcome)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(changed_outcome(outcome));
            }
            Err(err) => {
                return Err(fail(
                    "ws/verify-unreadable",
                    format!(
                        "{} in {} cannot be looked at ({err}); nothing was checked and the \
                         workspace stays flagged",
                        entry.path, record.path
                    ),
                    record,
                ));
            }
        }
    }

    let hashes = hash_files(root, record, &candidates)?;
    outcome.checked = candidates.len() as u64;
    let mismatched: Vec<String> = candidates
        .iter()
        .zip(&hashes)
        .filter(|(checked, hash)| checked.blob != **hash)
        .map(|(checked, _)| checked.path.clone())
        .collect();
    if !mismatched.is_empty() {
        // A file edited while it was being hashed changes its stat, and git
        // sees it now: that is an edit, not a difference to report.
        let changed_now = changed_paths(root, record)?;
        let (edited, differs): (Vec<String>, Vec<String>) = mismatched
            .into_iter()
            .partition(|path| changed_now.contains(path));
        outcome.modified += edited.len() as u64;
        if differs.is_empty() {
            return Ok(changed_outcome(outcome));
        }
        outcome.differs = differs;
        outcome.action = VerifyAction::Differs;
        return Ok(outcome);
    }

    checkpoint_format::seam::pause_point("ws-verify:hashed-before-sync");
    let paths: Vec<&str> = candidates.iter().map(|c| c.path.as_str()).collect();
    outcome.synced = sync_files(root, record, &paths)?;
    sync_directories(root, record, &paths)?;

    // What was made durable must be what was hashed, against the index that
    // was read: a file written or replaced since, or a blob staged since,
    // and nothing is recorded.
    for checked in &candidates {
        let now = std::fs::symlink_metadata(root.join(&checked.path))
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|meta| identity(&meta));
        if now.as_ref() != Some(&checked.identity) {
            return Ok(changed_outcome(outcome));
        }
    }
    let index_now: BTreeMap<String, (String, String)> = list_entries(root, record)?
        .into_iter()
        .filter(|e| e.stage == "0")
        .map(|e| (e.path, (e.mode, e.blob)))
        .collect();
    if candidates.iter().any(|checked| {
        index_now
            .get(&checked.path)
            .is_none_or(|(_, blob)| *blob != checked.blob)
    }) {
        return Ok(changed_outcome(outcome));
    }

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
    outcome.action = VerifyAction::Verified;
    Ok(outcome)
}

fn changed_outcome(mut outcome: VerifyOutcome) -> VerifyOutcome {
    outcome.action = VerifyAction::Changed;
    outcome.synced = 0;
    outcome
}

/// Every entry of `git ls-files -z -s -v`: `<tag> <mode> <blob> <stage>\t<path>`.
/// A name that is not UTF-8 refuses: it is never skipped.
fn list_entries(root: &Path, record: &Record) -> Result<Vec<Entry>, CheckpointError> {
    let listed = git::run(root, &["ls-files", "-z", "-s", "-v"])
        .map_err(|e| git_failed(record, "`git ls-files`", &e))?;
    let mut entries = Vec::new();
    for raw in listed.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let parsed = std::str::from_utf8(raw).ok().and_then(|text| {
            let (meta, path) = text.split_once('\t')?;
            let mut fields = meta.split(' ');
            Some(Entry {
                tag: fields.next()?.to_string(),
                mode: fields.next()?.to_string(),
                blob: fields.next()?.to_string(),
                stage: fields.next()?.to_string(),
                path: path.to_string(),
            })
        });
        let Some(entry) = parsed else {
            return Err(fail(
                "ws/verify-unsupported-name",
                format!(
                    "{} tracks a file whose name is not UTF-8 ({}); `ws verify` cannot check it, \
                     so nothing was checked and the workspace stays flagged",
                    record.path,
                    String::from_utf8_lossy(raw)
                ),
                record,
            ));
        };
        entries.push(entry);
    }
    Ok(entries)
}

/// The tracked paths whose stat git sees as changed from the index.
fn changed_paths(root: &Path, record: &Record) -> Result<BTreeSet<String>, CheckpointError> {
    let out = git::run(root, &["diff-files", "-z", "--name-only"])
        .map_err(|e| git_failed(record, "`git diff-files`", &e))?;
    Ok(git::parse_nul_paths(&out).into_iter().collect())
}

/// Whether `--stdin-paths` would read `path` back as itself: it takes one
/// path per line, strips a CR before the newline, and unquotes a line that
/// begins with `"` as a C string.
fn stdin_path_safe(path: &str) -> bool {
    !path.starts_with('"') && !path.contains(['\n', '\r'])
}

/// The blob id git would store for each file, in order. A path
/// `--stdin-paths` would misread is hashed alone, as a literal argument.
fn hash_files(
    root: &Path,
    record: &Record,
    files: &[Checked],
) -> Result<Vec<String>, CheckpointError> {
    let mut ids: Vec<Option<String>> = vec![None; files.len()];
    let batch: Vec<usize> = (0..files.len())
        .filter(|&i| stdin_path_safe(&files[i].path))
        .collect();
    if !batch.is_empty() {
        let mut input = Vec::new();
        for &i in &batch {
            input.extend_from_slice(files[i].path.as_bytes());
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
            let out = git::run(root, &["hash-object", "--", &files[i].path])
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
/// Plain opens, not the rooted no-follow walk: this only flushes, and the
/// walk refuses names git tracks fine on Linux (a `:` in a component). What
/// was flushed is bound to what was checked afterwards, by identity.
fn sync_files(root: &Path, record: &Record, paths: &[&str]) -> Result<u64, CheckpointError> {
    const THREADS: usize = 8;
    let open = |rel: &str| -> Result<std::fs::File, CheckpointError> {
        // Windows flushes a file only through a handle that may write.
        std::fs::OpenOptions::new()
            .read(true)
            .write(cfg!(windows))
            .open(root.join(rel))
            .map_err(|e| not_durable(record, rel, e.to_string()))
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

/// fsync every directory holding one of `paths`, and the root. Unix only:
/// Windows has no directory fsync.
fn sync_directories(root: &Path, record: &Record, paths: &[&str]) -> Result<(), CheckpointError> {
    if !cfg!(unix) {
        return Ok(());
    }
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
        let shown = if dir.is_empty() { "." } else { dir };
        std::fs::File::open(root.join(dir))
            .and_then(|handle| handle.sync_all())
            .map_err(|e| not_durable(record, shown, e.to_string()))?;
    }
    Ok(())
}

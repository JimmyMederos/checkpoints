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
//! 2. Every other one is opened (never through a link in its last place)
//!    and its bytes, read through that one handle, are hashed as git would
//!    store them now and compared with its blob: the raw bytes (in-process
//!    for SHA-1, else `git hash-object --no-filters`) when git's clean
//!    conversions leave them as they are (no `filter`, `ident` or
//!    `working-tree-encoding` attribute, and no CR for a line-ending rule to
//!    remove, or a resolved action that is binary, `auto` or none, under
//!    which git's own staging keeps the CRs a blob already holds), and
//!    otherwise the same bytes through
//!    `git hash-object --stdin --path` (the repository's current filters and
//!    line-ending rules applied). The handle's identity (the file id with
//!    its size and times) is read before and after the bytes and must not
//!    move. A mismatch that `git diff-files` still does not see, against an
//!    index listing that has not moved, DIFFERS. That is what a tear looks like, but so does a write
//!    git's stat check missed (same size, mtime put back, with
//!    `core.trustctime` off) or a changed conversion rule, so nothing is
//!    changed and the advice keeps the current bytes.
//! 3. Otherwise each checked file's bytes are made durable (`fdatasync`;
//!    `FlushFileBuffers` on Windows) and, on Unix, each directory holding
//!    one, each through a handle whose identity must be the one hashed (a
//!    path that leads elsewhere now, a directory swapped for a link, is a
//!    change). Then every checked file's and directory's identity and the
//!    whole `git ls-files -s -v` listing are compared with what was hashed:
//!    anything that moved means the bytes made durable may not be the ones
//!    checked, and nothing is recorded. Only then does the record keep
//!    `create.tree_verified_at`, which clears the flag
//!    ([`crate::registry::Record::torn_risk`]).
//!
//! Before a restart the bytes read come from the page cache and are the
//! ones `ws new` wrote; the sync in step 3 is what makes them safe. After a
//! restart they come from the disk, and step 2 is what finds a tear.
//!
//! What a recorded `tree_verified_at` says: every file git watched and
//! called unmodified was read through one handle, the bytes read hashed to
//! its index blob under git's clean conversions (the attributes and
//! settings that decide them are read before the files and again at the
//! last look, and must not change; a filter program's own behaviour is not
//! looked at), and that same file was flushed after it was read. The flag is about the
//! bytes `ws new` wrote; a write by anyone after a file was read is a later
//! write, like an edit after the run, and its durability and whether git
//! sees it are that writer's (git has the same exposure for every edit).
//! The last look catches most such writes, and nothing is recorded then,
//! but it is a courtesy, not part of the guarantee: a write after the last
//! look, or one that keeps the identity (on Windows, same size and the
//! last-write time put back), is not seen.
//!
//! Any tracked name that is not UTF-8, and any file that cannot be looked
//! at, refuses: no eligible file is ever skipped while the tree is called
//! verified.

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

/// A file checked: its path and the identity of the file whose bytes were
/// hashed (so the file synced, and the one at the path at the last look,
/// must be that same file, unchanged).
struct Checked {
    path: String,
    identity: Identity,
}

/// What names one file and what a write to it changes, read from an open
/// handle: its strong identity (device and inode on Unix; the volume and
/// 128-bit file id on Windows) with its size and mtime, and on Unix its ctime
/// (which no user-space call sets back). The gap is two same-size writes in
/// one timestamp tick of a filesystem with coarse times (and on Windows,
/// which has no ctime, a write that keeps the size and sets the last-write
/// time back).
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    id: checkpoint_fs::FileId,
    times: Vec<i128>,
}

fn handle_identity(file: &std::fs::File) -> std::io::Result<Identity> {
    let meta = file.metadata()?;
    let modified = |t: std::io::Result<std::time::SystemTime>| {
        t.ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(-1, |d| d.as_nanos() as i128)
    };
    #[allow(unused_mut)]
    let mut times = vec![i128::from(meta.len()), modified(meta.modified())];
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        times.push(i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()));
    }
    Ok(Identity {
        id: checkpoint_fs::file_id(file)?,
        times,
    })
}

/// A directory's identity: device and inode on Unix (where directories are
/// synced); nothing on Windows, which has no directory fsync and whose file
/// identities do not depend on the path.
fn dir_identity(meta: &std::fs::Metadata) -> Option<Vec<i128>> {
    if !meta.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(vec![i128::from(meta.dev()), i128::from(meta.ino())])
    }
    #[cfg(not(unix))]
    {
        Some(Vec::new())
    }
}

/// Every directory holding one of `paths` (`""` is the root), with its
/// identity now; `None` when one is not a directory (a link put in its
/// place, say): the tree changed.
fn directories(root: &Path, paths: &[&str]) -> Option<BTreeMap<String, Vec<i128>>> {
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
    dirs.into_iter()
        .map(|dir| {
            let meta = std::fs::symlink_metadata(root.join(dir)).ok()?;
            Some((dir.to_string(), dir_identity(&meta)?))
        })
        .collect()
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

    let (entries, listing) = list_entries(root, record)?;
    let changed = changed_paths(root, record)?;
    let mut eligible: Vec<(String, String)> = Vec::new();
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
            Ok(meta) if meta.is_file() => eligible.push((entry.path.clone(), entry.blob.clone())),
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

    // The directories holding the files, before any is read: the sync and
    // the last look must reach these same ones.
    let paths: Vec<&str> = eligible.iter().map(|(path, _)| path.as_str()).collect();
    let Some(dirs) = directories(root, &paths) else {
        return Ok(changed_outcome(outcome));
    };
    let rules = conversions(root, record, &paths)?;

    checkpoint_format::seam::pause_point("ws-verify:listed-before-hash");
    let Some(hashed) = hash_files(root, record, &eligible, &rules)? else {
        return Ok(changed_outcome(outcome));
    };
    outcome.checked = hashed.len() as u64;
    let mismatched: Vec<String> = hashed
        .iter()
        .filter(|(_, equal)| !equal)
        .map(|(checked, _)| checked.path.clone())
        .collect();
    let candidates: Vec<Checked> = hashed.into_iter().map(|(checked, _)| checked).collect();
    if !mismatched.is_empty() {
        // A file edited while it was being hashed changes its stat, and git
        // sees it now: that is an edit, not a difference to report.
        let changed_now = changed_paths(root, record)?;
        let (edited, differs): (Vec<String>, Vec<String>) = mismatched
            .into_iter()
            .partition(|path| changed_now.contains(path));
        outcome.modified += edited.len() as u64;
        // Compared against an index that moved since (a blob staged): the
        // comparison means nothing.
        if differs.is_empty() || list_entries(root, record)?.1 != listing {
            return Ok(changed_outcome(outcome));
        }
        outcome.differs = differs;
        outcome.action = VerifyAction::Differs;
        return Ok(outcome);
    }

    checkpoint_format::seam::pause_point("ws-verify:hashed-before-sync");
    // Each handle synced must be the file (and directory) checked: a path
    // that leads elsewhere now (a directory swapped for a link) is a change.
    let Some(synced) = sync_files(root, record, &candidates)? else {
        return Ok(changed_outcome(outcome));
    };
    outcome.synced = synced;
    checkpoint_format::seam::pause_point("ws-verify:files-synced-before-dirs");
    if !sync_directories(root, record, &dirs)? {
        return Ok(changed_outcome(outcome));
    }
    checkpoint_format::seam::pause_point("ws-verify:synced-before-recheck");

    // What was made durable must be what was hashed, against the index that
    // was read: a file written or replaced since, a directory swapped, an
    // index entry staged, added or made watched or unwatched since, and
    // nothing is recorded.
    if directories(root, &paths).as_ref() != Some(&dirs) {
        return Ok(changed_outcome(outcome));
    }
    for checked in &candidates {
        let now = checkpoint_fs::open_regular_nofollow(&root.join(&checked.path), false)
            .ok()
            .flatten()
            .and_then(|file| handle_identity(&file).ok());
        if now.as_ref() != Some(&checked.identity) {
            return Ok(changed_outcome(outcome));
        }
    }
    if list_entries(root, record)?.1 != listing || conversions(root, record, &paths)? != rules {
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

/// Every entry of `git ls-files -z -s -v`: `<tag> <mode> <blob> <stage>\t<path>`,
/// and the listing as git printed it (compared whole at the end). A name
/// that is not UTF-8 refuses: it is never skipped.
fn list_entries(root: &Path, record: &Record) -> Result<(Vec<Entry>, Vec<u8>), CheckpointError> {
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
    Ok((entries, listed))
}

/// The tracked paths whose stat git sees as changed from the index.
fn changed_paths(root: &Path, record: &Record) -> Result<BTreeSet<String>, CheckpointError> {
    let out = git::run(root, &["diff-files", "-z", "--name-only"])
        .map_err(|e| git_failed(record, "`git diff-files`", &e))?;
    Ok(git::parse_nul_paths(&out).into_iter().collect())
}

/// Hash every eligible file through one open handle, as a git blob, and
/// say for each whether it equals its index blob. The bytes hashed are read
/// from the handle whose identity is recorded (read before and after the bytes, and equal), so the file later
/// synced and looked at is bound to the one hashed. The raw bytes are hashed
/// in-process (SHA-1 repositories), and that answer stands only when git's
/// clean conversions cannot change them (see [`conversions`]). Otherwise the same bytes are handed to
/// `git hash-object --stdin --path=<file>`, which applies the repository's
/// current conversions for that path. `None` overall: a file
/// changed or went away while it was read.
#[allow(clippy::type_complexity)]
fn hash_files(
    root: &Path,
    record: &Record,
    files: &[(String, String)],
    rules: &Conversions,
) -> Result<Option<Vec<(Checked, bool)>>, CheckpointError> {
    use std::io::{Read, Seek};
    const THREADS: usize = 8;
    let sha1 = git::run(root, &["rev-parse", "--show-object-format"])
        .map(|out| String::from_utf8_lossy(&out).trim() == "sha1")
        .unwrap_or(false);
    let unreadable = |rel: &str, why: String| {
        fail(
            "ws/verify-unreadable",
            format!(
                "{rel} in {} cannot be read ({why}); nothing was checked and the workspace stays \
                 flagged",
                record.path
            ),
            record,
        )
    };
    // `Ok(None)`: the file changed or went away while it was read.
    let hash_one = |rel: &str, blob: &str| -> Result<Option<(Identity, bool)>, CheckpointError> {
        let mut file = match checkpoint_fs::open_regular_nofollow(&root.join(rel), false) {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(None),
            Err(err) => return Err(unreadable(rel, err.to_string())),
        };
        let before = handle_identity(&file).map_err(|e| unreadable(rel, e.to_string()))?;
        let meta = file
            .metadata()
            .map_err(|e| unreadable(rel, e.to_string()))?;
        let mut hasher = checkpoint_gitread::ObjectHasher::new("blob", meta.len());
        let mut buf = vec![0u8; 256 * 1024];
        let mut read = 0u64;
        let mut has_cr = false;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| unreadable(rel, e.to_string()))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            has_cr |= buf[..n].contains(&b'\r');
            read += n as u64;
        }
        let after = handle_identity(&file).map_err(|e| unreadable(rel, e.to_string()))?;
        if read != meta.len() || after != before {
            return Ok(None);
        }
        // sha1dc refuses input that carries a known SHA-1 collision attack.
        // That is an answer about the file, not a reason to ask git
        // instead: the workspace stays flagged.
        let raw = match hasher.finish() {
            Ok(oid) => Some(oid.to_hex()),
            Err(err) => {
                return Err(unreadable(
                    rel,
                    format!("its contents trip SHA-1 collision detection: {err}"),
                ))
            }
        };
        // git's clean conversions leave these bytes as they are: no filter,
        // ident or working-tree-encoding, and either no CR for an
        // end-of-line rule to remove or a rule that keeps the CRs a blob
        // already holds (see [`conversions`]). Then the raw bytes giving
        // the blob is git's answer.
        let as_is = rules.plain.contains(rel) && (!has_cr || rules.eol_kept.contains(rel));
        if sha1 && as_is && raw.as_deref() == Some(blob) {
            return Ok(Some((before, true)));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.rewind()
            .and_then(|()| file.read_to_end(&mut bytes))
            .map_err(|e| unreadable(rel, e.to_string()))?;
        let again = handle_identity(&file).map_err(|e| unreadable(rel, e.to_string()))?;
        if again != before || bytes.len() as u64 != meta.len() {
            return Ok(None);
        }
        let git_hash = |bytes: Vec<u8>, how: &str| -> Result<String, CheckpointError> {
            let out = git::run_raw(
                root,
                &[],
                &[],
                None,
                Some(bytes),
                &["hash-object", "--stdin", how],
            )
            .map_err(|e| git_failed(record, "`git hash-object`", &e))?;
            if out.code != 0 {
                return Err(git_failed(
                    record,
                    "`git hash-object`",
                    &git::GitError::Failed { stderr: out.stderr },
                ));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        // Not SHA-1: the raw bytes are hashed by git, in the repository's
        // own object format, with no conversion.
        if !sha1 && as_is && git_hash(bytes.clone(), "--no-filters")? == blob {
            return Ok(Some((before, true)));
        }
        let oid = git_hash(bytes, &format!("--path={rel}"))?;
        Ok(Some((before, oid == blob)))
    };
    let slots: Vec<std::sync::Mutex<Option<Result<Option<(Identity, bool)>, CheckpointError>>>> =
        files.iter().map(|_| std::sync::Mutex::new(None)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..THREADS.min(files.len()) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some((rel, blob)) = files.get(i) else {
                    break;
                };
                let result = hash_one(rel, blob);
                let stop = !matches!(result, Ok(Some(_)));
                *slots[i].lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
                if stop {
                    break;
                }
            });
        }
    });
    let mut hashed = Vec::with_capacity(files.len());
    for ((path, _), slot) in files.iter().zip(slots) {
        match slot.into_inner().unwrap_or_else(|p| p.into_inner()) {
            Some(Ok(Some((identity, equal)))) => hashed.push((
                Checked {
                    path: path.clone(),
                    identity,
                },
                equal,
            )),
            Some(Ok(None)) => return Ok(None),
            Some(Err(err)) => return Err(err),
            // Not reached: a thread stopped early on another file.
            None => {}
        }
    }
    if hashed.len() != files.len() {
        // A thread stopped on a change or an error found above; any error
        // was returned, so this was a change.
        return Ok(None);
    }
    Ok(Some(hashed))
}

/// What decides git's clean conversions for the checked paths, read in one
/// go: which paths no conversion but an end-of-line rule can touch
/// (`plain`), which of those have no end-of-line rule or an `auto` one
/// (`eol_kept`), and the raw answers they were judged from (`fingerprint`:
/// the `git check-attr` output and every `filter.*` and `core.*` setting
/// conversions read), compared whole at the last look.
#[derive(PartialEq, Eq)]
struct Conversions {
    plain: BTreeSet<String>,
    eol_kept: BTreeSet<String>,
    fingerprint: Vec<u8>,
}

/// [`Conversions`] for `paths`. A path is plain when `filter` and
/// `working-tree-encoding` are unspecified or unset and `ident` is not set.
/// A configured filter driver named `set`, `unset` or `unspecified` refuses
/// (`check-attr` prints those for the states and the values alike). (A
/// `working-tree-encoding` or `ident` value literally spelled like a state
/// is not told apart; git cannot convert with such an encoding and refuses
/// the file itself, and `ident=set` only costs the in-process hash.) An
/// end-of-line rule is kept out of the way when git's resolved action is
/// binary, `auto`, or none (then `core.autocrlf` makes it `auto` or binary):
/// git never changes bytes whose index blob already holds a CR under `auto`
/// (it keeps CRLF it finds in the index), and bytes without one pass
/// unchanged, so a raw match is git's.
fn conversions(
    root: &Path,
    record: &Record,
    paths: &[&str],
) -> Result<Conversions, CheckpointError> {
    let ask = |input: Option<Vec<u8>>, args: &[&str], what: &str, ok: &[i32]| {
        let out = git::run_raw(root, &[], &[], None, input, args)
            .map_err(|e| git_failed(record, what, &e))?;
        if !ok.contains(&out.code) {
            return Err(git_failed(
                record,
                what,
                &git::GitError::Failed { stderr: out.stderr },
            ));
        }
        Ok(out.stdout)
    };
    let settings = ask(
        None,
        &[
            "config",
            "--get-regexp",
            r"^(filter\.|core\.(autocrlf|eol|safecrlf|checkroundtripencoding))",
        ],
        "`git config`",
        &[0, 1],
    )?;
    let mut fingerprint = settings.clone();
    fingerprint.push(0);
    if paths.is_empty() {
        return Ok(Conversions {
            plain: BTreeSet::new(),
            eol_kept: BTreeSet::new(),
            fingerprint,
        });
    }
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    let attrs = ask(
        Some(input),
        &[
            "check-attr",
            "-z",
            "--stdin",
            "filter",
            "ident",
            "working-tree-encoding",
            "text",
            "eol",
            "crlf",
        ],
        "`git check-attr`",
        &[0],
    )?;
    fingerprint.extend_from_slice(&attrs);
    // `check-attr` prints `set`, `unset` and `unspecified` for the states
    // and for values spelled that way alike: a filter driver of such a name
    // cannot be told from no filter, so nothing about it is guessed.
    let settings_text = String::from_utf8_lossy(&settings);
    if let Some(name) = ["set", "unset", "unspecified"].into_iter().find(|name| {
        settings_text
            .lines()
            .any(|line| line.starts_with(&format!("filter.{name}.")))
    }) {
        return Err(fail(
            "ws/verify-ambiguous-filter",
            format!(
                "{} configures a filter driver named `{name}`, which `git check-attr` cannot tell \
                 from no filter; `ws verify` cannot tell which conversion applies, so nothing \
                 was checked and the workspace stays flagged (rename the driver)",
                record.path
            ),
            record,
        ));
    }
    let fields: Vec<&[u8]> = attrs.split(|b| *b == 0).collect();
    let mut values: BTreeMap<String, BTreeMap<Vec<u8>, Vec<u8>>> = BTreeMap::new();
    for [path, attr, value] in fields.as_chunks::<3>().0 {
        values
            .entry(String::from_utf8_lossy(path).into_owned())
            .or_default()
            .insert(attr.to_vec(), value.to_vec());
    }
    // The same holds for `text` and `crlf` written `set` or `unset` (`-text`
    // is binary, `text=unset` leaves the action to `eol`): for those paths
    // git's resolved end-of-line action is asked of `git ls-files --eol`.
    let ambiguous: Vec<&str> = paths
        .iter()
        .copied()
        .filter(|path| {
            values.get(*path).is_some_and(|attr| {
                ["text", "crlf"].iter().any(|name| {
                    matches!(
                        attr.get(name.as_bytes()).map(Vec::as_slice),
                        Some(b"set" | b"unset")
                    )
                })
            })
        })
        .collect();
    let resolved = eol_actions(root, record, &ambiguous)?;
    for (path, action) in &resolved {
        fingerprint.extend_from_slice(path.as_bytes());
        fingerprint.push(0);
        fingerprint.extend_from_slice(action.as_bytes());
        fingerprint.push(0);
    }
    let mut plain = BTreeSet::new();
    let mut eol_kept = BTreeSet::new();
    for path in paths {
        // A path git did not answer for is not known to be plain.
        let Some(attr) = values.get(*path) else {
            continue;
        };
        let value = |name: &str| attr.get(name.as_bytes()).map(Vec::as_slice);
        let inert = |name: &str| matches!(value(name), Some(b"unspecified" | b"unset"));
        let ident_inert = value("ident").is_some_and(|v| v != b"set");
        if !inert("filter") || !inert("working-tree-encoding") || !ident_inert {
            continue;
        }
        plain.insert(path.to_string());
        // Kept: binary, `auto` (git keeps the CRs a blob already holds), or
        // no action at all (`core.autocrlf` then makes it `auto` or binary).
        let kept = match resolved.get(*path) {
            Some(action) => matches!(
                action.as_str(),
                "" | "-text" | "text=auto" | "text=auto eol=lf" | "text=auto eol=crlf"
            ),
            None => {
                value("text") == Some(b"auto".as_slice())
                    || value("text") == Some(b"unspecified".as_slice())
                        && value("crlf") == Some(b"unspecified".as_slice())
                        && !matches!(value("eol"), Some(b"lf" | b"crlf"))
            }
        };
        if kept {
            eol_kept.insert(path.to_string());
        }
    }
    Ok(Conversions {
        plain,
        eol_kept,
        fingerprint,
    })
}

/// git's resolved end-of-line action for each of `paths` (the `attr/`
/// column of `git ls-files --eol`: `-text`, `text eol=lf`, `text=auto`, or
/// empty for none), asked in batches small enough for any command line.
fn eol_actions(
    root: &Path,
    record: &Record,
    paths: &[&str],
) -> Result<BTreeMap<String, String>, CheckpointError> {
    let mut actions = BTreeMap::new();
    let mut rest = paths;
    while !rest.is_empty() {
        let mut take = 0;
        let mut size = 0;
        while take < rest.len() && (take == 0 || size + rest[take].len() < 6000) {
            size += rest[take].len() + 1;
            take += 1;
        }
        let (batch, more) = rest.split_at(take);
        rest = more;
        let mut args = vec!["--literal-pathspecs", "ls-files", "-z", "--eol", "--"];
        args.extend_from_slice(batch);
        let out =
            git::run(root, &args).map_err(|e| git_failed(record, "`git ls-files --eol`", &e))?;
        for entry in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let text = String::from_utf8_lossy(entry);
            let Some((columns, path)) = text.split_once('\t') else {
                continue;
            };
            let Some((_, action)) = columns.split_once("attr/") else {
                continue;
            };
            actions.insert(path.to_string(), action.trim_end().to_string());
        }
    }
    Ok(actions)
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

/// Make the bytes of every checked file durable, a few at a time, with
/// writeback started for all of them first. Never a filesystem-wide sync.
/// Plain opens that do not follow a link in the last component, not the
/// rooted walk (which refuses names git tracks fine on Linux, a `:` in a
/// component), each bound to what was checked: the handle's own identity must be the checked file's, or the
/// path leads elsewhere now and `None` says the tree changed.
fn sync_files(
    root: &Path,
    record: &Record,
    files: &[Checked],
) -> Result<Option<u64>, CheckpointError> {
    const THREADS: usize = 8;
    let open = |checked: &Checked| -> Result<Option<std::fs::File>, CheckpointError> {
        let rel = checked.path.as_str();
        // Windows flushes a file only through a handle that may write.
        let Some(file) = checkpoint_fs::open_regular_nofollow(&root.join(rel), cfg!(windows))
            .map_err(|e| not_durable(record, rel, e.to_string()))?
        else {
            return Ok(None);
        };
        let now = handle_identity(&file).map_err(|e| not_durable(record, rel, e.to_string()))?;
        Ok((now == checked.identity).then_some(file))
    };
    for checked in files {
        match open(checked)? {
            Some(file) => checkpoint_fs::start_writeback(&file),
            None => return Ok(None),
        }
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed: std::sync::Mutex<Option<CheckpointError>> = std::sync::Mutex::new(None);
    let moved = std::sync::atomic::AtomicBool::new(false);
    let synced = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..THREADS.min(files.len()) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some(checked) = files.get(i) else { break };
                let done = open(checked).and_then(|file| match file {
                    Some(file) => file
                        .sync_data()
                        .map(|()| true)
                        .map_err(|e| not_durable(record, &checked.path, e.to_string())),
                    None => Ok(false),
                });
                match done {
                    Ok(true) => {
                        synced.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    Ok(false) => {
                        moved.store(true, std::sync::atomic::Ordering::SeqCst);
                        break;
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
    if moved.into_inner() {
        return Ok(None);
    }
    Ok(Some(synced.into_inner()))
}

/// fsync every directory in `dirs` through a handle that must be the
/// directory recorded (`false`: one is not, the tree changed). Unix only:
/// Windows has no directory fsync.
fn sync_directories(
    root: &Path,
    record: &Record,
    dirs: &BTreeMap<String, Vec<i128>>,
) -> Result<bool, CheckpointError> {
    if !cfg!(unix) {
        return Ok(true);
    }
    for (dir, expected) in dirs {
        let shown = if dir.is_empty() { "." } else { dir.as_str() };
        #[cfg(unix)]
        let opened = checkpoint_fs::open_directory_nofollow(&root.join(dir));
        #[cfg(not(unix))]
        let opened = std::fs::File::open(root.join(dir)).map(Some);
        let Some(handle) = opened.map_err(|e| not_durable(record, shown, e.to_string()))? else {
            return Ok(false);
        };
        let meta = handle
            .metadata()
            .map_err(|e| not_durable(record, shown, e.to_string()))?;
        if dir_identity(&meta).as_ref() != Some(expected) {
            return Ok(false);
        }
        handle
            .sync_all()
            .map_err(|e| not_durable(record, shown, e.to_string()))?;
    }
    Ok(true)
}

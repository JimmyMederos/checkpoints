//! Free helpers the recycle steps share.

use super::*;

/// The rescue a recycled record keeps, in the shape `ws restore` reads.
pub(super) fn reclaim_info(info: &RecycleInfo, store: &Path, now: &str, path: &str) -> ReclaimInfo {
    // The totals were recorded from the proof of the first rescue checkpoint
    // (an empty tree's are zero, and so are those of a record written before
    // they were: those are read again).
    let first = info.rescue_checkpoints.first().cloned().unwrap_or_default();
    let (saved_files, saved_bytes) = if info.saved_files > 0 {
        (info.saved_files, info.saved_bytes)
    } else {
        crate::reclaim::manifest_totals(store, &first).unwrap_or((0, 0))
    };
    ReclaimInfo {
        op: info.op.clone(),
        phase: PHASE_DONE.to_string(),
        trash_path: info.staging.clone(),
        dir_identity: Some(info.dir_identity.clone()),
        ignore_digest: Some(info.ignore_digest.clone()),
        delete_started: true,
        freeing_started: false,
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
        streams: None,
        due_at: None,
        git: info.git.clone(),
        rescue_checkpoints: info.rescue_checkpoints.clone(),
        parent_identity: info.parent_identity.clone(),
        inside_workspace: None,
    }
}

/// Remove the entry at `rel` beneath `dir`, which is ckpt's own: a file, a link
/// or an empty directory, on Windows a read-only one too. The attribute is not
/// cleared for that: it belongs to every name that the file has.
pub(super) fn remove_own(
    dir: &PlatformRootedDir,
    rel: &str,
    is_dir: bool,
) -> Result<(), CheckpointError> {
    let remove = |dir: &PlatformRootedDir, last: &str| {
        let name = checkpoint_fs::ChildName::Checked(last);
        let removed = if is_dir {
            dir.remove_empty_workspace_child_dir(name)
        } else {
            dir.remove_workspace_child(name)
        };
        removed.map(drop)
    };
    let Some((up, last)) = rel.rsplit_once('/') else {
        return remove(dir, rel);
    };
    let mut names = up.split('/');
    let mut at = dir.open_child_root(names.next().unwrap_or_default())?;
    for part in names {
        at = at.open_child_root(part)?;
    }
    remove(&at, last)
}

/// Remove the file at `rel` of the workspace `tree` if `guard`, which is shown it
/// held open, says so. On Windows a read-only one too, as a removal of the whole
/// workspace does.
pub(super) fn remove_guarded(
    tree: &PlatformRootedDir,
    rel: &str,
    guard: checkpoint_fs::ExistingGuard<'_>,
) -> Result<(), CheckpointError> {
    #[cfg(windows)]
    {
        let mut names: Vec<&str> = rel.split('/').collect();
        let name = names.pop().unwrap_or_default();
        let mut at = tree.try_clone()?;
        for folder in names {
            at = at.open_child_root_no_xdev(folder)?;
        }
        at.remove_workspace_child_guarded(name, guard).map(drop)
    }
    #[cfg(not(windows))]
    tree.remove_entry_no_xdev_guarded(rel, guard).map(drop)
}

/// Flush the directory at `rel` beneath `dir`. One the platform or the volume
/// cannot flush is an error: what a recycle records next says it is durable.
/// (Linux and macOS always flush or fail.)
pub(super) fn sync_directory(dir: &PlatformRootedDir, rel: &str) -> Result<(), CheckpointError> {
    if dir.sync_directory(rel)? {
        return Ok(());
    }
    Err(fail(
        "ws/recycle-not-durable",
        format!(
            "the directory {:?} could not be flushed to disk (its volume or its permissions do \
             not allow it)",
            if rel.is_empty() { "." } else { rel }
        ),
    ))
}

/// fsync the directory holding each of `paths` (and the root), all of them
/// before it returns ([`in_parallel`]).
pub(super) fn sync_dirs<'a>(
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
    let dirs: Vec<String> = dirs.into_iter().collect();
    in_parallel(&dirs, |dir| {
        // A directory the clearing removed is gone: nothing to sync there.
        if dir.is_empty()
            || tree
                .metadata(dir)?
                .is_some_and(|m| m.kind == EntryKind::Dir)
        {
            sync_directory(tree, dir)?;
        }
        Ok(())
    })
}

/// How many durability barriers a recycle has in flight at once. A
/// journaling filesystem commits flushes that wait together in one journal
/// commit, so they cost little more than one. Measured on an ext4 NVMe disk:
/// 300 directory fsyncs one at a time 1.9-3.3 s, 8 at once 0.53-0.64 s, 64
/// at once 0.09-0.11 s; 300 file fdatasyncs 8 at once 1.0-1.1 s, 64 at once
/// 0.23-0.29 s.
pub(super) const BARRIER_THREADS: usize = 64;

/// Open files each barrier thread may hold at once: a file or a directory,
/// and the parents a rooted open walks through.
const FILES_PER_THREAD: u64 = 4;

/// Open files left to the rest of the process (git pipes, the store's lock,
/// the holder scan, the standard streams).
const FILES_KEPT: u64 = 64;

/// How many barrier threads `nofile` (the soft open-file limit) allows: at
/// most [`BARRIER_THREADS`], at least one, and never so many that they could
/// use more than the limit less [`FILES_KEPT`] (review of d027d844, finding 4:
/// 64 threads under `nofile=128` ran out of descriptors).
pub(super) fn barrier_threads_for(nofile: Option<u64>) -> usize {
    let Some(nofile) = nofile else {
        return BARRIER_THREADS;
    };
    let room = nofile.saturating_sub(FILES_KEPT) / FILES_PER_THREAD;
    usize::try_from(room)
        .unwrap_or(usize::MAX)
        .clamp(1, BARRIER_THREADS)
}

/// Run `each` on every one of `items`, on up to [`barrier_threads_for`] the
/// process's open-file limit at once, the calling thread among them. It
/// returns only when every call that began has ended, so each barrier that
/// succeeded is complete before what follows (a phase record, a rename) is
/// done. After a failure no new call begins, and the first failure is
/// returned: no item is ever passed over. A thread that cannot be started
/// only means fewer at once (the calling thread does the work if none can).
pub(super) fn in_parallel<T: Sync>(
    items: &[T],
    each: impl Fn(&T) -> Result<(), CheckpointError> + Sync,
) -> Result<(), CheckpointError> {
    in_parallel_on(
        barrier_threads_for(checkpoint_fs::barriers::open_file_limit()),
        items,
        each,
    )
}

/// [`in_parallel`] on at most `threads` threads.
fn in_parallel_on<T: Sync>(
    threads: usize,
    items: &[T],
    each: impl Fn(&T) -> Result<(), CheckpointError> + Sync,
) -> Result<(), CheckpointError> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    if items.len() <= 1 || threads <= 1 {
        return items.iter().try_for_each(each);
    }
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let failed: std::sync::Mutex<Option<CheckpointError>> = std::sync::Mutex::new(None);
    let work = || {
        while !stop.load(Ordering::SeqCst) {
            let Some(item) = items.get(next.fetch_add(1, Ordering::SeqCst)) else {
                break;
            };
            if let Err(err) = each(item) {
                stop.store(true, Ordering::SeqCst);
                let mut slot = failed.lock().unwrap_or_else(|p| p.into_inner());
                slot.get_or_insert(err);
            }
        }
    };
    std::thread::scope(|scope| {
        // The calling thread is one of them.
        for _ in 1..threads.min(items.len()) {
            if std::thread::Builder::new()
                .spawn_scoped(scope, work)
                .is_err()
            {
                break;
            }
        }
        work();
    });
    match failed.into_inner().unwrap_or_else(|p| p.into_inner()) {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// The entries are one file: the same bytes and the same permission bits, which
/// Windows does not have (there a capture records none).
pub(super) fn same_entry(old: &ManifestEntry, new: &ManifestEntry) -> bool {
    match (old, new) {
        #[cfg(windows)]
        (ManifestEntry::File { hash: Some(a), .. }, ManifestEntry::File { hash: Some(b), .. }) => {
            a == b
        }
        #[cfg(not(windows))]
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

/// What one stat of an entry of the tree says (a link is not followed): for the
/// index, and to know the entry again.
pub(super) struct Look {
    pub kind: EntryKind,
    pub size: u64,
    pub mode: Option<u32>,
    pub id: StagedId,
    /// How many names the file has.
    pub links: u64,
    /// What a walk's stamp of it would be, where a walk makes one.
    pub stamp: Option<StatStamp>,
    /// What git keeps of it in the index.
    pub stat: index::EntryStat,
}

impl Look {
    /// The file has no other name (a link has none to count).
    pub(super) fn is_single(&self) -> bool {
        self.kind == EntryKind::Symlink || self.links <= 1
    }
}

/// [`Look`] at `rel` of the tree `tree`, which is at `path`. `Ok(None)`: absent.
#[cfg(unix)]
pub(super) fn look(
    _tree: &PlatformRootedDir,
    path: &Path,
    rel: &str,
) -> Result<Option<Look>, CheckpointError> {
    use std::os::unix::fs::MetadataExt;
    let meta = match std::fs::symlink_metadata(path.join(rel)) {
        Ok(meta) => meta,
        Err(err) if staging::is_gone(&err) => return Ok(None),
        Err(err) => return Err(fail("ws/cannot-tell", err.to_string())),
    };
    let ns = |s: i64, ns: i64| i128::from(s) * 1_000_000_000 + i128::from(ns);
    let kind = meta.file_type();
    Ok(Some(Look {
        kind: match () {
            () if kind.is_symlink() => EntryKind::Symlink,
            () if kind.is_dir() => EntryKind::Dir,
            () if kind.is_file() => EntryKind::File,
            () => EntryKind::Other,
        },
        size: meta.size(),
        mode: Some(meta.mode()),
        id: (
            Some(u128::from(meta.ino())),
            ns(meta.mtime(), meta.mtime_nsec()),
            Some(ns(meta.ctime(), meta.ctime_nsec())),
        ),
        links: meta.nlink(),
        stamp: StatStamp::of(&meta),
        stat: index::EntryStat::of(&meta),
    }))
}

#[cfg(windows)]
pub(super) fn look(
    tree: &PlatformRootedDir,
    _path: &Path,
    rel: &str,
) -> Result<Option<Look>, CheckpointError> {
    Ok(tree.ntfs_facts(rel)?.map(|facts| windows::look_of(&facts)))
}

/// The kind, length and permission bits of the entry at `rel` beneath `dir`,
/// and what it is known again by. `Ok(None)`: absent.
pub(super) fn stat_at(
    dir: &PlatformRootedDir,
    rel: &str,
) -> Result<Option<(checkpoint_fs::EntryMeta, StagedId)>, CheckpointError> {
    let Some(meta) = dir.metadata(rel)? else {
        return Ok(None);
    };
    #[cfg(windows)]
    let id = match dir.ntfs_facts(rel)? {
        Some(facts) => windows::look_of(&facts).id,
        None => return Ok(None),
    };
    #[cfg(not(windows))]
    let id = match meta.facts {
        Some(f) => (f.inode, f.mtime_ns, f.ctime_ns),
        None => {
            return Err(fail(
                "ws/cannot-tell",
                format!("this system does not say which file {rel} is"),
            ))
        }
    };
    Ok(Some((meta, id)))
}

/// The file at `path` holds `entry`'s bytes and permission bits, and did not
/// change while it was read (the same stat before and after).
pub(super) fn content_is(
    tree: &PlatformRootedDir,
    path: &str,
    entry: &ManifestEntry,
    before: &Look,
) -> bool {
    let ManifestEntry::File {
        hash: Some(want),
        mode,
        ..
    } = entry
    else {
        return false;
    };
    if before.kind != EntryKind::File || !mode_is(before.mode, *mode) {
        return false;
    }
    let budget = checkpoint_fs::ByteBudget {
        role: "recycle-verify",
        bytes: u64::MAX / 2,
    };
    let Ok(Some((_, got))) = tree.hash_file_streaming(path, budget) else {
        return false;
    };
    let unchanged = matches!(
        stat_at(tree, path),
        Ok(Some((meta, id))) if id == before.id && meta.len == before.size
    );
    unchanged && &got == want
}

/// The permission bits `got` are the wanted ones. Windows has none.
pub(super) fn mode_is(got: Option<u32>, want: Option<u32>) -> bool {
    cfg!(windows) || want.is_none_or(|want| got.is_some_and(|got| got & 0o7777 == want & 0o7777))
}

/// A git call that writes a ref (the new branch, HEAD), with hooks off and
/// the ref made durable before it returns: on git 2.36 and later by git
/// itself (`core.fsync=reference`, `core.fsyncMethod=fsync`), whatever the
/// ref backend; on an older git, the loose ref files it may have written and
/// their directories are fsynced here (review round 3, finding 9). The marker
/// written after it is durable too, so a run that finds the marker never
/// finds an older HEAD under it.
pub(super) fn ref_writing(root: &Path, args: &[&str]) -> Result<Vec<u8>, crate::git::GitError> {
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
        sync_path(path).map_err(|e| {
            crate::git::GitError::Io(format!("{} could not be synced: {e}", path.display()))
        })
    };
    // git syncs the ref files it writes (2.36+); the directories their
    // renames went into are synced here in every case (review round 4,
    // finding 2), and on an older git the files too.
    // Both directories in one question when a branch ref was written.
    let branch_ref = args.iter().find(|a| a.starts_with("refs/heads/"));
    let mut asked = vec!["rev-parse", "--absolute-git-dir"];
    if branch_ref.is_some() {
        asked.extend(["--path-format=absolute", "--git-common-dir"]);
    }
    let said = crate::create::git_text(git_run(root, &asked)?);
    let mut said = said.lines().map(|line| PathBuf::from(line.trim()));
    let missing = || crate::git::GitError::Io("git did not say where the repository is".into());
    let git_dir = said.next().ok_or_else(missing)?;
    if !modern {
        fsync(&git_dir.join("HEAD"))?;
    }
    fsync(&git_dir)?;
    if let Some(full) = branch_ref {
        let common = said.next().ok_or_else(missing)?;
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

/// The refusal for `lock`, which Git makes while it changes what is beside it.
pub(super) fn git_locked(lock: &Path, tree: &Path, again: &str) -> CheckpointError {
    fail(
        "ws/recycle-git-locked",
        format!(
            "{} exists: a git is working in {} now, or one that stopped left it, so nothing more \
             was changed. If no git process is running there{}, it is stale: remove it, then \
             {again}",
            lock.display(),
            tree.display(),
            if cfg!(windows) {
                String::new()
            } else {
                format!(" (`ps`, `lsof {}`)", q(&lock.to_string_lossy()))
            }
        ),
    )
}

/// What makes a branch at `at` (nothing: at HEAD) in the worktree `tree`, as a
/// command; the name is the owner's to choose.
pub(super) fn branch_command(tree: &Path, at: &str) -> String {
    let tree = advice::quoted(&tree.to_string_lossy());
    let at = if at.is_empty() {
        String::new()
    } else {
        format!(" {at}")
    };
    if cfg!(windows) {
        // A `<placeholder>` is a redirection in PowerShell.
        advice::code(&format!("git -C {tree} branch NAME{at}"))
    } else {
        format!("`git -C {tree} branch <name>{at}`")
    }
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
    // A row is `tree` only when the two are provably one place: a path that
    // cannot be resolved (a worktree moved with a plain `mv`, or on a disk
    // not mounted) is elsewhere, never "here" because neither resolves
    // (review round 6, finding 5). Case is ignored when the repository says
    // its filesystem does (finding 7c).
    let mut ignorecase = None;
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p);
        } else if let Some(branch) = line.strip_prefix("branch ") {
            if !branch.eq_ignore_ascii_case(full) {
                continue;
            }
            // There a branch is one file, however its name is spelled.
            let ic = *ignorecase.get_or_insert_with(|| crate::git::ignorecase(common));
            if branch != full && !ic {
                continue;
            }
            let Some(p) = path else {
                return Some("(a worktree git lists without a path)".to_string());
            };
            // "Here" also needs the tree's own `.git` to be a registration of
            // this repository: a registration naming the path whose tree now
            // holds the owner's `git init` still has the branch checked out
            // (review round 8).
            let ours = crate::restore::git::registration_of(&tree.join(".git"), common).is_some();
            if !ours || !crate::restore::git::same_place(Path::new(p), tree, ic) {
                return Some(p.to_string());
            }
        }
    }
    None
}

/// Install `bytes` as `<admin>/index`, replacing the one there, the way git
/// does (`index.lock` made exclusively: a git running there wins), synced in
/// every mode: the index is what `git status` believes.
pub(super) fn replace_index(admin: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use checkpoint_fs::wait_limit;
    use std::io::Write as _;
    let lock = admin.join("index.lock");
    // waits: no, it makes a new file.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)?;
    checkpoint_fs::barriers::file();
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    // The lock is this run's own: one that stays would stop every later git
    // there, and `--continue`.
    let installed =
        written.and_then(|()| wait_limit::bounded(|| std::fs::rename(&lock, admin.join("index"))));
    if let Err(err) = installed {
        let _ = wait_limit::bounded(|| std::fs::remove_file(&lock));
        return Err(err);
    }
    sync_path(admin)
}

/// Flush the file or directory at `path`. A directory goes through the
/// platform's rooted authority (DESIGN B9: on Windows `File::open` cannot
/// open one, and NTFS flushes it only through a handle with write access);
/// so does a file on Windows, where a flush needs a write handle. A
/// directory the platform cannot flush is an error here: the caller
/// promised it durable.
pub(super) fn sync_path(path: &Path) -> std::io::Result<()> {
    let as_io = |e: CheckpointError| std::io::Error::other(e.message);
    if std::fs::symlink_metadata(path)?.is_dir() {
        let synced = PlatformRootedDir::open(path)
            .and_then(|dir| dir.sync_held_directory())
            .map_err(as_io)?;
        if !synced {
            return Err(std::io::Error::other(
                "this platform or volume cannot flush a directory",
            ));
        }
        return Ok(());
    }
    checkpoint_fs::barriers::file();
    #[cfg(windows)]
    {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(std::io::Error::other("not a file in a directory"));
        };
        let name = name
            .to_str()
            .ok_or_else(|| std::io::Error::other("not a UTF-8 name"))?;
        PlatformRootedDir::open(parent)
            .and_then(|dir| dir.open_regular_file_write(name))
            .map_err(as_io)?
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?
            .sync_all()
    }
    #[cfg(not(windows))]
    // waits: no, not Windows.
    std::fs::File::open(path)?.sync_all()
}

// ---------------------------------------------------------------------
// Execute, resume, abandon
// ---------------------------------------------------------------------

pub(super) fn new_records(plan: &RecyclePlan) -> Result<(Record, RecycleInfo), CheckpointError> {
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
            register: None,
            tree_synced: None,
            boot_id: None,
            tree_verified_at: None,
            store: Some(crate::create::real_store(&plan.source.request.store)),
        }),
        recycle: None,
        recycled_from: Some(RecycledFrom {
            workspace_id: plan.old.workspace_id.clone(),
            name: plan.old.name.clone(),
            op: op.clone(),
        }),
        store: Some(crate::create::real_store(&request.store)),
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
        rewritten: Vec::new(),
    };
    Ok((new, info))
}

/// The checkout manifest (git's modes under this umask) of `checkpoint`.
pub(super) fn checkout_manifest(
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

#[cfg(test)]
mod barrier_pool_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A low open-file limit means fewer threads, never none and never more
    /// than the limit can hold (review of d027d844, finding 4).
    #[test]
    fn the_open_file_limit_bounds_the_threads() {
        assert_eq!(barrier_threads_for(None), BARRIER_THREADS);
        assert_eq!(barrier_threads_for(Some(1 << 20)), BARRIER_THREADS);
        assert_eq!(barrier_threads_for(Some(1024)), BARRIER_THREADS);
        assert_eq!(barrier_threads_for(Some(128)), 16);
        assert_eq!(barrier_threads_for(Some(64)), 1);
        assert_eq!(barrier_threads_for(Some(0)), 1);
        for nofile in [70, 100, 128, 200, 256, 300] {
            let threads = barrier_threads_for(Some(nofile)) as u64;
            assert!(
                threads * FILES_PER_THREAD + FILES_KEPT <= nofile.max(68),
                "{nofile}"
            );
        }
    }

    /// Every item is done once, whatever the number of threads.
    #[test]
    fn every_item_is_done_once() {
        for threads in [1, 2, 7, 64] {
            let items: Vec<usize> = (0..500).collect();
            let done: Vec<AtomicUsize> = (0..500).map(|_| AtomicUsize::new(0)).collect();
            in_parallel_on(threads, &items, |i| {
                done[*i].fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
            assert!(
                done.iter().all(|d| d.load(Ordering::SeqCst) == 1),
                "{threads}"
            );
        }
    }

    /// A failure is returned, after every call that began has ended; the
    /// items after it are not reported as done.
    #[test]
    fn a_failure_is_returned_and_nothing_is_passed_over_silently() {
        for threads in [1, 4, 64] {
            let items: Vec<usize> = (0..300).collect();
            let running = AtomicUsize::new(0);
            let err = in_parallel_on(threads, &items, |i| {
                running.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_micros(50));
                running.fetch_sub(1, Ordering::SeqCst);
                if *i == 150 {
                    return Err(fail("ws/recycle-not-durable", "no"));
                }
                Ok(())
            })
            .unwrap_err();
            assert_eq!(err.code, "ws/recycle-not-durable", "{threads}");
            assert_eq!(running.load(Ordering::SeqCst), 0, "{threads}");
        }
    }
}

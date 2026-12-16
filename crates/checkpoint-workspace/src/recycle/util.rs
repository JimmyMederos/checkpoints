//! Free helpers the recycle steps share.

use super::*;

/// The rescue a recycled record keeps, in the shape `ws restore` reads.
pub(super) fn reclaim_info(info: &RecycleInfo, store: &Path, now: &str, path: &str) -> ReclaimInfo {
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
        streams: None,
        due_at: None,
        git: info.git.clone(),
        rescue_checkpoints: info.rescue_checkpoints.clone(),
        parent_identity: info.parent_identity.clone(),
        inside_workspace: None,
    }
}

/// `files/...` of the staging container, depth first: (path, is a dir).
pub(super) fn list_files(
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

/// fsync the directory holding each of `paths` (and the root).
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
    for dir in dirs {
        // A directory the clearing removed is gone: nothing to sync there.
        if dir.is_empty()
            || tree
                .metadata(&dir)?
                .is_some_and(|m| m.kind == EntryKind::Dir)
        {
            sync_directory(tree, &dir)?;
        }
    }
    Ok(())
}

pub(super) fn same_entry(old: &ManifestEntry, new: &ManifestEntry) -> bool {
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
pub(super) fn single_link(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink() || m.nlink() <= 1)
}

#[cfg(not(unix))]
pub(super) fn single_link(_path: &Path) -> bool {
    true
}

#[cfg(unix)]
pub(super) fn entry_stat(meta: &std::fs::Metadata) -> index::EntryStat {
    index::EntryStat::of(meta)
}

/// No index is written off Unix (every `ws` verb refuses there).
#[cfg(not(unix))]
pub(super) fn entry_stat(_meta: &std::fs::Metadata) -> index::EntryStat {
    index::EntryStat::default()
}

#[cfg(unix)]
pub(super) fn same_inode(
    meta: &std::fs::Metadata,
    ino: u128,
    size: u64,
    mtime: i128,
    ctime: i128,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    u128::from(meta.ino()) == ino
        && meta.size() == size
        && i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()) == mtime
        && i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()) == ctime
}

#[cfg(not(unix))]
pub(super) fn same_inode(
    _meta: &std::fs::Metadata,
    _ino: u128,
    _size: u64,
    _mtime: i128,
    _ctime: i128,
) -> bool {
    false
}

/// The file at `path` holds `entry`'s bytes and permission bits, and did not
/// change while it was read (the same stat before and after).
pub(super) fn content_is(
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
                Some(u128::from(before.ino())),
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
    // A row is `tree` only when the two are provably one place: a path that
    // cannot be resolved (a worktree moved with a plain `mv`, or on a disk
    // not mounted) is elsewhere, never "here" because neither resolves
    // (review round 6, finding 5). Case is ignored when the repository says
    // its filesystem does (finding 7c).
    let mut ignorecase = None;
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p);
        } else if line.strip_prefix("branch ") == Some(full) {
            let Some(p) = path else {
                return Some("(a worktree git lists without a path)".to_string());
            };
            let ic = *ignorecase.get_or_insert_with(|| crate::git::ignorecase(common));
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
    use std::io::Write as _;
    let lock = admin.join("index.lock");
    // waits: no, `ws new --recycle` is refused on Windows.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = written {
        // waits: no, `ws new --recycle` is refused on Windows.
        let _ = std::fs::remove_file(&lock);
        return Err(err);
    }
    // waits: no, `ws new --recycle` is refused on Windows.
    std::fs::rename(&lock, admin.join("index"))?;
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

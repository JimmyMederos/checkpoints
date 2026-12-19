use super::*;

#[cfg(target_os = "macos")]
use checkpoint_fs::{apfs::ApfsNamePolicy, PlatformRootedDir};

pub(super) struct Tree<'a> {
    path: &'a Path,
    #[cfg(target_os = "macos")]
    pub(super) root: PlatformRootedDir,
    #[cfg(target_os = "macos")]
    pub(super) policy: ApfsNamePolicy,
}

impl<'a> Tree<'a> {
    pub(super) fn open(path: &'a Path) -> Result<Self, CheckpointError> {
        #[cfg(target_os = "macos")]
        {
            let (root, policy) = crate::darwin::open_apfs(path, "the workspace")?;
            Ok(Self { path, root, policy })
        }
        #[cfg(not(target_os = "macos"))]
        Ok(Self { path })
    }

    pub(super) fn path(&self) -> &Path {
        self.path
    }

    /// git's settings for this tree: on macOS the volume's case rule, which
    /// `ws new` checked it out with, whatever the Git directory's volume says.
    pub(super) fn git_config(&self) -> &'static [&'static str] {
        #[cfg(target_os = "macos")]
        let config: &[&str] = if self.policy.folds_case() {
            &["core.ignoreCase=true"]
        } else {
            &["core.ignoreCase=false"]
        };
        #[cfg(not(target_os = "macos"))]
        let config: &[&str] = &[];
        config
    }

    pub(super) fn file(&self, rel: &str, write: bool) -> Result<Option<std::fs::File>, String> {
        #[cfg(target_os = "macos")]
        {
            debug_assert!(!write);
            self.root
                .open_regular_file(rel)
                .map_err(|err| err.to_string())
        }
        #[cfg(not(target_os = "macos"))]
        checkpoint_fs::open_regular_nofollow(&self.path.join(rel), write)
            .map_err(|err| err.to_string())
    }

    pub(super) fn is_regular(&self, rel: &str) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            self.root
                .metadata(rel)
                .map(|entry| entry.is_some_and(|meta| meta.kind == checkpoint_fs::EntryKind::File))
                .map_err(|err| err.to_string())
        }
        #[cfg(not(target_os = "macos"))]
        match std::fs::symlink_metadata(self.path.join(rel)) {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.to_string()),
        }
    }

    pub(super) fn still_matches(&self, checked: &Checked) -> bool {
        self.file(&checked.path, false)
            .ok()
            .flatten()
            .and_then(|file| handle_identity(&file).ok())
            .as_ref()
            == Some(&checked.identity)
    }

    #[cfg(target_os = "macos")]
    fn dir(&self, path: &str) -> Result<PlatformRootedDir, CheckpointError> {
        let mut dir = self.root.try_clone()?;
        if !path.is_empty() {
            for part in checkpoint_fs::validate_rel_path(path)? {
                dir = dir.open_child_root_no_xdev(&part)?;
            }
        }
        Ok(dir)
    }
}

/// A directory's identity: device and inode on Unix (where directories are
/// synced); nothing on Windows, where `ws verify` does not flush directories
/// yet and whose file identities do not depend on the path.
#[cfg(not(target_os = "macos"))]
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

#[cfg(target_os = "macos")]
fn dir_identity(dir: &PlatformRootedDir) -> Vec<i128> {
    let id = dir.identity();
    // A macOS inode number is 64 bits, so it always fits.
    vec![
        i128::from(id.device),
        i128::try_from(id.inode).unwrap_or(i128::MIN),
    ]
}

/// Every directory holding one of `paths` (`""` is the root), with its
/// identity now; `None` when one is not a directory (a link put in its
/// place, say): the tree changed.
pub(super) fn directories(tree: &Tree<'_>, paths: &[&str]) -> Option<BTreeMap<String, Vec<i128>>> {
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
            #[cfg(target_os = "macos")]
            let identity = dir_identity(&tree.dir(dir).ok()?);
            #[cfg(not(target_os = "macos"))]
            let identity = dir_identity(&std::fs::symlink_metadata(tree.path.join(dir)).ok()?)?;
            Some((dir.to_string(), identity))
        })
        .collect()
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

/// Why the directory barrier failed. It runs on a handle already at the
/// directory, so the error's own path is empty and [`not_durable`] names the
/// directory instead. The errno code and any cause the error carries stay.
#[cfg(target_os = "macos")]
fn barrier_failure(err: &CheckpointError) -> String {
    if err.kind != checkpoint_format::ErrorKind::Io {
        return err.to_string();
    }
    match err.detail.get("cause").and_then(|cause| cause.as_str()) {
        Some(cause) => format!("{}: the directory sync failed: {cause}", err.code),
        None => format!("{}: the directory sync failed", err.code),
    }
}

/// Make the bytes of every checked file durable, a few at a time, with
/// writeback started for all of them first. Never a filesystem-wide sync.
/// Plain opens that do not follow a link in the last component, not the
/// rooted walk (which refuses names git tracks fine on Linux, a `:` in a
/// component), each bound to what was checked: the handle's own identity must be the checked file's, or the
/// path leads elsewhere now and `None` says the tree changed.
pub(super) fn sync_files(
    tree: &Tree<'_>,
    record: &Record,
    files: &[Checked],
) -> Result<Option<u64>, CheckpointError> {
    const THREADS: usize = 8;
    let open = |checked: &Checked| -> Result<Option<std::fs::File>, CheckpointError> {
        let rel = checked.path.as_str();
        // Windows flushes a file only through a handle that may write.
        let Some(file) = tree
            .file(rel, cfg!(windows))
            .map_err(|why| not_durable(record, rel, why))?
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
                    Some(file) => {
                        #[cfg(target_os = "macos")]
                        let flushed = checkpoint_fs::sync_regular_file(&file);
                        #[cfg(not(target_os = "macos"))]
                        let flushed = {
                            checkpoint_fs::barriers::file();
                            file.sync_data()
                        };
                        flushed
                            .map(|()| true)
                            .map_err(|e| not_durable(record, &checked.path, e.to_string()))
                    }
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
/// on Windows `ws verify` does not flush directories yet.
pub(super) fn sync_directories(
    tree: &Tree<'_>,
    record: &Record,
    dirs: &BTreeMap<String, Vec<i128>>,
) -> Result<bool, CheckpointError> {
    if !cfg!(unix) {
        return Ok(true);
    }
    let dirs = dirs.iter();
    // On APFS, flush children before their parents.
    #[cfg(target_os = "macos")]
    let dirs = dirs.rev();
    for (dir, expected) in dirs {
        let shown = if dir.is_empty() { "." } else { dir.as_str() };
        #[cfg(target_os = "macos")]
        {
            let handle = tree
                .dir(dir)
                .map_err(|err| not_durable(record, shown, err.to_string()))?;
            if &dir_identity(&handle) != expected {
                return Ok(false);
            }
            if !handle
                .sync_directory("")
                .map_err(|err| not_durable(record, shown, barrier_failure(&err)))?
            {
                return Err(not_durable(
                    record,
                    shown,
                    "the directory barrier is unavailable".into(),
                ));
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            #[cfg(unix)]
            let opened = checkpoint_fs::open_directory_nofollow(&tree.path.join(dir));
            #[cfg(not(unix))]
            // waits: no, never made: this returned at once on Windows.
            let opened = std::fs::File::open(tree.path.join(dir)).map(Some);
            let Some(handle) = opened.map_err(|e| not_durable(record, shown, e.to_string()))?
            else {
                return Ok(false);
            };
            let meta = handle
                .metadata()
                .map_err(|e| not_durable(record, shown, e.to_string()))?;
            if dir_identity(&meta).as_ref() != Some(expected) {
                return Ok(false);
            }
            checkpoint_fs::barriers::directory();
            handle
                .sync_all()
                .map_err(|e| not_durable(record, shown, e.to_string()))?;
        }
    }
    Ok(true)
}

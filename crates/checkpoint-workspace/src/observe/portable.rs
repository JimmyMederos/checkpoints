//! The portable measurement of ignored paths: `std::fs`, many threads.
//! Windows walks held handles instead (`windows.rs`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use checkpoint_capture::stat_cache::default_threads;
use checkpoint_capture::walk::PrunedRow;
use checkpoint_format::os_code;
use checkpoint_fs::EntryKind;

use super::{
    is_aside_name, is_metadata_name, looks_like_bare_repo, looks_like_store, CannotTell,
    IgnoredRoot, Measured,
};

/// One directory still to be counted.
struct Job {
    root_index: usize,
    abs: PathBuf,
    rel: String,
}

struct Shared {
    stack: Mutex<Vec<Job>>,
    /// Directories queued or being scanned; zero means the work is done.
    pending: AtomicUsize,
    files: Vec<AtomicU64>,
    bytes: Vec<AtomicU64>,
    errors: Mutex<Vec<CannotTell>>,
    /// Protected metadata met beneath an ignored root.
    metadata: Mutex<Vec<String>>,
    /// The mount points beneath the tree, from the kernel's table: never
    /// entered or counted.
    mount_points: HashSet<String>,
    /// The ones met (a subset of `mount_points`).
    mounts_met: Mutex<Vec<String>>,
    /// Private aside names met beneath an ignored root.
    aside: Mutex<Vec<String>>,
    /// Read each file's size (one `stat` per file), or count names only.
    sizes: bool,
}

impl Shared {
    fn fail(&self, path: String, err: &std::io::Error) {
        self.errors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(CannotTell {
                path,
                code: os_code(err),
            });
    }

    fn push(&self, job: Job) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        self.stack
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(job);
    }
}

fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    path.extend(rel.split('/'));
    path
}

/// Count files and bytes beneath each pruned path, and note any protected
/// metadata beneath them. Without `sizes` the files are counted from the
/// directory listings alone (no `stat` of each file, whose inode a cold
/// cache must read from the disk) and every byte count is zero; every name,
/// and so every metadata, aside and mount finding, is the same.
pub(super) fn measure_ignored(root: &Path, pruned: &[PrunedRow], sizes: bool) -> Measured {
    // A table that cannot be read leaves nothing to skip; the walk has
    // already reported the unreadable table, so this stays a plain count.
    let mount_points: HashSet<String> = checkpoint_fs::mounts::nested_mounts(root)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut mounts_met: Vec<String> = Vec::new();
    let mut roots: Vec<IgnoredRoot> = pruned
        .iter()
        .map(|row| IgnoredRoot {
            path: row.path.clone(),
            files: 0,
            bytes: 0,
        })
        .collect();
    let mut cannot_tell = Vec::new();
    let mut dirs = Vec::new();
    for (index, row) in pruned.iter().enumerate() {
        if mount_points.contains(&row.path) {
            mounts_met.push(row.path.clone());
            continue;
        }
        let abs = join_rel(root, &row.path);
        // The walk saw a directory (or could not say): lstat decides, and an
        // ignored symlink is counted as the link, never followed.
        if row.kind == EntryKind::Dir {
            dirs.push(Job {
                root_index: index,
                abs,
                rel: row.path.clone(),
            });
            continue;
        }
        match std::fs::symlink_metadata(&abs) {
            Ok(meta) if meta.is_dir() => dirs.push(Job {
                root_index: index,
                abs,
                rel: row.path.clone(),
            }),
            Ok(meta) => {
                roots[index].files = 1;
                roots[index].bytes = if sizes && meta.is_file() {
                    meta.len()
                } else {
                    0
                };
            }
            Err(err) => cannot_tell.push(CannotTell {
                path: row.path.clone(),
                code: os_code(&err),
            }),
        }
    }
    if dirs.is_empty() {
        return Measured {
            roots,
            cannot_tell,
            metadata: Vec::new(),
            mounts: mounts_met,
            aside: Vec::new(),
        };
    }

    let shared = Shared {
        stack: Mutex::new(Vec::new()),
        pending: AtomicUsize::new(0),
        files: roots.iter().map(|_| AtomicU64::new(0)).collect(),
        bytes: roots.iter().map(|_| AtomicU64::new(0)).collect(),
        errors: Mutex::new(Vec::new()),
        metadata: Mutex::new(Vec::new()),
        mount_points,
        mounts_met: Mutex::new(mounts_met),
        aside: Mutex::new(Vec::new()),
        sizes,
    };
    for job in dirs {
        shared.push(job);
    }
    // The pool is sized for the machine, not the job list: one huge
    // `target/` is a single job at first and fans out as it is read.
    std::thread::scope(|scope| {
        for _ in 0..default_threads() {
            scope.spawn(|| worker(&shared));
        }
    });
    for (index, root) in roots.iter_mut().enumerate() {
        root.files += shared.files[index].load(Ordering::Acquire);
        root.bytes = root
            .bytes
            .saturating_add(shared.bytes[index].load(Ordering::Acquire));
    }
    cannot_tell.extend(
        shared
            .errors
            .into_inner()
            .unwrap_or_else(|p| p.into_inner()),
    );
    let mut metadata = shared
        .metadata
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());
    metadata.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(a, b));
    metadata.dedup();
    let mounts = shared
        .mounts_met
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());
    let mut aside = shared.aside.into_inner().unwrap_or_else(|p| p.into_inner());
    aside.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(a, b));
    Measured {
        roots,
        cannot_tell,
        metadata,
        mounts,
        aside,
    }
}

fn worker(shared: &Shared) {
    loop {
        let job = shared.stack.lock().unwrap_or_else(|p| p.into_inner()).pop();
        let Some(job) = job else {
            if shared.pending.load(Ordering::Acquire) == 0 {
                return;
            }
            std::thread::sleep(Duration::from_micros(100));
            continue;
        };
        scan_dir(shared, &job);
        shared.pending.fetch_sub(1, Ordering::AcqRel);
    }
}

fn scan_dir(shared: &Shared, job: &Job) {
    let listing = match std::fs::read_dir(&job.abs) {
        Ok(listing) => listing,
        Err(err) => return shared.fail(job.rel.clone(), &err),
    };
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    let mut names: Vec<(String, bool)> = Vec::new();
    for entry in listing {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                shared.fail(job.rel.clone(), &err);
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{}/{name}", job.rel);
        // Another filesystem's data: named, never entered, never counted.
        if !shared.mount_points.is_empty() && shared.mount_points.contains(&rel) {
            shared
                .mounts_met
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(rel);
            continue;
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(err) => {
                shared.fail(rel, &err);
                continue;
            }
        };
        if is_aside_name(&name) {
            shared
                .aside
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(rel.clone());
        }
        if is_metadata_name(&name) {
            shared
                .metadata
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(rel.clone());
        }
        names.push((name, kind.is_dir()));
        if kind.is_dir() {
            shared.push(Job {
                root_index: job.root_index,
                abs: entry.path(),
                rel,
            });
            continue;
        }
        files += 1;
        if shared.sizes && kind.is_file() {
            match entry.metadata() {
                Ok(meta) => bytes = bytes.saturating_add(meta.len()),
                Err(err) => shared.fail(rel, &err),
            }
        }
    }
    let entries = || names.iter().map(|(name, is_dir)| (name.as_str(), *is_dir));
    if looks_like_store(entries()) || looks_like_bare_repo(entries()) {
        shared
            .metadata
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(job.rel.clone());
    }
    shared.files[job.root_index].fetch_add(files, Ordering::AcqRel);
    shared.bytes[job.root_index].fetch_add(bytes, Ordering::AcqRel);
}

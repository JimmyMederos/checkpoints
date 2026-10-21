//! Looking at the tree: the shared capture walk, plus an honest account of
//! what the walk deliberately does not enter.
//!
//! The walk is [`checkpoint_capture::observe_tree`], the one `save` and
//! `diff` use, so "what is project data" can never drift from "what a save
//! would capture": same boundary-before-ignore order, same `.ckptignore`
//! matcher, same budgets, links recorded as links and never followed.
//!
//! The walk stops at an ignored directory without listing it, which is what
//! makes it fast on a tree with a 10 GiB `target/`. A status still has to
//! say how big the ignored content is ("reclaim frees this much"), so each
//! outermost ignored path is then measured here, by a bounded pool of
//! threads. That measurement only counts: it reads no file content,
//! `read_dir`/`DirEntry::file_type` do not follow links, and a failure to
//! read any directory beneath is reported as `cannot_tell` for that path
//! rather than skipped. It uses ordinary path-based calls rather than the
//! rooted authority because it takes no action and shares no result with
//! anything that does; the same reasoning keeps the stat cache's probe
//! path-based.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use checkpoint_capture::stat_cache::default_threads;
use checkpoint_capture::walk::{observe_tree, ObserveOptions, PrunedRow, WalkBudgets};
use checkpoint_capture::{WalkEntryKind, WalkedEntry};
use checkpoint_format::{os_code, CheckpointError};
use checkpoint_fs::{EntryKind, PlatformRootedDir};

use crate::classify::{CannotTell, IgnoredRoot, Policy, TreeFile, EXTRA_PROTECTED_NAMES};

/// Everything one look at the tree found.
#[derive(Debug, Clone, Default)]
pub struct Walked {
    /// Readable, non-ignored, non-protected files and links, sorted by
    /// path: exactly the entries a save would capture.
    pub entries: Vec<WalkedEntry>,
    /// Outermost ignored paths with their measured file count and bytes.
    pub ignored_roots: Vec<IgnoredRoot>,
    /// Outermost protected paths (`.git`, `.jj`, `.sl`, the store).
    pub protected: Vec<String>,
    /// Paths that could not be read, named or classified.
    pub cannot_tell: Vec<CannotTell>,
    /// Mount points the walk did not enter (relative, sorted): another
    /// filesystem's data, shown in the tree but not part of it.
    pub mounts: Vec<String>,
}

impl Walked {
    /// The entries as classifier input.
    pub fn files(&self) -> Vec<TreeFile> {
        self.entries
            .iter()
            .map(|entry| TreeFile {
                path: entry.path.clone(),
                bytes: match entry.kind {
                    WalkEntryKind::File { size, .. } => size,
                    WalkEntryKind::Link { .. } => 0,
                },
            })
            .collect()
    }
}

/// Walk the tree under `policy` and measure what the walk pruned.
///
/// Typed refusals: the walk's budget refusals (`files/walk-budget-exceeded`),
/// which mean no honest totals exist. Unreadable paths are not refusals; they
/// come back in [`Walked::cannot_tell`].
pub fn observe(
    rooted: &PlatformRootedDir,
    root: &Path,
    policy: &Policy,
) -> Result<Walked, CheckpointError> {
    observe_inner(rooted, Some(root), policy)
}

/// [`observe`] without measuring what the walk pruned: the files a save
/// would capture, and what could not be read, which is all a verification
/// needs. Ignored roots are listed with zero counts.
pub fn observe_files(
    rooted: &PlatformRootedDir,
    policy: &Policy,
) -> Result<Walked, CheckpointError> {
    observe_inner(rooted, None, policy)
}

fn observe_inner(
    rooted: &PlatformRootedDir,
    measure_under: Option<&Path>,
    policy: &Policy,
) -> Result<Walked, CheckpointError> {
    let observed = observe_tree(
        rooted,
        &policy.boundary,
        &policy.ignore,
        WalkBudgets::default(),
        ObserveOptions {
            extra_protected_names: &EXTRA_PROTECTED_NAMES,
        },
    )?;
    let (ignored_roots, mut cannot_tell) = match measure_under {
        Some(root) => measure_ignored(root, &observed.ignored),
        None => (
            observed
                .ignored
                .iter()
                .map(|row| IgnoredRoot {
                    path: row.path.clone(),
                    files: 0,
                    bytes: 0,
                })
                .collect(),
            Vec::new(),
        ),
    };
    cannot_tell.extend(observed.unreadable.into_iter().map(|row| CannotTell {
        path: row.path,
        code: row.code,
    }));
    // A fifo, socket or device can be neither read nor rescued: named, not
    // skipped.
    cannot_tell.extend(observed.walk.skipped.into_iter().map(|row| CannotTell {
        path: row.path,
        code: row.kind,
    }));
    Ok(Walked {
        entries: observed.walk.entries,
        ignored_roots,
        protected: observed.protected,
        cannot_tell,
        mounts: observed.walk.mounts,
    })
}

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

/// Count files and bytes beneath each pruned path.
fn measure_ignored(root: &Path, pruned: &[PrunedRow]) -> (Vec<IgnoredRoot>, Vec<CannotTell>) {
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
                roots[index].bytes = if meta.is_file() { meta.len() } else { 0 };
            }
            Err(err) => cannot_tell.push(CannotTell {
                path: row.path.clone(),
                code: os_code(&err),
            }),
        }
    }
    if dirs.is_empty() {
        return (roots, cannot_tell);
    }

    let shared = Shared {
        stack: Mutex::new(Vec::new()),
        pending: AtomicUsize::new(0),
        files: roots.iter().map(|_| AtomicU64::new(0)).collect(),
        bytes: roots.iter().map(|_| AtomicU64::new(0)).collect(),
        errors: Mutex::new(Vec::new()),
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
    (roots, cannot_tell)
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
    for entry in listing {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                shared.fail(job.rel.clone(), &err);
                continue;
            }
        };
        let rel = format!("{}/{}", job.rel, entry.file_name().to_string_lossy());
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(err) => {
                shared.fail(rel, &err);
                continue;
            }
        };
        if kind.is_dir() {
            shared.push(Job {
                root_index: job.root_index,
                abs: entry.path(),
                rel,
            });
            continue;
        }
        files += 1;
        if kind.is_file() {
            match entry.metadata() {
                Ok(meta) => bytes = bytes.saturating_add(meta.len()),
                Err(err) => shared.fail(rel, &err),
            }
        }
    }
    shared.files[job.root_index].fetch_add(files, Ordering::AcqRel);
    shared.bytes[job.root_index].fetch_add(bytes, Ordering::AcqRel);
}

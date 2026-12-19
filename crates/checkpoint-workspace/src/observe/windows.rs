//! Measure ignored paths on Windows through the rooted handle walk.
//!
//! `std::fs` resolves a path string again for every directory and file it
//! looks at. On Windows that path goes through Win32 name rules: a name
//! such as `CON` or `notes.` (trailing dot) is turned into another name or a
//! device, so its size was wrong or unreadable, and a bind link (Windows 11
//! 24H2) was walked into, counting another directory's bytes as the tree's
//! (HAZARDS W29). Here every name is opened relative to its held parent
//! (`walk_open_listed_dir`, `walk_listed_metadata`): native names are taken
//! as listed, and a bind link is refused by the backend (`fs/mount-boundary`)
//! and reported with the mounts, never entered or counted.

use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use checkpoint_capture::stat_cache::default_threads;
use checkpoint_fs::{ByteBudget, EntryKind, PlatformDir, PlatformRootedDir};

use super::{
    is_aside_name, is_metadata_name, looks_like_bare_repo, looks_like_store, CannotTell,
    IgnoredRoot, Measured, PrunedRow,
};

/// One directory still to be counted, held open.
struct Job {
    root_index: usize,
    dir: PlatformDir,
    rel: String,
}

struct Shared<'a> {
    rooted: &'a PlatformRootedDir,
    stack: Mutex<Vec<Job>>,
    /// Directories queued or being scanned; zero means the work is done.
    pending: AtomicUsize,
    files: Vec<AtomicU64>,
    bytes: Vec<AtomicU64>,
    errors: Mutex<Vec<CannotTell>>,
    metadata: Mutex<Vec<String>>,
    mounts: Mutex<Vec<String>>,
    aside: Mutex<Vec<String>>,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shared<'_> {
    fn fail(&self, path: String, code: &str) {
        locked(&self.errors).push(CannotTell {
            path,
            code: code.to_string(),
        });
    }

    /// A refused crossing is a mount (named, not counted); anything else
    /// could not be measured.
    fn refused(&self, path: String, code: &str) {
        if code == "fs/mount-boundary" {
            locked(&self.mounts).push(path);
        } else {
            self.fail(path, code);
        }
    }

    fn push(&self, job: Job) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        locked(&self.stack).push(job);
    }
}

/// What the walk found at one pruned path.
enum Resolved {
    Dir(PlatformDir),
    Leaf { bytes: u64 },
    Gone,
}

/// Open the pruned path `rel` one held component at a time.
fn resolve(
    rooted: &PlatformRootedDir,
    rel: &str,
) -> Result<Resolved, checkpoint_format::CheckpointError> {
    let mut dir = rooted.walk_root()?;
    let mut parts = rel.split('/').peekable();
    let mut end = 0;
    while let Some(name) = parts.next() {
        end += name.len() + usize::from(end > 0);
        let here = &rel[..end];
        if parts.peek().is_some() {
            match rooted.walk_open_listed_dir(&dir, name, here)? {
                Some(child) => dir = child,
                None => return Ok(Resolved::Gone),
            }
            continue;
        }
        let Some(meta) = rooted.walk_listed_metadata(&dir, name, here)? else {
            return Ok(Resolved::Gone);
        };
        return Ok(match meta.kind {
            EntryKind::Dir => match rooted.walk_open_listed_dir(&dir, name, here)? {
                Some(child) => Resolved::Dir(child),
                None => Resolved::Gone,
            },
            EntryKind::File => Resolved::Leaf { bytes: meta.len },
            _ => Resolved::Leaf { bytes: 0 },
        });
    }
    Ok(Resolved::Gone)
}

/// Count files and bytes beneath each pruned path of the tree at `root`,
/// and note any protected metadata, aside names and bind links beneath them.
/// The sizes come with the listing here, so they are always measured.
pub(super) fn measure_ignored(root: &Path, pruned: &[PrunedRow], _sizes: bool) -> Measured {
    let mut roots: Vec<IgnoredRoot> = pruned
        .iter()
        .map(|row| IgnoredRoot {
            path: row.path.clone(),
            files: 0,
            bytes: 0,
        })
        .collect();
    if pruned.is_empty() {
        return Measured::default();
    }
    let rooted = match PlatformRootedDir::open(root) {
        Ok(rooted) => rooted,
        Err(err) => {
            return Measured {
                roots,
                cannot_tell: vec![CannotTell {
                    path: ".".into(),
                    code: err.code.into(),
                }],
                ..Measured::default()
            }
        }
    };
    let shared = Shared {
        rooted: &rooted,
        stack: Mutex::new(Vec::new()),
        pending: AtomicUsize::new(0),
        files: roots.iter().map(|_| AtomicU64::new(0)).collect(),
        bytes: roots.iter().map(|_| AtomicU64::new(0)).collect(),
        errors: Mutex::new(Vec::new()),
        metadata: Mutex::new(Vec::new()),
        mounts: Mutex::new(Vec::new()),
        aside: Mutex::new(Vec::new()),
    };
    for (index, row) in pruned.iter().enumerate() {
        match resolve(&rooted, &row.path) {
            Ok(Resolved::Dir(dir)) => shared.push(Job {
                root_index: index,
                dir,
                rel: row.path.clone(),
            }),
            Ok(Resolved::Leaf { bytes }) => {
                roots[index].files = 1;
                roots[index].bytes = bytes;
            }
            Ok(Resolved::Gone) => {}
            Err(err) => shared.refused(row.path.clone(), err.code),
        }
    }
    if shared.pending.load(Ordering::Acquire) > 0 {
        std::thread::scope(|scope| {
            for _ in 0..default_threads() {
                scope.spawn(|| worker(&shared));
            }
        });
    }
    for (index, root) in roots.iter_mut().enumerate() {
        root.files += shared.files[index].load(Ordering::Acquire);
        root.bytes = root
            .bytes
            .saturating_add(shared.bytes[index].load(Ordering::Acquire));
    }
    let by_path = |a: &String, b: &String| checkpoint_capture::utf16_code_unit_cmp(a, b);
    let mut metadata = shared
        .metadata
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());
    metadata.sort_by(by_path);
    metadata.dedup();
    let mut mounts = shared
        .mounts
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());
    mounts.sort_by(by_path);
    let mut aside = shared.aside.into_inner().unwrap_or_else(|p| p.into_inner());
    aside.sort_by(by_path);
    Measured {
        roots,
        cannot_tell: shared
            .errors
            .into_inner()
            .unwrap_or_else(|p| p.into_inner()),
        metadata,
        mounts,
        aside,
    }
}

fn worker(shared: &Shared<'_>) {
    loop {
        let job = locked(&shared.stack).pop();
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

fn scan_dir(shared: &Shared<'_>, job: &Job) {
    let rooted = shared.rooted;
    let budget = ByteBudget {
        role: "ignored-dir-entries",
        bytes: u64::from(u32::MAX),
    };
    let listing = match rooted.walk_list(&job.dir, &job.rel, budget) {
        Ok(listing) => listing,
        Err(err) => return shared.fail(job.rel.clone(), err.code),
    };
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    let mut names: Vec<(String, bool)> = Vec::new();
    for info in listing {
        let Some(name) = info.name.to_str() else {
            shared.fail(
                format!("{}/{}", job.rel, info.name.to_string_lossy()),
                "invalid-name",
            );
            continue;
        };
        let rel = format!("{}/{name}", job.rel);
        let is_dir = info.kind == EntryKind::Dir;
        // From the listing, before any open: a name that cannot be opened
        // (an unreadable `ckpt-aside-…`) is still reported.
        if is_aside_name(name) {
            locked(&shared.aside).push(rel.clone());
        }
        if is_metadata_name(name) {
            locked(&shared.metadata).push(rel.clone());
        }
        names.push((name.to_string(), is_dir));
        if is_dir {
            match rooted.walk_open_listed_dir(&job.dir, name, &rel) {
                Ok(Some(dir)) => shared.push(Job {
                    root_index: job.root_index,
                    dir,
                    rel: rel.clone(),
                }),
                Ok(None) => continue,
                Err(err) => {
                    shared.refused(rel, err.code);
                    continue;
                }
            }
        } else if info.kind == EntryKind::File {
            // Through the held directory: the backend refuses a file bind
            // link here, so its backing file's size is never counted.
            match rooted.walk_listed_metadata(&job.dir, name, &rel) {
                Ok(Some(meta)) => {
                    files += 1;
                    bytes = bytes.saturating_add(meta.len);
                }
                Ok(None) => continue,
                Err(err) => {
                    shared.refused(rel, err.code);
                    continue;
                }
            }
        } else {
            // A link (any reparse point) counts as one entry and no bytes.
            files += 1;
        }
    }
    let entries = || names.iter().map(|(name, is_dir)| (name.as_str(), *is_dir));
    if looks_like_store(entries()) || looks_like_bare_repo(entries()) {
        locked(&shared.metadata).push(job.rel.clone());
    }
    shared.files[job.root_index].fetch_add(files, Ordering::AcqRel);
    shared.bytes[job.root_index].fetch_add(bytes, Ordering::AcqRel);
}

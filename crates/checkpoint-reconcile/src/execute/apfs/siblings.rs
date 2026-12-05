//! Per-pass APFS directory snapshots. Keep a snapshot only while the
//! current directory handle reports the same identity and change times.

use std::collections::HashMap;
use std::sync::Mutex;

use checkpoint_format::CheckpointError;
use checkpoint_fs::apfs::ApfsNamePolicy;
use checkpoint_fs::backend::StatFacts;
use checkpoint_fs::{EntryKind, PlatformDir, PlatformRootedDir};

use crate::apfs::{join, unproven, Names};

use super::{index_directory, list, LIST_BUDGET};

#[derive(Default)]
pub(super) struct Siblings {
    directories: Mutex<HashMap<String, Snapshot>>,
    #[cfg(test)]
    scans: std::sync::atomic::AtomicUsize,
}

struct Snapshot {
    stamp: StatFacts,
    names: Names,
}

fn stamp(
    root: &PlatformRootedDir,
    dir: &PlatformDir,
    parent: &str,
) -> Result<Option<StatFacts>, CheckpointError> {
    let meta = root
        .walk_metadata(dir, ".", parent)?
        .filter(|meta| meta.kind == EntryKind::Dir)
        .ok_or_else(|| unproven(parent))?;
    Ok(meta.facts.filter(|facts| {
        facts.device.is_some() && facts.inode.is_some() && facts.ctime_ns.is_some()
    }))
}

fn is_listed(
    names: &Names,
    policy: ApfsNamePolicy,
    parent: &str,
    name: &str,
) -> Result<bool, CheckpointError> {
    match names.find(policy, name) {
        Ok(None) => Ok(false),
        Ok(Some(listed)) if listed == name => Ok(true),
        _ => Err(unproven(&join(parent, name))),
    }
}

impl Siblings {
    pub(super) fn is_listed(
        cache: Option<&Self>,
        root: &PlatformRootedDir,
        policy: ApfsNamePolicy,
        parent: &str,
        name: &str,
    ) -> Result<bool, CheckpointError> {
        let Some(cache) = cache else {
            // An unidentified filesystem may have coarse change times.
            // Keep the original live listing check there.
            return is_listed(&list(root, parent, policy)?, policy, parent, name);
        };
        let mut directories = cache.directories.lock().map_err(|_| unproven(parent))?;
        // Reopen through the held root so a rebound parent cannot reuse an
        // old snapshot. Stat and list the same directory handle.
        let mut dir = root.walk_root()?;
        let mut prefix = String::new();
        for part in parent.split('/').filter(|_| !parent.is_empty()) {
            prefix = join(&prefix, part);
            dir = root
                .walk_open_dir(&dir, part, &prefix)?
                .ok_or_else(|| unproven(&prefix))?;
        }
        let before = stamp(root, &dir, parent)?;
        if let Some(snapshot) = directories.get(parent) {
            if Some(snapshot.stamp) == before {
                return is_listed(&snapshot.names, policy, parent, name);
            }
        }
        directories.remove(parent);
        #[cfg(test)]
        cache
            .scans
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let names = index_directory(root.walk_list(&dir, parent, LIST_BUDGET)?, policy);
        let result = is_listed(&names, policy, parent, name);
        if let Some(before) = before {
            // A concurrent mutation can split a listing. Use it just for
            // this check as before, and never reuse it as a snapshot.
            if stamp(root, &dir, parent)? == Some(before) {
                directories.insert(
                    parent.to_string(),
                    Snapshot {
                        stamp: before,
                        names,
                    },
                );
            }
        }
        result
    }

    pub(super) fn invalidate_parent(&self, path: &str) {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        if let Ok(mut directories) = self.directories.lock() {
            directories.remove(parent);
        }
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn scans(&self) -> usize {
        self.scans.load(std::sync::atomic::Ordering::Relaxed)
    }
}

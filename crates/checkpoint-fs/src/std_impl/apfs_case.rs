//! Read-only case probing for an APFS volume without a usable local entry.

use std::collections::hash_map::{Entry, HashMap};
use std::ffi::OsStr;

use super::StdDir;
use crate::apfs::ApfsNamePolicy;
use crate::backend::DirHandle;

impl StdDir {
    /// The APFS comparison policy for this held directory.
    pub(crate) fn apfs_name_policy(&self) -> Option<ApfsNamePolicy> {
        let stat = rustix::fs::fstatfs(&self.file).ok()?;
        if !stat
            .f_fstypename
            .starts_with(&[b'a' as _, b'p' as _, b'f' as _, b's' as _, 0])
        {
            return None;
        }
        let folds = self
            .apfs_case_probe()
            .or_else(|| self.apfs_case_from_parents());
        Some(ApfsNamePolicy::new(folds == Some(false)))
    }

    /// Case sensitivity is a property of the APFS volume, so the listing of
    /// any directory on it can answer. Sensitive only on positive evidence:
    /// two listed names that differ only in ASCII case and are distinct,
    /// stable entries. Folding when a name's other spelling opens the same
    /// entry. Otherwise `None`, and the caller assumes folding.
    fn apfs_case_probe(&self) -> Option<bool> {
        const TRIES: usize = 8;
        let entries = self.entries().ok()?;
        let names: Vec<&str> = entries
            .iter()
            .filter_map(|entry| entry.name.to_str())
            .collect();
        let mut by_lower: HashMap<String, &str> = HashMap::new();
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        for &name in &names {
            match by_lower.entry(name.to_ascii_lowercase()) {
                Entry::Occupied(seen) if *seen.get() != name => pairs.push((*seen.get(), name)),
                Entry::Occupied(_) => {}
                Entry::Vacant(slot) => {
                    slot.insert(name);
                }
            }
        }
        let flipped: Vec<(&str, String)> = names
            .iter()
            .filter_map(|&name| {
                let other = super::flip_ascii_case(name);
                (other != name).then_some((name, other))
            })
            .take(TRIES)
            .collect();
        pairs
            .iter()
            .take(TRIES)
            .map(|&(name, other)| (name, other.to_string()))
            .chain(flipped)
            .find_map(|(name, other)| {
                super::case_probe::probe_case_positive(
                    || self.case_entry_identity(OsStr::new(name)),
                    || self.case_entry_identity(OsStr::new(&other)),
                )
            })
    }

    fn apfs_case_from_parents(&self) -> Option<bool> {
        let mut child = self.try_clone().ok()?;
        let volume = (child.identity().ok()?.device, child.mount_tag().ok()??);
        // Bound the walk even if the ancestor topology keeps changing.
        for _ in 0..4096 {
            let child_id = child.identity().ok()?;
            let parent = child.open_parent().ok()?;
            let parent_id = parent.identity().ok()?;
            if child_id == parent_id
                || parent_id.device != volume.0
                || parent.mount_tag().ok()?.as_ref() != Some(&volume.1)
            {
                break;
            }
            // The parent's own listing (which holds the child's name) is on
            // the same volume, so it answers for the volume.
            if let Some(folds) = parent.apfs_case_probe() {
                return Some(folds);
            }
            child = parent;
        }
        None
    }
}

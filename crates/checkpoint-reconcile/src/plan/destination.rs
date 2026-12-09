use checkpoint_format::CheckpointError;

use crate::manifest::{ObservedEntry, TreeManifest, TreeObservation};
use crate::policy::ReconcilePolicy;

/// Matching of a destination entry to a manifest entry whose DIRECTORY part is
/// spelled differently by case only (see
/// [`ReconcilePolicy::fold_destination_dirs`] and
/// [`ReconcilePolicy::folding_dirs`]). The key folds directory components
/// beneath a folding root or listed folding directory while keeping every
/// case-sensitive prefix and the last component exact. A key is used only when
/// exactly one manifest entry and exactly one destination entry carry it.
pub struct DestinationMatcher<'a> {
    apfs: Option<crate::apfs::ObservedPaths>,
    observed: Option<std::collections::HashMap<&'a str, &'a ObservedEntry>>,
    fold_all: bool,
    folding_dirs: Vec<String>,
    manifest_keys: std::collections::HashMap<String, usize>,
    dest: std::collections::HashMap<String, (usize, &'a ObservedEntry)>,
}

impl<'a> DestinationMatcher<'a> {
    /// A matcher for `source` against `dest` under `policy`.
    pub fn new(policy: &ReconcilePolicy, source: &TreeManifest, dest: &'a TreeObservation) -> Self {
        let apfs = policy.apfs_names.map(|apfs| {
            crate::apfs::ObservedPaths::new(
                apfs,
                dest.entries
                    .iter()
                    .map(ObservedEntry::path)
                    .chain(dest.specials.iter().map(|entry| entry.path.as_str())),
            )
        });
        let fold_all = apfs.is_none() && policy.fold_destination_dirs;
        let mut folding_dirs: Vec<String> = if apfs.is_none() && !fold_all {
            policy.folding_dirs.clone()
        } else {
            Vec::new()
        };
        folding_dirs.sort_by_key(String::len);
        let enabled = fold_all || !folding_dirs.is_empty();
        let mut out = DestinationMatcher {
            observed: apfs.as_ref().map(|_| dest.index()),
            apfs,
            fold_all,
            folding_dirs,
            manifest_keys: std::collections::HashMap::new(),
            dest: std::collections::HashMap::new(),
        };
        if !enabled {
            return out;
        }
        for entry in source.entries() {
            if let Some(key) = out.key(entry.path()) {
                *out.manifest_keys.entry(key).or_insert(0) += 1;
            }
        }
        for entry in &dest.entries {
            if let Some(key) = out.key(entry.path()) {
                out.dest
                    .entry(key)
                    .and_modify(|slot| slot.0 += 1)
                    .or_insert((1, entry));
            }
        }
        out
    }

    fn key(&self, path: &str) -> Option<String> {
        if self.fold_all {
            return Some(match path.rfind('/') {
                Some(at) => format!(
                    "{}/{}",
                    checkpoint_fs::ntfs::fold_for_ntfs(&path[..at]),
                    &path[at + 1..]
                ),
                None => path.to_string(),
            });
        }
        let at = path.rfind('/')?;
        let dir_part = &path[..at];
        let leaf = &path[at + 1..];
        let prefix = self.folding_dirs.iter().find(|dir| {
            dir.is_empty()
                || (dir_part.len() > dir.len()
                    && dir_part.as_bytes().get(dir.len()) == Some(&b'/')
                    && dir_part.starts_with(dir.as_str()))
        })?;
        if prefix.is_empty() {
            Some(format!(
                "{}/{}",
                checkpoint_fs::ntfs::fold_for_ntfs(dir_part),
                leaf
            ))
        } else {
            Some(format!(
                "{}/{}/{}",
                prefix,
                checkpoint_fs::ntfs::fold_for_ntfs(&dir_part[prefix.len() + 1..]),
                leaf
            ))
        }
    }

    /// The destination entry that stands for the manifest path `path` with
    /// its directories spelled differently, if exactly one does.
    pub fn counterpart(&self, path: &str) -> Option<&'a ObservedEntry> {
        self.counterpart_checked(path).ok().flatten()
    }

    pub(super) fn counterpart_checked(
        &self,
        path: &str,
    ) -> Result<Option<&'a ObservedEntry>, CheckpointError> {
        if let Some((apfs, observed)) = self.apfs.as_ref().zip(self.observed.as_ref()) {
            return Ok(apfs
                .find(path)?
                .and_then(|name| observed.get(name.as_str()).copied()));
        }
        let Some(key) = self.key(path) else {
            return Ok(None);
        };
        if self.manifest_keys.get(&key) != Some(&1) {
            return Ok(None);
        }
        Ok(match self.dest.get(&key) {
            Some((1, entry)) => Some(entry),
            _ => None,
        })
    }

    /// Whether the destination path `rel` is the unambiguous counterpart of
    /// some manifest entry (so it is neither a stray nor a delete).
    pub(super) fn is_counterpart_of_a_manifest_entry(&self, rel: &str) -> bool {
        let Some(key) = self.key(rel) else {
            return false;
        };
        self.manifest_keys.get(&key) == Some(&1) && matches!(self.dest.get(&key), Some((1, _)))
    }

    /// Resolve scoped undo paths through the APFS observed index: parent
    /// directory components match by APFS comparison (refusing ambiguity),
    /// while the leaf component stays exact so a user-created case variant
    /// is never deleted.
    pub(super) fn resolve_undo_paths<'p>(
        &self,
        scoped: bool,
        undo_paths: &std::collections::HashSet<&'p str>,
        mut is_boundary: impl FnMut(&'p str) -> bool,
    ) -> Result<Option<std::collections::HashSet<String>>, CheckpointError> {
        let Some(apfs) = self
            .apfs
            .as_ref()
            .filter(|_| scoped && !undo_paths.is_empty())
        else {
            return Ok(None);
        };
        let mut resolved = std::collections::HashSet::new();
        for &path in undo_paths {
            if is_boundary(path) {
                continue;
            }
            if let Some((parent, leaf)) = path.rsplit_once('/') {
                if let Some(actual_parent) = apfs.find(parent)? {
                    resolved.insert(format!("{actual_parent}/{leaf}"));
                }
            } else {
                resolved.insert(path.to_string());
            }
        }
        Ok(Some(resolved))
    }
}

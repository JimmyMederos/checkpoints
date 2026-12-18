//! Phase 6b — VERIFY BEFORE FINALIZING (runs for a restore that supersedes an
//! interrupted one, `--continue` and `--abort`).
//!
//! The record of an interrupted restore is what keeps `save` and every other
//! restore from running over a half-switched tree. It must not be released on
//! the strength of "no step returned an error": it is released when the tree
//! is looked at again, through the same handle, and found to be what the plan
//! said it would be. A file that is not (a program re-wrote it, a write the
//! volume reported and did not keep) leaves the record in place, at the phase
//! it reached, and `--continue`/`--abort` can be run again.

use std::collections::{HashMap, HashSet};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::apfs::ApfsNamePolicy;
use checkpoint_fs::ntfs::fold_for_ntfs;
use checkpoint_fs::{EntryKind, PlatformRootedDir};

use super::{refuse, Site};
use crate::announce::ManifestEntry;
use crate::apfs::ObservedPaths;
use crate::describe::{measure_content, MeasurementFailure};
use crate::restore_names::NameResolver;

fn unverified(path: &str, what: &str) -> CheckpointError {
    refuse(
        "restore/outcome-unverified",
        format!(
            "the restore wrote everything it meant to, but looking at {path} afterwards it {what}; \
             the interrupted-restore record is kept so that `--continue` or `--abort` can be run \
             again"
        ),
        JsonObject::from([("path", JsonValue::from(path))]),
    )
}

fn entry_kind(entry: &ManifestEntry) -> EntryKind {
    match entry {
        ManifestEntry::File { .. } => EntryKind::File,
        ManifestEntry::Link { .. } => EntryKind::Symlink,
    }
}

/// Paths legitimately present after a restore that replaced entries in
/// `delete_paths` with new manifest entries:
/// - implicit directories created for writes (e.g. file `a` deleted, `a/b` written);
/// - case-only renamed entries on case-insensitive volumes off APFS (Windows
///   `README` deleted, `readme` written);
///
/// Off APFS a folded name only nominates candidates: each must resolve, by
/// on-disk identity, to the entry the deleted path opens now (a fold match
/// alone would accept a distinct `\u{212A}` beside a written `k` on vfat).
/// - non-directory leaves written at an ancestor of a deleted path during an
///   `--abort` (e.g. `a/b` deleted, `a/` removed, file or link `a` restored).
enum RecreatedPaths<'a> {
    Apfs {
        observed: ObservedPaths,
        entries: HashMap<&'a str, EntryKind>,
    },
    Exact {
        dirs: HashSet<&'a str>,
        entries: HashMap<&'a str, EntryKind>,
    },
    Folded {
        dirs: HashMap<String, HashSet<&'a str>>,
        entries: HashMap<String, Vec<(&'a str, EntryKind)>>,
    },
}

impl<'a> RecreatedPaths<'a> {
    fn new(
        apfs: Option<ApfsNamePolicy>,
        case_insensitive: bool,
        writable: &[&'a ManifestEntry],
    ) -> Self {
        if let Some(policy) = apfs {
            let observed = ObservedPaths::new(policy, writable.iter().map(|e| e.path()));
            let entries = writable
                .iter()
                .map(|entry| (entry.path(), entry_kind(entry)))
                .collect();
            return Self::Apfs { observed, entries };
        }
        if case_insensitive {
            let mut dirs = HashMap::<_, HashSet<_>>::new();
            let mut entries = HashMap::<_, Vec<_>>::with_capacity(writable.len());
            for entry in writable {
                let path = entry.path();
                for (at, _) in path.match_indices('/') {
                    dirs.entry(fold_for_ntfs(&path[..at]))
                        .or_default()
                        .insert(&path[..at]);
                }
                entries
                    .entry(fold_for_ntfs(path))
                    .or_default()
                    .push((path, entry_kind(entry)));
            }
            return Self::Folded { dirs, entries };
        }
        let mut dirs = HashSet::new();
        let mut entries = HashMap::with_capacity(writable.len());
        for entry in writable {
            let path = entry.path();
            for (at, _) in path.match_indices('/') {
                dirs.insert(&path[..at]);
            }
            entries.insert(path, entry_kind(entry));
        }
        Self::Exact { dirs, entries }
    }

    fn contains_directory(&self, names: &mut NameResolver<'_>, path: &str) -> bool {
        match self {
            Self::Apfs { observed, .. } => observed.contains_directory(path),
            Self::Exact { dirs, .. } => dirs.contains(path),
            Self::Folded { dirs, .. } => dirs.get(&fold_for_ntfs(path)).is_some_and(|dirs| {
                dirs.iter()
                    .any(|dir| names.same_entry(path, dir, EntryKind::Dir))
            }),
        }
    }

    /// On a case-insensitive volume off APFS (Windows), a case-only rename
    /// puts the old spelling (`README`) in `delete_paths` and the new spelling
    /// (`readme`) in `entries`. Looking up `README` afterwards finds the new
    /// entry of the expected kind; the write-verification loop verifies its
    /// bytes or link target right after.
    fn is_replaced_case_variant(
        &self,
        names: &mut NameResolver<'_>,
        path: &str,
        kind: EntryKind,
    ) -> bool {
        match self {
            Self::Folded { entries, .. } => {
                entries.get(&fold_for_ntfs(path)).is_some_and(|candidates| {
                    candidates.iter().any(|&(entry_path, entry_kind)| {
                        entry_path != path
                            && entry_kind == kind
                            && names.same_entry(path, entry_path, kind)
                    })
                })
            }
            Self::Apfs { .. } | Self::Exact { .. } => false,
        }
    }

    /// True when `path` cannot be traversed (`fs/type-mismatch`) because a
    /// proper ancestor was replaced by a writable non-directory manifest entry
    /// (for example `--abort` removing `a/b` and `a/` to put file `a` back).
    /// The write-verification loop verifies that ancestor's content right after.
    fn replaced_by_ancestor_leaf(
        &self,
        rooted: &PlatformRootedDir,
        names: &mut NameResolver<'_>,
        path: &str,
    ) -> bool {
        for (at, _) in path.match_indices('/') {
            let ancestor = &path[..at];
            let matched = match self {
                Self::Apfs { observed, entries } => observed
                    .find(ancestor)
                    .ok()
                    .flatten()
                    .and_then(|found| entries.get(found.as_str()).map(|&kind| (found, kind))),
                Self::Exact { entries, .. } => entries
                    .get(ancestor)
                    .map(|&kind| (ancestor.to_string(), kind)),
                Self::Folded { entries, .. } => entries
                    .get(&fold_for_ntfs(ancestor))
                    .and_then(|candidates| {
                        candidates.iter().find(|&&(entry_path, kind)| {
                            names.same_entry(ancestor, entry_path, kind)
                        })
                    })
                    .map(|&(entry_path, kind)| (entry_path.to_string(), kind)),
            };
            if let Some((leaf_path, expected_kind)) = matched {
                if matches!(
                    rooted.metadata(&leaf_path),
                    Ok(Some(meta)) if meta.kind == expected_kind
                ) {
                    return true;
                }
            }
        }
        false
    }
}

/// Look at every path the plan says it deleted or wrote and confirm the tree
/// now agrees. Paths a boundary kept out of the plan's reach are skipped, as
/// the write pass skips them.
pub(crate) fn verify_outcome(site: &Site<'_>) -> Result<(), CheckpointError> {
    site.authority.revalidate_binding().map_err(|e| {
        refuse(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    let is_writable = |path: &str| {
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        VERIFICATION_BOUNDARY_LOOKUPS.with(|lookups| lookups.set(lookups.get() + 1));
        !site.skipped_writes.contains(path)
    };
    {
        let case_insensitive_non_apfs =
            site.authority.apfs_names().is_none() && site.authority.proven_case_insensitive();
        let mut recreated: Option<RecreatedPaths<'_>> = None;
        let mut names = NameResolver::new(site.authority);
        let build_recreated = || {
            let writable: Vec<&ManifestEntry> = site
                .plan
                .entries
                .iter()
                .filter(|entry| is_writable(entry.path()))
                .collect();
            RecreatedPaths::new(
                site.authority.apfs_names(),
                site.authority.proven_case_insensitive(),
                &writable,
            )
        };
        for path in &site.plan.delete_paths {
            match site.rooted.metadata(path) {
                Ok(None) => {}
                Ok(Some(meta)) if meta.kind == EntryKind::Dir => {
                    let paths = recreated.get_or_insert_with(&build_recreated);
                    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                    VERIFICATION_DIRECTORY_LOOKUPS.with(|lookups| lookups.set(lookups.get() + 1));
                    // No writable manifest entry is a directory, so only a
                    // directory the writes created can stand here.
                    if !paths.contains_directory(&mut names, path) {
                        return Err(unverified(path, "is still there"));
                    }
                }
                Ok(Some(meta))
                    if case_insensitive_non_apfs
                        && recreated
                            .get_or_insert_with(&build_recreated)
                            .is_replaced_case_variant(&mut names, path, meta.kind) => {}
                Ok(Some(_)) => return Err(unverified(path, "is still there")),
                Err(e)
                    if e.code == "fs/type-mismatch"
                        && recreated
                            .get_or_insert_with(&build_recreated)
                            .replaced_by_ancestor_leaf(site.rooted, &mut names, path) => {}
                Err(e) => {
                    return Err(unverified(
                        path,
                        &format!("could not be looked at ({})", e.code),
                    ))
                }
            }
        }
    }
    for entry in &site.plan.entries {
        let rel = entry.path();
        if !is_writable(rel) {
            continue;
        }
        verify_entry(site.rooted, entry, rel)?;
    }
    Ok(())
}

pub(super) fn verify_entry(
    rooted: &PlatformRootedDir,
    entry: &ManifestEntry,
    rel: &str,
) -> Result<(), CheckpointError> {
    match entry {
        ManifestEntry::File { digest, .. } => match measure_content(rooted, rel, digest) {
            Ok(true) => Ok(()),
            Ok(false) => Err(unverified(rel, "does not hold the bytes it should")),
            Err(MeasurementFailure::Vanished) => Err(unverified(rel, "is missing")),
            Err(_) => Err(unverified(rel, "could not be read back")),
        },
        ManifestEntry::Link { target, .. } => match rooted.symlink_target(rel) {
            Ok(Some(now)) if now == *target => Ok(()),
            // The Windows backend creates links but cannot read a target
            // back (W10). What it can see is checked: a link is there.
            Err(e) if e.code == "fs/link-unsupported" => match rooted.metadata(rel) {
                Ok(Some(meta)) if meta.kind == EntryKind::Symlink => Ok(()),
                Ok(None) => Err(unverified(rel, "is missing")),
                _ => Err(unverified(rel, "is not the link it should be")),
            },
            _ => Err(unverified(rel, "is not the link it should be")),
        },
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
thread_local! {
    pub(super) static VERIFICATION_BOUNDARY_LOOKUPS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(super) static VERIFICATION_DIRECTORY_LOOKUPS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> ManifestEntry {
        ManifestEntry::File {
            path: path.to_string(),
            digest: "0".repeat(64),
            size: 1,
            mode: None,
        }
    }

    fn link(path: &str) -> ManifestEntry {
        ManifestEntry::Link {
            path: path.to_string(),
            target: "target".to_string(),
        }
    }

    fn scratch(tag: &str) -> checkpoint_testdir::TestDir {
        let dir = std::env::temp_dir().join(format!(
            "ckpt-verify-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        checkpoint_testdir::TestDir::adopt(dir)
    }

    fn authority(dir: &std::path::Path, folds: bool) -> crate::LiveTreeAuthority {
        let held = PlatformRootedDir::open(dir).unwrap();
        let authority = crate::LiveTreeAuthority::from_rooted(held, dir).unwrap();
        crate::LiveTreeAuthority {
            names: checkpoint_fs::NameSemantics {
                case_insensitive: folds,
                ..authority.names
            },
            per_dir_casefold: false,
            apfs_names: None,
            native_apfs: false,
            ..authority
        }
    }

    #[test]
    fn exact_recreated_paths_match_only_exact_parent_dirs() {
        let dir = scratch("exact");
        let authority = authority(&dir, false);
        let mut names = NameResolver::new(&authority);
        let entries = [file("a/b/c"), link("dir/ln")];
        let refs: Vec<_> = entries.iter().collect();
        let recreated = RecreatedPaths::new(None, false, &refs);
        assert!(recreated.contains_directory(&mut names, "a"));
        assert!(recreated.contains_directory(&mut names, "a/b"));
        assert!(recreated.contains_directory(&mut names, "dir"));
        assert!(!recreated.contains_directory(&mut names, "A"));
        assert!(!recreated.contains_directory(&mut names, "a/b/c"));
        assert!(!recreated.contains_directory(&mut names, "other"));
        assert!(!recreated.is_replaced_case_variant(&mut names, "A/B/C", EntryKind::File));
        drop(names);
        drop(authority);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Off APFS a fold only nominates: the deleted spelling must open the
    /// written entry itself. On vfat and NTFS `\u{212A}` (Kelvin sign) and
    /// `k` share `fold_for_ntfs` but are two files, so a Kelvin-sign file
    /// still there after the restore is not the `k` it wrote. On Linux, hard
    /// links left out of the listing stand in for the aliases a folding
    /// volume resolves; on Windows the volume resolves them itself.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn folded_recreated_paths_require_the_entry_the_deleted_path_opens() {
        const KELVIN: &str = "\u{212A}";
        assert_eq!(fold_for_ntfs(KELVIN), fold_for_ntfs("k"));
        let dir = scratch("folded");
        std::fs::write(dir.join("k"), b"written").unwrap();
        std::fs::write(dir.join(KELVIN), b"should be gone").unwrap();
        std::fs::create_dir(dir.join("kd")).unwrap();
        std::fs::create_dir(dir.join(format!("{KELVIN}d"))).unwrap();
        std::fs::write(dir.join("readme"), b"written").unwrap();
        // The link a case-only file-to-link rename (`SYM` deleted, link `sym`
        // written) leaves behind.
        #[cfg(target_os = "linux")]
        let linked = {
            std::os::unix::fs::symlink("target", dir.join("sym")).unwrap();
            std::fs::hard_link(dir.join("readme"), dir.join("README")).unwrap();
            std::fs::hard_link(dir.join("sym"), dir.join("SYM")).unwrap();
            true
        };
        #[cfg(windows)]
        let linked = match std::os::windows::fs::symlink_file("target", dir.join("sym")) {
            Ok(()) => true,
            // ERROR_PRIVILEGE_NOT_HELD: no developer mode on this machine.
            Err(e) if e.raw_os_error() == Some(1314) => {
                eprintln!("SKIP-LOUD: symlink fixtures unavailable; link legs skipped");
                false
            }
            Err(e) => panic!("fixture symlink: {e:?}"),
        };
        let authority = authority(&dir, true);
        let entries = [file("k"), file("kd/x/y"), file("readme"), link("sym")];
        let refs: Vec<_> = entries.iter().collect();
        let recreated = RecreatedPaths::new(None, true, &refs);

        // A distinct leaf, directory or ancestor that merely folds alike.
        let mut names = NameResolver::new(&authority);
        assert!(!recreated.is_replaced_case_variant(&mut names, KELVIN, EntryKind::File));
        assert!(!recreated.contains_directory(&mut names, &format!("{KELVIN}d")));
        assert!(!recreated.replaced_by_ancestor_leaf(
            authority.rooted(),
            &mut names,
            &format!("{KELVIN}/b")
        ));

        // The exact spelling still matches.
        assert!(recreated.contains_directory(&mut names, "kd"));
        assert!(recreated.replaced_by_ancestor_leaf(authority.rooted(), &mut names, "k/b"));
        assert!(!recreated.is_replaced_case_variant(&mut names, "readme", EntryKind::File));
        assert!(!recreated.is_replaced_case_variant(&mut names, "sym", EntryKind::Symlink));

        // An alias the volume resolves to the written entry, of its kind.
        let mut names = NameResolver::new(&authority);
        #[cfg(target_os = "linux")]
        names.list_only_for_test(
            "",
            &[("readme", EntryKind::File), ("sym", EntryKind::Symlink)],
        );
        assert!(recreated.is_replaced_case_variant(&mut names, "README", EntryKind::File));
        assert!(!recreated.is_replaced_case_variant(&mut names, "README", EntryKind::Symlink));
        assert!(recreated.replaced_by_ancestor_leaf(authority.rooted(), &mut names, "README/b"));
        if linked {
            // A link alias is compared as the link itself, never followed.
            assert!(recreated.is_replaced_case_variant(&mut names, "SYM", EntryKind::Symlink));
            assert!(!recreated.is_replaced_case_variant(&mut names, "SYM", EntryKind::File));
            // `--abort` that put a link back where a directory stood.
            assert!(recreated.replaced_by_ancestor_leaf(authority.rooted(), &mut names, "SYM/b"));
        }
        drop(names);
        drop(authority);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ancestor_leaf_check_accepts_replaced_file_or_link_and_rejects_dir() {
        let dir = scratch("ancestor");
        std::fs::write(dir.join("a"), b"original").unwrap();
        std::fs::create_dir_all(dir.join("still_dir")).unwrap();
        let authority = authority(&dir, false);
        let rooted = authority.rooted();
        let mut names = NameResolver::new(&authority);

        let entries = [file("a"), file("still_dir")];
        let refs: Vec<_> = entries.iter().collect();

        let exact = RecreatedPaths::new(None, false, &refs);
        assert!(exact.replaced_by_ancestor_leaf(rooted, &mut names, "a/b"));
        assert!(exact.replaced_by_ancestor_leaf(rooted, &mut names, "a/sub/c"));
        assert!(!exact.replaced_by_ancestor_leaf(rooted, &mut names, "A/b"));
        assert!(!exact.replaced_by_ancestor_leaf(rooted, &mut names, "still_dir/b"));
        assert!(!exact.replaced_by_ancestor_leaf(rooted, &mut names, "other/b"));

        let folded = RecreatedPaths::new(None, true, &refs);
        assert!(folded.replaced_by_ancestor_leaf(rooted, &mut names, "a/b"));
        assert!(!folded.replaced_by_ancestor_leaf(rooted, &mut names, "still_dir/b"));

        drop(names);
        drop(authority);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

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
/// - non-directory leaves written at an ancestor of a deleted path during an
///   `--abort` (e.g. `a/b` deleted, `a/` removed, file or link `a` restored).
enum RecreatedPaths<'a> {
    Apfs {
        observed: ObservedPaths,
        entries: HashMap<&'a str, EntryKind>,
    },
    NonApfs {
        exact_dirs: HashSet<&'a str>,
        exact_entries: HashMap<&'a str, EntryKind>,
        folded_dirs: HashMap<String, Vec<&'a str>>,
        folded_entries: HashMap<String, Vec<(&'a str, EntryKind)>>,
    },
}

/// True when `on_disk` and `manifest_path` name the exact same entry under the
/// destination's per-directory proven folding rule: every component where the
/// two spellings differ must live inside a directory that is PROVEN to fold
/// (component by component — never inheriting folding across a `-F` child,
/// and never folding on `uncertain` or `may_fold_case`).
fn paths_fold_equal(
    on_disk: &str,
    manifest_path: &str,
    mut dir_proven_folds: impl FnMut(&str) -> bool,
) -> bool {
    if on_disk == manifest_path {
        return true;
    }
    let mut disk_parts = on_disk.split('/');
    let mut man_parts = manifest_path.split('/');
    let mut disk_prefix = String::new();
    loop {
        match (disk_parts.next(), man_parts.next()) {
            (Some(d), Some(m)) => {
                if d != m
                    && (fold_for_ntfs(d) != fold_for_ntfs(m) || !dir_proven_folds(&disk_prefix))
                {
                    return false;
                }
                if !disk_prefix.is_empty() {
                    disk_prefix.push('/');
                }
                disk_prefix.push_str(d);
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

impl<'a> RecreatedPaths<'a> {
    fn new(
        apfs: Option<ApfsNamePolicy>,
        index_folded: bool,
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
        let mut exact_dirs = HashSet::new();
        let mut exact_entries = HashMap::with_capacity(writable.len());
        let mut folded_dirs: HashMap<String, Vec<&'a str>> = HashMap::new();
        let mut folded_entries: HashMap<String, Vec<(&'a str, EntryKind)>> = HashMap::new();
        for entry in writable {
            let path = entry.path();
            let kind = entry_kind(entry);
            for (at, _) in path.match_indices('/') {
                let dir = &path[..at];
                if exact_dirs.insert(dir) && index_folded {
                    folded_dirs.entry(fold_for_ntfs(dir)).or_default().push(dir);
                }
            }
            exact_entries.insert(path, kind);
            if index_folded {
                folded_entries
                    .entry(fold_for_ntfs(path))
                    .or_default()
                    .push((path, kind));
            }
        }
        Self::NonApfs {
            exact_dirs,
            exact_entries,
            folded_dirs,
            folded_entries,
        }
    }

    fn new_for_authority(
        authority: &crate::LiveTreeAuthority,
        writable: &[&'a ManifestEntry],
    ) -> Self {
        let index_folded = authority.apfs_names().is_none()
            && (authority.name_semantics().is_proven_case_insensitive()
                || authority.can_probe_subdirs());
        Self::new(authority.apfs_names(), index_folded, writable)
    }

    fn contains_directory(
        &self,
        path: &str,
        mut dir_proven_folds: impl FnMut(&str) -> bool,
    ) -> bool {
        match self {
            Self::Apfs { observed, .. } => observed.contains_directory(path),
            Self::NonApfs {
                exact_dirs,
                folded_dirs,
                ..
            } => {
                if exact_dirs.contains(path) {
                    return true;
                }
                if folded_dirs.is_empty() {
                    return false;
                }
                folded_dirs
                    .get(&fold_for_ntfs(path))
                    .is_some_and(|candidates| {
                        candidates
                            .iter()
                            .any(|dir| paths_fold_equal(path, dir, &mut dir_proven_folds))
                    })
            }
        }
    }

    /// On a proven folding folder off APFS (Windows, FAT, SMB, ext4 `+F` root
    /// or subfolder), a case-only rename puts the old spelling (`README`) in
    /// `delete_paths` and the new spelling (`readme`) in `entries`. Looking up
    /// `README` afterwards finds the new entry of the expected kind; the
    /// write-verification loop verifies its bytes or link target right after.
    fn is_replaced_case_variant(
        &self,
        path: &str,
        kind: EntryKind,
        mut dir_proven_folds: impl FnMut(&str) -> bool,
    ) -> bool {
        match self {
            Self::NonApfs { folded_entries, .. } => {
                if folded_entries.is_empty() {
                    return false;
                }
                folded_entries
                    .get(&fold_for_ntfs(path))
                    .is_some_and(|candidates| {
                        candidates.iter().any(|&(entry_path, entry_kind)| {
                            entry_path != path
                                && entry_kind == kind
                                && paths_fold_equal(path, entry_path, &mut dir_proven_folds)
                        })
                    })
            }
            Self::Apfs { .. } => false,
        }
    }

    /// True when `path` cannot be traversed (`fs/type-mismatch`) because a
    /// proper ancestor was replaced by a writable non-directory manifest entry
    /// (for example `--abort` removing `a/b` and `a/` to put file `a` back).
    /// The write-verification loop verifies that ancestor's content right after.
    fn replaced_by_ancestor_leaf(
        &self,
        rooted: &PlatformRootedDir,
        path: &str,
        mut dir_proven_folds: impl FnMut(&str) -> bool,
    ) -> bool {
        for (at, _) in path.match_indices('/') {
            let ancestor = &path[..at];
            let matched = match self {
                Self::Apfs { observed, entries } => observed
                    .find(ancestor)
                    .ok()
                    .flatten()
                    .and_then(|found| entries.get(found.as_str()).map(|&kind| (found, kind))),
                Self::NonApfs {
                    exact_entries,
                    folded_entries,
                    ..
                } => exact_entries
                    .get(ancestor)
                    .map(|&kind| (ancestor.to_string(), kind))
                    .or_else(|| {
                        if folded_entries.is_empty() {
                            return None;
                        }
                        folded_entries
                            .get(&fold_for_ntfs(ancestor))
                            .and_then(|candidates| {
                                candidates
                                    .iter()
                                    .find(|&&(entry_path, _)| {
                                        paths_fold_equal(
                                            ancestor,
                                            entry_path,
                                            &mut dir_proven_folds,
                                        )
                                    })
                                    .map(|&(entry_path, kind)| (entry_path.to_string(), kind))
                            })
                    }),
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
        let dir_folds = |dir: &str| site.authority.dir_proven_folds(dir);
        let mut recreated: Option<RecreatedPaths<'_>> = None;
        let build_recreated = || {
            let writable: Vec<&ManifestEntry> = site
                .plan
                .entries
                .iter()
                .filter(|entry| is_writable(entry.path()))
                .collect();
            RecreatedPaths::new_for_authority(site.authority, &writable)
        };
        for path in &site.plan.delete_paths {
            match site.rooted.metadata(path) {
                Ok(None) => {}
                Ok(Some(meta)) if meta.kind == EntryKind::Dir => {
                    let paths = recreated.get_or_insert_with(&build_recreated);
                    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                    VERIFICATION_DIRECTORY_LOOKUPS.with(|lookups| lookups.set(lookups.get() + 1));
                    if !paths.contains_directory(path, dir_folds)
                        && !paths.is_replaced_case_variant(path, meta.kind, dir_folds)
                    {
                        return Err(unverified(path, "is still there"));
                    }
                }
                Ok(Some(meta))
                    if recreated
                        .get_or_insert_with(&build_recreated)
                        .is_replaced_case_variant(path, meta.kind, dir_folds) => {}
                Ok(Some(_)) => return Err(unverified(path, "is still there")),
                Err(e)
                    if e.code == "fs/type-mismatch"
                        && recreated
                            .get_or_insert_with(&build_recreated)
                            .replaced_by_ancestor_leaf(site.rooted, path, dir_folds) => {}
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

    #[test]
    fn exact_recreated_paths_match_only_exact_parent_dirs() {
        let entries = [file("a/b/c"), link("dir/ln")];
        let refs: Vec<_> = entries.iter().collect();
        let recreated = RecreatedPaths::new(None, false, &refs);
        let no_fold = |_: &str| false;
        assert!(recreated.contains_directory("a", no_fold));
        assert!(recreated.contains_directory("a/b", no_fold));
        assert!(recreated.contains_directory("dir", no_fold));
        assert!(!recreated.contains_directory("A", no_fold));
        assert!(!recreated.contains_directory("a/b/c", no_fold));
        assert!(!recreated.contains_directory("other", no_fold));
        assert!(!recreated.is_replaced_case_variant("A/B/C", EntryKind::File, no_fold));
    }

    #[test]
    fn folded_recreated_paths_handle_windows_case_folded_dirs_and_case_only_renames() {
        let entries = [
            file("Dir/sub/b"),
            file("readme"),
            file("\u{3b1}\u{3c3}/x"),
            link("sym"),
        ];
        let refs: Vec<_> = entries.iter().collect();
        let recreated = RecreatedPaths::new(None, true, &refs);
        let fold = |_: &str| true;

        // Case-folded file->directory swaps (ASCII + NTFS Unicode fold).
        assert!(recreated.contains_directory("dir", fold));
        assert!(recreated.contains_directory("DIR", fold));
        assert!(recreated.contains_directory("dir/SUB", fold));
        assert!(recreated.contains_directory("\u{391}\u{3a3}", fold));
        assert!(!recreated.contains_directory("other", fold));

        // Case-only file rename: `README` deleted, `readme` written.
        assert!(recreated.is_replaced_case_variant("README", EntryKind::File, fold));
        assert!(!recreated.is_replaced_case_variant("README", EntryKind::Symlink, fold));
        // Exact same spelling is not a case-variant rename.
        assert!(!recreated.is_replaced_case_variant("readme", EntryKind::File, fold));
        // Case-only link rename.
        assert!(recreated.is_replaced_case_variant("SYM", EntryKind::Symlink, fold));
        assert!(!recreated.is_replaced_case_variant("SYM", EntryKind::File, fold));
    }

    #[test]
    fn ancestor_leaf_check_accepts_replaced_file_or_link_and_rejects_dir() {
        let dir = std::env::temp_dir().join(format!(
            "ckpt-verify-ancestor-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a"), b"original").unwrap();
        std::fs::create_dir_all(dir.join("still_dir")).unwrap();
        let rooted = PlatformRootedDir::open(&dir).unwrap();

        let entries = [file("a"), file("still_dir")];
        let refs: Vec<_> = entries.iter().collect();

        let exact = RecreatedPaths::new(None, false, &refs);
        let no_fold = |_: &str| false;
        assert!(exact.replaced_by_ancestor_leaf(&rooted, "a/b", no_fold));
        assert!(exact.replaced_by_ancestor_leaf(&rooted, "a/sub/c", no_fold));
        assert!(!exact.replaced_by_ancestor_leaf(&rooted, "A/b", no_fold));
        assert!(!exact.replaced_by_ancestor_leaf(&rooted, "still_dir/b", no_fold));
        assert!(!exact.replaced_by_ancestor_leaf(&rooted, "other/b", no_fold));

        let folded = RecreatedPaths::new(None, true, &refs);
        let fold = |_: &str| true;
        assert!(folded.replaced_by_ancestor_leaf(&rooted, "A/b", fold));
        assert!(!folded.replaced_by_ancestor_leaf(&rooted, "STILL_DIR/b", fold));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verify_outcome_uses_per_directory_folding_under_case_sensitive_root() {
        use sha2::{Digest, Sha256};

        let base = std::env::temp_dir().join(format!(
            "ckpt-verify-per-dir-fold-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("work");
        let control_dir = base.join("control");
        std::fs::create_dir_all(root.join("box/dir")).unwrap();
        std::fs::create_dir_all(root.join("Box/dir")).unwrap();
        std::fs::create_dir_all(root.join("other/dir")).unwrap();
        std::fs::create_dir_all(&control_dir).unwrap();

        let bytes = b"local a\n";
        let digest: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        // Simulate `+F` folder `box/` under CS root: statting `box/dir/A.txt`
        // opens `box/dir/a.txt` via a hardlink, while `box` is marked folding.
        std::fs::write(root.join("box/dir/a.txt"), bytes).unwrap();
        std::fs::hard_link(root.join("box/dir/a.txt"), root.join("box/dir/A.txt")).unwrap();
        // CS sibling `other/` has both files on disk and does NOT fold.
        std::fs::write(root.join("other/dir/a.txt"), bytes).unwrap();
        std::fs::write(root.join("other/dir/A.txt"), b"leftover\n").unwrap();
        // Separate CS-root folder `Box/` also folds internally, but `Box` != `box`.
        std::fs::write(root.join("Box/dir/a.txt"), b"unrelated\n").unwrap();

        let held = PlatformRootedDir::open(&root).unwrap();
        let authority = crate::LiveTreeAuthority::from_rooted(held, &root).unwrap();
        authority.set_dir_folds("box", true);
        authority.set_dir_folds("box/dir", true);
        authority.set_dir_folds("Box", true);
        authority.set_dir_folds("Box/dir", true);
        let control = PlatformRootedDir::open(&control_dir).unwrap();
        let skipped = HashSet::new();

        let run_verify = |delete: &str, entry_path: &str| {
            let plan = super::super::RestorePlan {
                source_tip: None,
                delete_paths: vec![delete.to_string()],
                entries: vec![ManifestEntry::File {
                    path: entry_path.to_string(),
                    digest: digest.clone(),
                    size: bytes.len() as u64,
                    mode: None,
                }],
                store_root_real: None,
                floor_paths: vec![],
                protected_by_boundary: vec![],
                inert_by_boundary: vec![],
                root_override: None,
            };
            let site = Site {
                authority: &authority,
                rooted: authority.rooted(),
                plan: &plan,
                skipped_writes: &skipped,
                apfs: None,
                control: &control,
                control_dir: &control_dir,
                root_real: authority.root_real().to_path_buf(),
                rescued: None,
                resolve_with: String::new(),
                rewrite_files: false,
            };
            verify_outcome(&site)
        };

        // X2: inside `+F` `box/`, `box/dir/A.txt` was replaced by `box/dir/a.txt`.
        run_verify("box/dir/A.txt", "box/dir/a.txt")
            .expect("per-folder folding under `box/` must accept replaced case variant");

        // CS sibling `other/` must still refuse leftover `other/dir/A.txt`.
        let err = run_verify("other/dir/A.txt", "other/dir/a.txt")
            .expect_err("CS directory must refuse leftover case variant");
        assert_eq!(err.code, "restore/outcome-unverified", "{err}");

        // Distinct CS root folder `Box/` must NOT fold onto `box/`.
        let err = run_verify("Box/dir/a.txt", "box/dir/a.txt")
            .expect_err("must not fold across case-sensitive root component");
        assert_eq!(err.code, "restore/outcome-unverified", "{err}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn may_fold_case_and_uncertain_roots_never_fold_verify_outcome() {
        use checkpoint_fs::NameSemantics;
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "ckpt-verify-uncertain-fold-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("work");
        let control_dir = base.join("control");
        std::fs::create_dir_all(root.join("2026")).unwrap();
        std::fs::create_dir_all(root.join("locked/sub")).unwrap();
        std::fs::create_dir_all(&control_dir).unwrap();

        let bytes = b"lower a\n";
        let digest: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        std::fs::write(root.join("2026/a.txt"), bytes).unwrap();
        std::fs::write(root.join("2026/A.txt"), b"recreated A\n").unwrap();
        std::fs::write(root.join("locked/sub/a.txt"), bytes).unwrap();
        std::fs::write(root.join("locked/sub/A.txt"), b"recreated A\n").unwrap();

        let control = PlatformRootedDir::open(&control_dir).unwrap();
        let skipped = HashSet::new();
        let plan = super::super::RestorePlan {
            source_tip: None,
            delete_paths: vec!["2026/A.txt".into()],
            entries: vec![ManifestEntry::File {
                path: "2026/a.txt".into(),
                digest: digest.clone(),
                size: bytes.len() as u64,
                mode: None,
            }],
            store_root_real: None,
            floor_paths: vec![],
            protected_by_boundary: vec![],
            inert_by_boundary: vec![],
            root_override: None,
        };

        for (label, names) in [
            (
                "may_fold_case (overlayfs numeric root)",
                NameSemantics {
                    may_fold_case: true,
                    ..NameSemantics::default()
                },
            ),
            (
                "uncertain (9p/NFS)",
                NameSemantics {
                    uncertain: true,
                    ..NameSemantics::default()
                },
            ),
            ("STRICTEST fallback", NameSemantics::STRICTEST),
        ] {
            let held = PlatformRootedDir::open(&root).unwrap();
            let mut authority = crate::LiveTreeAuthority::from_rooted(held, &root).unwrap();
            authority.names = names;
            let site = Site {
                authority: &authority,
                rooted: authority.rooted(),
                plan: &plan,
                skipped_writes: &skipped,
                apfs: None,
                control: &control,
                control_dir: &control_dir,
                root_real: authority.root_real().to_path_buf(),
                rescued: None,
                resolve_with: String::new(),
                rewrite_files: false,
            };
            let err = verify_outcome(&site)
                .expect_err(&format!("{label} must refuse leftover 2026/A.txt"));
            assert_eq!(err.code, "restore/outcome-unverified", "{label}: {err}");
        }

        // Unreadable intermediate dir must fail closed (never treat as folding).
        let locked_dir = root.join("locked");
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let held = PlatformRootedDir::open(&root).unwrap();
        let authority = crate::LiveTreeAuthority::from_rooted(held, &root).unwrap();
        let locked_plan = super::super::RestorePlan {
            delete_paths: vec!["locked/sub/A.txt".into()],
            entries: vec![ManifestEntry::File {
                path: "locked/sub/a.txt".into(),
                digest,
                size: bytes.len() as u64,
                mode: None,
            }],
            ..plan
        };
        let site = Site {
            authority: &authority,
            rooted: authority.rooted(),
            plan: &locked_plan,
            skipped_writes: &skipped,
            apfs: None,
            control: &control,
            control_dir: &control_dir,
            root_real: authority.root_real().to_path_buf(),
            rescued: None,
            resolve_with: String::new(),
            rewrite_files: false,
        };
        let locked_res = verify_outcome(&site);
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&base);
        let err = locked_res.expect_err("unreadable directory must not fold in verify_outcome");
        assert_eq!(err.code, "restore/outcome-unverified", "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verify_outcome_does_not_fold_case_sensitive_child_inside_folding_parent_or_root() {
        use checkpoint_fs::NameSemantics;
        use sha2::{Digest, Sha256};

        let base = std::env::temp_dir().join(format!(
            "ckpt-verify-cs-child-in-fold-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("work");
        let control_dir = base.join("control");
        std::fs::create_dir_all(root.join("box/cs")).unwrap();
        std::fs::create_dir_all(root.join("cs")).unwrap();
        std::fs::create_dir_all(&control_dir).unwrap();

        let bytes = b"lower a\n";
        let digest: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        std::fs::write(root.join("box/cs/a.txt"), bytes).unwrap();
        std::fs::write(root.join("box/cs/A.txt"), b"leftover\n").unwrap();
        std::fs::write(root.join("cs/a.txt"), bytes).unwrap();
        std::fs::write(root.join("cs/A.txt"), b"leftover\n").unwrap();

        let control = PlatformRootedDir::open(&control_dir).unwrap();
        let skipped = HashSet::new();

        // Case A: CS root, `box/` is +F, `box/cs/` is -F (case-sensitive).
        let held = PlatformRootedDir::open(&root).unwrap();
        let authority = crate::LiveTreeAuthority::from_rooted(held, &root).unwrap();
        authority.set_dir_folds("box", true);
        authority.set_dir_folds("box/cs", false);
        let plan_a = super::super::RestorePlan {
            source_tip: None,
            delete_paths: vec!["box/cs/A.txt".into()],
            entries: vec![ManifestEntry::File {
                path: "box/cs/a.txt".into(),
                digest: digest.clone(),
                size: bytes.len() as u64,
                mode: None,
            }],
            store_root_real: None,
            floor_paths: vec![],
            protected_by_boundary: vec![],
            inert_by_boundary: vec![],
            root_override: None,
        };
        let site_a = Site {
            authority: &authority,
            rooted: authority.rooted(),
            plan: &plan_a,
            skipped_writes: &skipped,
            apfs: None,
            control: &control,
            control_dir: &control_dir,
            root_real: authority.root_real().to_path_buf(),
            rescued: None,
            resolve_with: String::new(),
            rewrite_files: false,
        };
        let err_a = verify_outcome(&site_a)
            .expect_err("box/cs (-F) inside box (+F) must refuse leftover box/cs/A.txt");
        assert_eq!(err_a.code, "restore/outcome-unverified", "{err_a}");

        // Case B: +F root, `cs/` is -F (case-sensitive).
        let held_b = PlatformRootedDir::open(&root).unwrap();
        let mut auth_b = crate::LiveTreeAuthority::from_rooted(held_b, &root).unwrap();
        auth_b.names = NameSemantics {
            case_insensitive: true,
            ..NameSemantics::default()
        };
        auth_b.set_dir_folds("cs", false);
        let plan_b = super::super::RestorePlan {
            delete_paths: vec!["cs/A.txt".into()],
            entries: vec![ManifestEntry::File {
                path: "cs/a.txt".into(),
                digest,
                size: bytes.len() as u64,
                mode: None,
            }],
            ..plan_a
        };
        let site_b = Site {
            authority: &auth_b,
            rooted: auth_b.rooted(),
            plan: &plan_b,
            skipped_writes: &skipped,
            apfs: None,
            control: &control,
            control_dir: &control_dir,
            root_real: auth_b.root_real().to_path_buf(),
            rescued: None,
            resolve_with: String::new(),
            rewrite_files: false,
        };
        let err_b = verify_outcome(&site_b)
            .expect_err("cs (-F) inside +F root must refuse leftover cs/A.txt");
        assert_eq!(err_b.code, "restore/outcome-unverified", "{err_b}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recreated_paths_build_does_not_probe_directories_on_large_tree() {
        let base = std::env::temp_dir().join(format!(
            "ckpt-verify-zero-probes-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("work");
        let mut owned = Vec::new();
        for i in 0..40 {
            let dir = format!("g{:02}/d{:02}", i / 10, i);
            std::fs::create_dir_all(root.join(&dir)).unwrap();
            let path = format!("{dir}/f{i:02}.txt");
            std::fs::write(root.join(&path), b"x").unwrap();
            owned.push(ManifestEntry::File {
                path,
                digest: "0".repeat(64),
                size: 1,
                mode: None,
            });
        }
        let held = PlatformRootedDir::open(&root).unwrap();
        let authority = crate::LiveTreeAuthority::from_rooted(held, &root).unwrap();
        let refs: Vec<&ManifestEntry> = owned.iter().collect();
        let _recreated = RecreatedPaths::new_for_authority(&authority, &refs);
        let probed = authority.probed_dir_count();
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(
            probed, 0,
            "RecreatedPaths::build must not probe every parent directory (probed {probed})"
        );
    }
}

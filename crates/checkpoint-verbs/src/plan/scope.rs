//! Scope widening, intersection, and unselectable-rescue guards shared by
//! restore planning and `take --abort`.

use std::collections::{HashMap, HashSet};

use checkpoint_capture::in_selection_for;
use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::ntfs::fold_for_ntfs;
use checkpoint_reconcile::{
    boundary_differs_by_case, candidate_collision_parents, LiveTreeAuthority, ReconcilePolicy,
    RestoreIntent, TreeManifest, TreeObservation,
};

use crate::interrupted::RestoreRun;

pub(crate) fn dedup_preserve_order(paths: &mut Vec<String>) {
    let mut seen = HashSet::with_capacity(paths.len());
    paths.retain(|path| seen.insert(path.clone()));
}

pub(crate) fn include_rescued_spellings(manifest: &TreeManifest, scope: &[String]) -> Vec<String> {
    let mut selection = scope.to_vec();
    if let Some((captured, resolved)) = manifest.scope().zip(manifest.resolved_selectors()) {
        for actual in resolved {
            let actual_folded = fold_for_ntfs(actual);
            for requested in captured {
                if requested == actual || fold_for_ntfs(requested) != actual_folded {
                    continue;
                }
                for path in scope {
                    if let Some(suffix) = path
                        .strip_prefix(requested)
                        .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))
                    {
                        selection.push(format!("{actual}{suffix}"));
                    }
                }
            }
        }
    }
    dedup_preserve_order(&mut selection);
    selection
}

/// Verify every widened spelling recorded in `intent.lineage.resolved_scope`
/// is supported by the content-addressed checkpoint or rescue manifest's
/// `resolved_selectors`, so tampering `restore-intent.json` cannot widen what
/// `--abort` or `--continue` touches.
pub(crate) fn validate_recorded_resolved_scope(
    recorded_resolved: &[String],
    supported: &[String],
    by_hand: Option<&str>,
) -> Result<(), CheckpointError> {
    let unsupported: Vec<&str> = recorded_resolved
        .iter()
        .map(String::as_str)
        .filter(|path| !supported.iter().any(|allowed| allowed == path))
        .collect();
    if unsupported.is_empty() {
        return Ok(());
    }
    let by_hand = by_hand
        .unwrap_or(
            "By hand: move restore/restore-intent.json in the store aside (rename it, keep it)",
        )
        .trim_end_matches('.');
    Err(error::refusal(
        "restore/record-scope-invalid",
        format!(
            "the interrupted restore's record names widened paths {unsupported:?} that are not \
             supported by the checkpoint's recorded spellings {supported:?}. {by_hand}. Nothing \
             was changed"
        ),
        JsonObject::from([(
            "scope",
            JsonValue::Array(
                recorded_resolved
                    .iter()
                    .map(|p| JsonValue::from(p.as_str()))
                    .collect(),
            ),
        )]),
    ))
}

fn selector_contains_folded(
    selector: &str,
    path: &str,
    mut dir_folds: impl FnMut(&str) -> bool,
) -> bool {
    if selector.is_empty() {
        return true;
    }
    let mut sel_parts = selector.split('/');
    let mut path_parts = path.split('/');
    let mut sel_prefix = String::new();
    let mut path_prefix = String::new();
    for s in &mut sel_parts {
        let Some(p) = path_parts.next() else {
            return false;
        };
        if s != p {
            if fold_for_ntfs(s) != fold_for_ntfs(p) {
                return false;
            }
            let folds = if sel_prefix == path_prefix {
                dir_folds(&sel_prefix)
            } else {
                dir_folds(&sel_prefix) || dir_folds(&path_prefix)
            };
            if !folds {
                return false;
            }
        }
        if !sel_prefix.is_empty() {
            sel_prefix.push('/');
            path_prefix.push('/');
        }
        sel_prefix.push_str(s);
        path_prefix.push_str(p);
    }
    true
}

pub(crate) fn restrict_restore_scope(
    recorded: Option<&[String]>,
    captured: Option<&[String]>,
    policy: &ReconcilePolicy,
    authority: &LiveTreeAuthority,
) -> Result<Option<Vec<String>>, CheckpointError> {
    let Some(recorded) = recorded else {
        return Ok(None); // The planner uses the manifest's scope.
    };
    let Some(captured) = captured else {
        return Ok(Some(recorded.to_vec()));
    };
    let contains = |paths: &[String], path: &str| {
        if policy.apfs_names.is_some() {
            return in_selection_for(paths, path, policy.apfs_names);
        }
        paths.iter().any(|sel| {
            selector_contains_folded(sel, path, |dir| {
                policy.fold_destination_dirs || authority.dir_proven_folds(dir)
            })
        })
    };
    let mut scope = Vec::new();
    for path in recorded
        .iter()
        .filter(|path| contains(captured, path))
        .chain(captured.iter().filter(|path| contains(recorded, path)))
    {
        scope.push(path.clone());
    }
    dedup_preserve_order(&mut scope);
    if scope.is_empty() {
        return Err(error::refusal(
            "restore/record-scope-invalid",
            "the restore's recorded selection and the checkpoint's scope do not overlap",
            JsonObject::new(),
        ));
    }
    Ok(Some(scope))
}

/// Refuse an `--abort` when a non-empty **scoped** rescue has entries that
/// could not be selected by the abort's scope (never silently restore 0 files
/// and mark the intent complete).
///
/// For an unscoped (legacy whole-tree) rescue (`manifest.scope().is_none()`),
/// selecting zero entries is normal when the selected paths did not exist
/// before the restore began.
pub(crate) fn refuse_unselectable_rescue(
    manifest: &TreeManifest,
    selectors: &[String],
    all_paths: &[String],
    selected_empty: bool,
    run: &RestoreRun,
) -> Result<(), CheckpointError> {
    if !run.is_abort()
        || run.empty_source
        || all_paths.is_empty()
        || !selected_empty
        || manifest.scope().is_none()
    {
        return Ok(());
    }
    let by_hand = run
        .by_hand
        .as_deref()
        .unwrap_or(
            "By hand: move restore/restore-intent.json in the store aside (rename it, keep it)",
        )
        .trim_end_matches('.');
    Err(error::refusal(
        "restore/record-scope-invalid",
        format!(
            "the rescue holds {} entry(s), but none could be selected for the recorded selection \
             {selectors:?}; refusing to finish `--abort` without restoring them. {by_hand}. \
             Nothing was changed",
            all_paths.len(),
        ),
        JsonObject::from([
            (
                "scope",
                JsonValue::Array(
                    selectors
                        .iter()
                        .map(|p| JsonValue::from(p.as_str()))
                        .collect(),
                ),
            ),
            ("rescue_entries", JsonValue::Int(all_paths.len() as i64)),
        ]),
    ))
}

/// Below a root that does not fold boundaries, a directory still may
/// (`chattr +F` on ext4, f2fs, tmpfs; W24). Probe ONLY paths whose boundary
/// verdict actually differs by case (`boundary_differs_by_case`) so ordinary
/// trees make zero subdirectory probes.
pub(crate) fn collect_boundary_folding_dirs(
    authority: &LiveTreeAuthority,
    manifest: &TreeManifest,
    observation: &TreeObservation,
    policy: &ReconcilePolicy,
) -> Vec<String> {
    if policy.apfs_names.is_some() || policy.fold_boundaries || !authority.can_probe_subdirs() {
        return Vec::new();
    }
    let mut folding: Vec<String> = manifest
        .entries()
        .iter()
        .map(|entry| entry.path())
        .chain(observation.entries.iter().map(|entry| entry.path()))
        .chain(observation.specials.iter().map(|entry| entry.path.as_str()))
        .filter(|rel| boundary_differs_by_case(policy, rel) && authority.folds_under(rel))
        .filter_map(|rel| rel.rsplit_once('/').map(|(dir, _)| dir.to_string()))
        .collect();
    folding.sort();
    folding.dedup();
    folding
}

/// Discover directories PROVEN to fold case for destination matching, probing
/// ONLY parent directories where an in-scope manifest entry and an observed
/// destination entry actually share a folded directory + exact leaf with
/// differing directory spellings.
///
/// Ordinary trees with no case-differing directory spellings make ZERO
/// directory probes; filesystems that cannot have per-directory folding return
/// immediately in O(1); `uncertain`, `may_fold_case`, and unreadable dirs
/// never widen matching.
pub(crate) fn collect_destination_folding_dirs(
    authority: &LiveTreeAuthority,
    manifest: &TreeManifest,
    observation: &TreeObservation,
    effective_scope: Option<&[String]>,
    apfs_names: Option<checkpoint_fs::apfs::ApfsNamePolicy>,
) -> Vec<String> {
    if apfs_names.is_some() || !authority.can_probe_subdirs() {
        return Vec::new();
    }
    let mut manifest_by_folded: HashMap<(String, &str), Vec<&str>> = HashMap::new();
    for entry in manifest.entries() {
        let rel = entry.path();
        if effective_scope.is_some_and(|selectors| !in_selection_for(selectors, rel, apfs_names)) {
            continue;
        }
        let Some((parent, leaf)) = rel.rsplit_once('/') else {
            continue;
        };
        manifest_by_folded
            .entry((fold_for_ntfs(parent), leaf))
            .or_default()
            .push(parent);
    }
    if manifest_by_folded.is_empty() {
        return Vec::new();
    }
    let mut candidate_parents = HashSet::new();
    for entry in &observation.entries {
        let Some((dest_parent, leaf)) = entry.path().rsplit_once('/') else {
            continue;
        };
        let Some(manifest_parents) = manifest_by_folded.get(&(fold_for_ntfs(dest_parent), leaf))
        else {
            continue;
        };
        for &man_parent in manifest_parents {
            if man_parent == dest_parent {
                continue;
            }
            let mut dest_prefix = String::new();
            for (m_part, d_part) in man_parent.split('/').zip(dest_parent.split('/')) {
                if m_part != d_part {
                    candidate_parents.insert(dest_prefix.clone());
                }
                if !dest_prefix.is_empty() {
                    dest_prefix.push('/');
                }
                dest_prefix.push_str(d_part);
            }
        }
    }
    let mut folding: Vec<String> = candidate_parents
        .into_iter()
        .filter(|dir| authority.dir_proven_folds(dir))
        .collect();
    folding.sort();
    folding
}

/// Discover parent directories (or nearest existing ancestors of to-be-created
/// directories) PROVEN to fold case for manifest case-collision checks on
/// per-directory-casefold filesystems.
///
/// Ordinary manifests with no case-colliding pairs return immediately with
/// ZERO directory probes.
pub(crate) fn collect_collision_folding_dirs(
    authority: &LiveTreeAuthority,
    manifest: &TreeManifest,
    effective_scope: Option<&[String]>,
    apfs_names: Option<checkpoint_fs::apfs::ApfsNamePolicy>,
) -> Vec<String> {
    if apfs_names.is_some() || !authority.supports_per_dir_casefold() {
        return Vec::new();
    }
    let paths: Vec<&str> = manifest
        .entries()
        .iter()
        .map(|entry| entry.path())
        .filter(|rel| {
            effective_scope.is_none_or(|selectors| in_selection_for(selectors, rel, apfs_names))
        })
        .collect();
    let candidates = candidate_collision_parents(&paths);
    if candidates.is_empty() {
        return Vec::new();
    }
    candidates
        .into_iter()
        .filter(|dir| authority.dir_or_nearest_ancestor_proven_folds(dir))
        .collect()
}

/// Resolve the undo-eligible paths recorded in `intent` onto the live tree,
/// skipping boundary-protected paths and honoring whether `intent` recorded
/// exact written spellings or raw checkpoint spellings.
pub(crate) fn collect_undo_paths(
    authority: &LiveTreeAuthority,
    manifest: &TreeManifest,
    policy: &ReconcilePolicy,
    intent: &RestoreIntent,
) -> Result<Vec<String>, CheckpointError> {
    let mut seen = HashSet::new();
    let mut raw = Vec::new();
    for path in intent.planned_writes.iter().chain(&intent.planned_deletes) {
        if policy.boundary_for(path).is_none() && seen.insert(path.as_str()) {
            raw.push(path.clone());
        }
    }
    let exact_leaf = intent
        .lineage
        .as_ref()
        .is_some_and(|lineage| lineage.resolved_planned_paths);
    authority.resolve_undo_paths_for(&raw, exact_leaf, |path| manifest.contains(path))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use checkpoint_format::ContentHash;
    use checkpoint_fs::PlatformRootedDir;
    use checkpoint_reconcile::{ManifestEntry, ObservedEntry};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn collect_folding_dirs_skips_matching_dirs_without_probing_unreadable_entries() {
        let base = std::env::temp_dir().join(format!(
            "ckpt-scope-zero-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("work");
        std::fs::create_dir_all(root.join("g00/locked")).unwrap();
        std::fs::create_dir_all(root.join("2026/dir")).unwrap();
        std::fs::write(root.join("g00/locked/a.txt"), b"x").unwrap();
        std::fs::write(root.join("2026/dir/a.txt"), b"x").unwrap();
        // Make `g00/locked` unreadable: because `g00/locked/a.txt` has the
        // exact same spelling in manifest and observation, destination-folding
        // collection must NOT probe `g00/locked` (and must never fail open!).
        let locked = root.join("g00/locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let held = PlatformRootedDir::open(&root).unwrap();
        let mut authority = LiveTreeAuthority::from_rooted(held, &root).unwrap();
        authority.set_per_dir_casefold_root_for_test(false);
        let hash = ContentHash::new("a".repeat(64)).unwrap();

        // Phase 1: 10 matching subdirectories plus an unreadable one -> ZERO
        // directory probes when manifest and observation spellings match.
        let mut matching_manifest = vec![ManifestEntry::File {
            path: "g00/locked/a.txt".into(),
            hash: Some(hash.to_string()),
            size: Some(1),
            mode: None,
        }];
        let mut matching_obs = vec![ObservedEntry::File {
            path: "g00/locked/a.txt".into(),
            hash: Some(hash.clone()),
            size: 1,
            mode: None,
        }];
        for idx in 0..10 {
            let rel = format!("d{idx:02}/f.txt");
            std::fs::create_dir_all(root.join(format!("d{idx:02}"))).unwrap();
            std::fs::write(root.join(&rel), b"x").unwrap();
            matching_manifest.push(ManifestEntry::File {
                path: rel.clone(),
                hash: Some(hash.to_string()),
                size: Some(1),
                mode: None,
            });
            matching_obs.push(ObservedEntry::File {
                path: rel,
                hash: Some(hash.clone()),
                size: 1,
                mode: None,
            });
        }
        let all_match_manifest =
            TreeManifest::new(None, vec![], None, matching_manifest.clone()).unwrap();
        let all_match_obs = TreeObservation {
            root_id: None,
            entries: matching_obs.clone(),
            specials: vec![],
        };
        let zero_dest = collect_destination_folding_dirs(
            &authority,
            &all_match_manifest,
            &all_match_obs,
            None,
            None,
        );
        let zero_boundary = collect_boundary_folding_dirs(
            &authority,
            &all_match_manifest,
            &all_match_obs,
            &ReconcilePolicy::for_live_destination(ReconcilePolicy::default(), &authority),
        );
        assert!(zero_dest.is_empty(), "got {zero_dest:?}");
        assert!(zero_boundary.is_empty(), "got {zero_boundary:?}");
        assert_eq!(
            authority.probed_dir_count(),
            0,
            "all-matching tree must probe ZERO parent directories"
        );

        // Phase 2: introduce ONE case-differing parent (`2026/Dir` vs `2026/dir`).
        // Only `"2026"` may be probed — never the other 11 matching dirs.
        matching_manifest.push(ManifestEntry::File {
            path: "2026/Dir/a.txt".into(),
            hash: Some(hash.to_string()),
            size: Some(1),
            mode: None,
        });
        matching_obs.push(ObservedEntry::File {
            path: "2026/dir/a.txt".into(),
            hash: Some(hash),
            size: 1,
            mode: None,
        });
        let manifest = TreeManifest::new(None, vec![], None, matching_manifest).unwrap();
        let observation = TreeObservation {
            root_id: None,
            entries: matching_obs,
            specials: vec![],
        };

        let dest_folding =
            collect_destination_folding_dirs(&authority, &manifest, &observation, None, None);
        let boundary_folding = collect_boundary_folding_dirs(
            &authority,
            &manifest,
            &observation,
            &ReconcilePolicy::for_live_destination(ReconcilePolicy::default(), &authority),
        );
        let probes = authority.probed_dir_count();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(
            probes, 1,
            "only the single case-differing parent (`2026`) should be probed, not all 12 dirs"
        );
        assert!(
            dest_folding.is_empty(),
            "matching CS dirs and unreadable dirs must never be treated as folding; got {dest_folding:?}"
        );
        assert!(
            boundary_folding.is_empty(),
            "ordinary non-boundary paths must not trigger boundary probes; got {boundary_folding:?}"
        );
    }

    #[test]
    fn restrict_restore_scope_folds_on_per_dir_casefold_parent_not_cs_child() {
        let base = std::env::temp_dir().join(format!(
            "ckpt-scope-restrict-per-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("work");
        std::fs::create_dir_all(root.join("cs")).unwrap();
        let held = PlatformRootedDir::open(&root).unwrap();
        let mut authority = LiveTreeAuthority::from_rooted(held, &root).unwrap();
        // Simulate a `+F` ext4 root with a `-F` `cs/` child.
        authority.set_per_dir_casefold_root_for_test(true);
        authority.set_dir_folds_for_test("cs", false);
        let policy = ReconcilePolicy::default().for_live_destination(&authority);
        assert!(
            !policy.fold_destination_dirs,
            "per-dir-casefold forces fold_destination_dirs=false"
        );

        let overlap = restrict_restore_scope(
            Some(&["Dir".to_string()]),
            Some(&["dir".to_string()]),
            &policy,
            &authority,
        )
        .expect("recorded ['Dir'] vs manifest ['dir'] must overlap on a +F root");
        assert_eq!(overlap, Some(vec!["Dir".to_string(), "dir".to_string()]));

        let err = restrict_restore_scope(
            Some(&["cs/A.txt".to_string()]),
            Some(&["cs/a.txt".to_string()]),
            &policy,
            &authority,
        )
        .expect_err("recorded ['cs/A.txt'] vs manifest ['cs/a.txt'] must NOT overlap in -F cs/");
        assert_eq!(err.code, "restore/record-scope-invalid");

        // Also check a CS root with a +F subfolder `box/`.
        authority.set_per_dir_casefold_root_for_test(false);
        authority.set_dir_folds_for_test("box", true);
        let cs_policy = ReconcilePolicy::default().for_live_destination(&authority);
        let box_overlap = restrict_restore_scope(
            Some(&["box/Dir".to_string()]),
            Some(&["box/dir".to_string()]),
            &cs_policy,
            &authority,
        )
        .expect("recorded ['box/Dir'] vs manifest ['box/dir'] must overlap inside +F box/");
        assert_eq!(
            box_overlap,
            Some(vec!["box/Dir".to_string(), "box/dir".to_string()])
        );
        let top_err = restrict_restore_scope(
            Some(&["Dir".to_string()]),
            Some(&["dir".to_string()]),
            &cs_policy,
            &authority,
        )
        .expect_err("recorded ['Dir'] vs manifest ['dir'] must NOT overlap on CS root");
        assert_eq!(top_err.code, "restore/record-scope-invalid");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn per_dir_casefold_allows_cs_child_case_pair_on_folding_root() {
        let base = std::env::temp_dir().join(format!(
            "ckpt-scope-collision-per-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("work");
        std::fs::create_dir_all(root.join("cs")).unwrap();
        let held = PlatformRootedDir::open(&root).unwrap();
        let mut authority = LiveTreeAuthority::from_rooted(held, &root).unwrap();
        authority.set_per_dir_casefold_root_for_test(true);
        authority.set_dir_folds_for_test("cs", false);

        let hash = ContentHash::new("a".repeat(64)).unwrap();
        let make_manifest = |paths: &[&str]| {
            TreeManifest::new(
                None,
                vec![],
                None,
                paths
                    .iter()
                    .map(|p| ManifestEntry::File {
                        path: (*p).into(),
                        hash: Some(hash.to_string()),
                        size: Some(1),
                        mode: None,
                    })
                    .collect(),
            )
            .unwrap()
        };
        let obs = TreeObservation {
            root_id: None,
            entries: vec![],
            specials: vec![],
        };

        // 1. cs/{a.txt, A.txt} inside existing -F cs/ under +F root -> ALLOWED.
        let cs_manifest = make_manifest(&["cs/a.txt", "cs/A.txt"]);
        let mut policy = ReconcilePolicy::default().for_live_destination(&authority);
        policy.collision_folding_dirs =
            collect_collision_folding_dirs(&authority, &cs_manifest, None, None);
        let rp = checkpoint_reconcile::plan_reconcile(&cs_manifest, &obs, &policy).expect(
            "cs/{a.txt,A.txt} in a -F subdir under a +F root must not refuse case-collision",
        );
        assert_eq!(rp.effects.len(), 2);

        // 2. Top-level {a.txt, A.txt} directly in +F root -> REFUSED.
        let root_manifest = make_manifest(&["a.txt", "A.txt"]);
        let mut policy = ReconcilePolicy::default().for_live_destination(&authority);
        policy.collision_folding_dirs =
            collect_collision_folding_dirs(&authority, &root_manifest, None, None);
        let err = checkpoint_reconcile::plan_reconcile(&root_manifest, &obs, &policy).unwrap_err();
        assert_eq!(err.code, "files/case-collision");

        // 3. New subdir `newdir/{a.txt, A.txt}` inherits +F from root -> REFUSED.
        let inherited_manifest = make_manifest(&["newdir/a.txt", "newdir/A.txt"]);
        let mut policy = ReconcilePolicy::default().for_live_destination(&authority);
        policy.collision_folding_dirs =
            collect_collision_folding_dirs(&authority, &inherited_manifest, None, None);
        let err =
            checkpoint_reconcile::plan_reconcile(&inherited_manifest, &obs, &policy).unwrap_err();
        assert_eq!(err.code, "files/case-collision");

        let _ = std::fs::remove_dir_all(&base);
    }
}

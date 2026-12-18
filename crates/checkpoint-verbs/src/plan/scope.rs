//! Scope widening, intersection, and unselectable-rescue guards shared by
//! restore planning and `take --abort`.

use std::collections::HashSet;

use checkpoint_capture::in_selection_for;
use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::ntfs::fold_for_ntfs;
use checkpoint_reconcile::{
    boundary_differs_by_case, LiveTreeAuthority, ReconcilePolicy, RestoreIntent, TreeManifest,
    TreeObservation,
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

/// `selector` selects `path` once both are folded component by component
/// (a whole-volume case-insensitive destination).
fn selector_contains_folded(selector: &str, path: &str) -> bool {
    if selector.is_empty() {
        return true;
    }
    let mut path_parts = path.split('/');
    selector.split('/').all(|s| {
        path_parts
            .next()
            .is_some_and(|p| s == p || fold_for_ntfs(s) == fold_for_ntfs(p))
    })
}

pub(crate) fn restrict_restore_scope(
    recorded: Option<&[String]>,
    captured: Option<&[String]>,
    policy: &ReconcilePolicy,
) -> Result<Option<Vec<String>>, CheckpointError> {
    let Some(recorded) = recorded else {
        return Ok(None); // The planner uses the manifest's scope.
    };
    let Some(captured) = captured else {
        return Ok(Some(recorded.to_vec()));
    };
    let contains = |paths: &[String], path: &str| {
        if policy.apfs_names.is_none() && policy.fold_destination_dirs {
            return paths.iter().any(|sel| selector_contains_folded(sel, path));
        }
        in_selection_for(paths, path, policy.apfs_names)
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
    if policy.apfs_names.is_some()
        || policy.fold_boundaries
        || !authority.supports_per_dir_casefold()
    {
        return Vec::new();
    }
    let mut folding: Vec<String> = manifest
        .entries()
        .iter()
        .map(|entry| entry.path())
        .chain(observation.entries.iter().map(|entry| entry.path()))
        .chain(observation.specials.iter().map(|entry| entry.path.as_str()))
        .filter(|rel| boundary_differs_by_case(policy, rel) && authority.folds_under(rel))
        // A top-level name's directory is the root (`""`, which covers every
        // path).
        .map(|rel| {
            rel.rsplit_once('/')
                .map_or_else(String::new, |(dir, _)| dir.to_string())
        })
        .collect();
    folding.sort();
    folding.dedup();
    folding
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

    /// A root that folds (asked live) lists itself, `""`, for a top-level
    /// name whose boundary differs by case: a `.GIT` at the root is the
    /// `.git` boundary there.
    #[test]
    fn a_folding_root_is_listed_for_a_top_level_boundary_variant() {
        let base = std::env::temp_dir().join(format!(
            "ckpt-verbs-folding-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = checkpoint_testdir::TestDir::adopt(base.clone());
        let rooted = checkpoint_fs::PlatformRootedDir::open(&base).unwrap();
        let mut authority = LiveTreeAuthority::from_rooted(rooted, &base).unwrap();
        authority.set_per_dir_casefold_root_for_test(false);
        authority.set_dir_folds_for_test("", true);
        let manifest = TreeManifest::new(
            None,
            vec![],
            None,
            vec![checkpoint_reconcile::ManifestEntry::File {
                path: ".GIT".into(),
                hash: None,
                size: None,
                mode: None,
            }],
        )
        .unwrap();
        let policy = ReconcilePolicy::default();
        let folding = collect_boundary_folding_dirs(
            &authority,
            &manifest,
            &TreeObservation::empty(),
            &policy,
        );
        assert_eq!(folding, [""]);
        std::fs::remove_dir_all(base).unwrap();
    }
}

//! Scope widening, intersection, and unselectable-rescue guards shared by
//! restore planning and `take --abort`.

use checkpoint_capture::in_selection_for;
use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::ntfs::fold_for_ntfs;
use checkpoint_reconcile::{ReconcilePolicy, TreeManifest};

use crate::interrupted::RestoreRun;

pub(crate) fn dedup_preserve_order(paths: &mut Vec<String>) {
    let mut seen = Vec::with_capacity(paths.len());
    paths.retain(|path| {
        if seen.contains(path) {
            false
        } else {
            seen.push(path.clone());
            true
        }
    });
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

pub(crate) fn include_recorded_resolved_spellings(
    selection: &mut Vec<String>,
    recorded_scope: Option<&[String]>,
    recorded_resolved: Option<&[String]>,
) {
    let Some((recorded, resolved)) = recorded_scope.zip(recorded_resolved) else {
        return;
    };
    let existing = selection.clone();
    for actual in resolved {
        let actual_folded = fold_for_ntfs(actual);
        for requested in recorded {
            if requested == actual || fold_for_ntfs(requested) != actual_folded {
                continue;
            }
            for path in &existing {
                if let Some(suffix) = path
                    .strip_prefix(requested)
                    .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))
                {
                    selection.push(format!("{actual}{suffix}"));
                }
            }
        }
    }
    dedup_preserve_order(selection);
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
    let fold = policy.apfs_names.is_none() && policy.fold_destination_dirs;
    let left = fold.then(|| {
        recorded
            .iter()
            .map(|path| fold_for_ntfs(path))
            .collect::<Vec<_>>()
    });
    let right = fold.then(|| {
        captured
            .iter()
            .map(|path| fold_for_ntfs(path))
            .collect::<Vec<_>>()
    });
    let contains = |paths: &[String], path: &str| {
        let folded = fold.then(|| fold_for_ntfs(path));
        in_selection_for(paths, folded.as_deref().unwrap_or(path), policy.apfs_names)
    };
    let mut scope = Vec::new();
    for path in recorded
        .iter()
        .filter(|path| contains(right.as_deref().unwrap_or(captured), path))
        .chain(
            captured
                .iter()
                .filter(|path| contains(left.as_deref().unwrap_or(recorded), path)),
        )
    {
        if !scope.contains(path) {
            scope.push(path.clone());
        }
    }
    if scope.is_empty() {
        return Err(error::refusal(
            "restore/record-scope-invalid",
            "the restore's recorded selection and the checkpoint's scope do not overlap",
            JsonObject::new(),
        ));
    }
    Ok(Some(scope))
}

/// Refuse an `--abort` when a non-empty rescue has entries that could not be
/// selected by the abort's scope (never silently restore 0 files and mark the
/// intent complete).
///
/// For a scoped rescue (`manifest.scope().is_some()`), every entry in the
/// rescue was captured for that scope, so selecting zero of them is always a
/// mismatch. For a legacy whole-tree rescue (`manifest.scope().is_none()`),
/// refuse if any rescue entry matches `selectors` under case folding.
pub(crate) fn refuse_unselectable_rescue(
    manifest: &TreeManifest,
    selectors: &[String],
    all_paths: &[String],
    selected_empty: bool,
    run: &RestoreRun,
) -> Result<(), CheckpointError> {
    if !run.is_abort() || run.empty_source || all_paths.is_empty() || !selected_empty {
        return Ok(());
    }
    let has_folded_match = || {
        let folded_selectors: Vec<String> = selectors.iter().map(|s| fold_for_ntfs(s)).collect();
        all_paths
            .iter()
            .any(|path| in_selection_for(&folded_selectors, &fold_for_ntfs(path), None))
    };
    if manifest.scope().is_none() && !has_folded_match() {
        return Ok(());
    }
    let by_hand = run.by_hand.as_deref().unwrap_or(
        "By hand: move restore/restore-intent.json in the store aside (rename it, keep it)",
    );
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

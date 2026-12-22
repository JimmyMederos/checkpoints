//! The live tree as a restore plan sees it.

use std::path::{Path, PathBuf};

use checkpoint_capture::ignore::{in_selection_for, intersects_selection_for};
use checkpoint_capture::payload::root_identity;
use checkpoint_capture::walk::{Boundary, WalkEntryKind};
use checkpoint_capture::IgnoreSet;
use checkpoint_format::{error, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_reconcile::ignored::IgnoredPaths;
use checkpoint_reconcile::manifest::{ObservedEntry, SpecialEntry, SpecialKind, TreeObservation};

/// Observe the live tree through rooted authority, mirroring diff/tree.rs
/// `observe_tree`: links recorded AS LINKS and never followed, files
/// stream-hashed under the role budget with unreadable content named (never
/// treated as unchanged), specials named separately, and what the
/// checkpoint's ignore rules cover named but not looked at (`ignored`). Any
/// observation failure refuses typed `verbs/observe-failed` naming the path.
/// Observe through a handle the CALLER already owns — never open the root
/// by name again (a name can be swapped between open and walk; a witnessed
/// handle cannot).
pub(super) fn observe_tree_through(
    authority: &checkpoint_reconcile::LiveTreeAuthority,
    target_path: &Path,
    real_root: &Path,
    store_root_real: Option<&Path>,
    floor_paths: &[PathBuf],
    scope: Option<&[String]>,
    ignored: IgnoredPaths<'_>,
) -> Result<TreeObservation, CheckpointError> {
    let apfs = authority.apfs_names();
    let walk = || -> Result<TreeObservation, CheckpointError> {
        // The walk and every hash go THROUGH the owned authority's read-only
        // doors — the root is never re-opened by name. `ignored` applies the
        // checkpoint's rules, so the walk itself has none.
        let mut boundary = Boundary::new(real_root).with_floor_paths(floor_paths.to_vec());
        if let Some(store) = store_root_real {
            boundary = boundary.with_store_root(store);
        }
        let walked = authority.walk_observed_matching(&boundary, &IgnoreSet::none(), &|path| {
            scope.is_none_or(|selectors| intersects_selection_for(selectors, path, apfs))
                && ignored.looks_at(path)
        })?;

        let mut dest = TreeObservation {
            root_id: Some(root_identity(target_path)),
            entries: Vec::with_capacity(walked.entries.len()),
            specials: Vec::with_capacity(walked.skipped.len()),
            ignored: ignored.into_left_out(),
            nested_worktrees: walked.nested_worktrees,
        };
        // What may be somebody else's worktree is left alone like one: its
        // files are neither read nor planned.
        let unclear = walked.unclear_worktrees;
        let may_be_foreign = |path: &str| {
            let mut above = path;
            while let Some((dir, _)) = above.rsplit_once('/') {
                if unclear.iter().any(|worktree| worktree == dir) {
                    return true;
                }
                above = dir;
            }
            false
        };
        for entry in walked.entries {
            if !unclear.is_empty() && may_be_foreign(&entry.path) {
                continue;
            }
            if scope.is_some_and(|selectors| !in_selection_for(selectors, &entry.path, apfs)) {
                continue;
            }
            match entry.kind {
                WalkEntryKind::Link { target } => dest.entries.push(ObservedEntry::Link {
                    path: entry.path,
                    target,
                }),
                WalkEntryKind::File { size, mode } => {
                    // Stream-hash under the capture ceiling; bytes discarded.
                    let hash = match authority.hash_file_observed(&entry.path) {
                        // Existed at listing time, gone by read time: NOT
                        // PROVEN — the planner fails closed to "write it".
                        Ok(Some(hex)) => ContentHash::new(hex).ok(),
                        Ok(None) => None,
                        Err(_) => None,
                    };
                    dest.entries.push(ObservedEntry::File {
                        path: entry.path,
                        size,
                        hash,
                        mode,
                    });
                }
            }
        }
        for skipped in walked.skipped {
            if !unclear.is_empty() && may_be_foreign(&skipped.path) {
                continue;
            }
            dest.specials.push(SpecialEntry {
                path: skipped.path,
                kind: SpecialKind::from_capture_label(&skipped.kind),
            });
        }
        dest.nested_worktrees.extend(unclear);
        Ok(dest)
    };

    walk().map_err(|err| {
        error::refusal(
            "verbs/observe-failed",
            format!(
                "could not observe the live tree at {} ({}: {})",
                target_path.display(),
                err.code,
                err.message
            ),
            JsonObject::from([("path", JsonValue::from(target_path.display().to_string()))]),
        )
    })
}

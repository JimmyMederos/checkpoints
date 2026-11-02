//! Resolve-before-touch laws (the unlink resolution and its write twin).
//!
//! The subtlety these exist for: checking the target is not enough. A
//! PARENT swapped for a link moves the target out of the root without
//! touching its own name. So the parent chain resolves with realpath —
//! following links deliberately, because we ask "where does this path
//! REALLY land" — and the final component is appended WITHOUT resolution,
//! so a link AT the target is unlinked as a link, never followed.
//!
//! Containment AND protected-boundary are asked of the RESOLVED path; both
//! sit inside the root in ordinary layouts, so either alone was a real
//! escape.

use checkpoint_format::JsonValue;

use std::path::{Component, Path, PathBuf};

use checkpoint_fs::backend::HandleIdentity;

/// Protected directory segments: ANY path segment matching one of
/// these names is a boundary, wherever it sits under the root.
pub const PROTECTED_DIR_NAMES: &[&str] = &checkpoint_format::layout::VCS_METADATA_NAMES;

/// Why an unlink at `rel_path` may not proceed, or how it may.
#[derive(Debug, Clone, PartialEq)]
pub enum UnlinkResolution {
    /// Parent chain already gone — the entry is gone with it. Not an error:
    /// a resumed restore re-walks its own delete list.
    Gone,
    /// The RESOLVED landing place left the root.
    Escaped { resolved: PathBuf },
    /// Inside the root but behind a boundary (checkpoint store root, state
    /// floor, or a protected directory name).
    Protected { resolved: PathBuf, boundary: String },
    /// The plan never lists directories; reaching here means the tree
    /// changed shape underneath us. Refuse rather than invent recursion.
    Directory { resolved: PathBuf },
    /// Observation itself failed THROUGH THE HANDLE (unreadable chain,
    /// raced removal mid-walk): the ceremony must NAME what it could not
    /// measure — never silently drop the target.
    CannotTell {
        error: checkpoint_format::CheckpointError,
    },
    /// Clear to unlink. Size comes from THIS lstat and nowhere else — the
    /// ceremony's byte totals are measurable only from the real filesystem,
    /// structurally impossible to fake from plan rows.
    Ok {
        resolved: PathBuf,
        is_link: bool,
        size: u64,
    },
}

pub(crate) fn boundary_for(
    resolved: &Path,
    root_real: &Path,
    store_root_real: Option<&Path>,
    floor_paths: &[PathBuf],
) -> Option<String> {
    // Boundaries compare names under NTFS's case fold on every platform
    // (docs/HAZARDS.md W23): the same rule as the planner's BoundaryPolicy.
    // Containment (`is_inside_dir`) never folds: a fold there would call
    // more places inside, the unsafe direction.
    if let Some(store) = store_root_real {
        if is_inside_dir_any_case(store, resolved) {
            return Some("checkpoint-store".to_string());
        }
    }
    for floor in floor_paths {
        if is_inside_dir_any_case(floor, resolved) {
            return Some("state-lane-floor".to_string());
        }
    }
    let rel = resolved.strip_prefix(root_real).unwrap_or(resolved);
    let names: Vec<String> = rel
        .components()
        .filter_map(|segment| match segment {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    checkpoint_fs::ntfs::protected_metadata_name_any_case(&names.join("/")).map(str::to_string)
}

/// [`boundary_for`] for a path about to be WRITTEN. A name being created
/// comes from the manifest, and on Windows an 8.3 alias in it reaches
/// whatever the volume named it for (`GIT~1` is `.git`, W23). The planner
/// refuses these before anything changes on an NTFS destination; this is the
/// executor's own copy of that rule. Deletes and husks use [`boundary_for`]:
/// their names come from a directory listing, which spells the long name.
pub(crate) fn write_boundary_for(
    resolved: &Path,
    root_real: &Path,
    store_root_real: Option<&Path>,
    floor_paths: &[PathBuf],
) -> Option<String> {
    if let Some(boundary) = boundary_for(resolved, root_real, store_root_real, floor_paths) {
        return Some(boundary);
    }
    let rel = resolved.strip_prefix(root_real).unwrap_or(resolved);
    let alias = rel.components().any(|segment| match segment {
        Component::Normal(name) => checkpoint_fs::ntfs::may_be_short_name(&name.to_string_lossy()),
        _ => false,
    });
    (cfg!(windows) && alias).then(|| "possible-8.3-short-name".to_string())
}

/// [`is_inside_dir`] with each component compared under the NTFS fold. For
/// boundaries only.
fn is_inside_dir_any_case(dir: &Path, candidate: &Path) -> bool {
    let mut got = candidate.components();
    dir.components().all(|want| match (want, got.next()) {
        (Component::Normal(a), Some(Component::Normal(b))) => {
            checkpoint_fs::ntfs::same_name_any_case(&a.to_string_lossy(), &b.to_string_lossy())
        }
        (a, Some(b)) => a == b,
        (_, None) => false,
    })
}

/// `isInsideDir`: true when candidate IS the dir or sits beneath it.
pub fn is_inside_dir(dir: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(dir).is_ok()
}

/// Decide, IMMEDIATELY BEFORE UNLINKING, whether this path may be unlinked.
/// `authority` proves which live tree we act on; `rel_path` is `/`-separated
/// relative to its REAL root; `store_root_real`/`floor_paths` must arrive
/// ALREADY RESOLVED by the same realpath the targets use (a store reached
/// through a link compares unequal to where the unlink lands).
///
/// HANDLE-RELATIVE OBSERVATION: every existence
/// and type question is asked of the OWNED rooted handle's component walk —
/// never ambient std::fs on the root's NAME. A renamed/replaced root after
/// authority acquisition cannot leak a different tree into the measurement,
/// because the handle holds the witnessed inode, not a path.
/// OBSERVATION-ONLY: pure metadata reads through the owned
/// handle — no mkdir/unlink/chmod exists on this path.
pub fn resolve_for_unlink(
    authority: &crate::LiveTreeAuthority,
    rel_path: &str,
    store_root_real: Option<&Path>,
    floor_paths: &[PathBuf],
) -> UnlinkResolution {
    use checkpoint_fs::backend::EntryKind;
    let root_real = authority.root_real();
    let rooted = authority.rooted();
    let norm = rel_path.replace('\\', "/");
    let full_rel = norm.trim_matches('/');
    // Display path for refusal rows (the handle itself never needs it).
    let display = |rel: &str| root_real.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let cannot_tell =
        |e: checkpoint_format::CheckpointError| UnlinkResolution::CannotTell { error: e };

    let parts: Vec<&str> = full_rel.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return cannot_tell(checkpoint_format::error::refusal(
            "restore/invalid-delete-path",
            "delete path resolves to the restore root itself",
            checkpoint_format::JsonObject::from([("path", JsonValue::from(rel_path))]),
        ));
    }

    // PARENT CHAIN through the handle, component by component: absence at
    // any depth means Gone; anything that is not a real directory means the
    // target cannot exist as described (Gone-with-parent); a walk REFUSAL
    // (symlink descent etc.) is CannotTell carrying the typed error.
    for i in 1..parts.len() {
        let prefix = parts[..i].join("/");
        match rooted.metadata(&prefix) {
            Ok(Some(meta)) if meta.kind == EntryKind::Dir => {}
            // R-G4-1: a symlinked ancestor means the target may live
            // OUTSIDE the root and the handle will not reveal where it
            // lands. Refusing beats classifying — and beats the LIE of
            // "gone", which would let an outside file vanish from the
            // ceremony entirely.
            Ok(Some(meta)) if meta.kind == EntryKind::Symlink => {
                return cannot_tell(checkpoint_format::error::refusal(
                    "fs/type-mismatch",
                    format!("ancestor component {prefix:?} is a symlink; the owned handle will not reveal where it lands"),
                    checkpoint_format::JsonObject::from([(
                        "path",
                        JsonValue::from(prefix.as_str()),
                    )]),
                ));
            }
            // RULE: a REGULAR
            // FILE or special where an ancestor directory should be makes
            // every deeper child PROVABLY absent under this name — the
            // realpath(parent) answers ENOTDIR ("no such directory
            // here"), which is absence, not "cannot inspect". Nothing can
            // hide outside the root behind a plain file. Gone is deliberate.
            Ok(Some(_)) => return UnlinkResolution::Gone,
            Ok(None) => return UnlinkResolution::Gone,
            Err(e) => return cannot_tell(e),
        }
    }

    // Boundaries are asked BEFORE existence: a gone file behind a
    // boundary is still a boundary fact.
    let resolved = display(full_rel);
    if let Some(boundary) = boundary_for(&resolved, root_real, store_root_real, floor_paths) {
        return UnlinkResolution::Protected { resolved, boundary };
    }

    // FINAL component WITHOUT resolution: the handle's metadata lstats the
    // leaf — a link is a thing, never its target.
    match rooted.metadata(full_rel) {
        Ok(None) => UnlinkResolution::Gone,
        Ok(Some(meta)) => {
            if meta.kind == EntryKind::Dir {
                return UnlinkResolution::Directory { resolved };
            }
            // Containment is guaranteed by the walk itself.
            UnlinkResolution::Ok {
                is_link: meta.kind == EntryKind::Symlink,
                size: meta.len,
                resolved,
            }
        }
        Err(e) => cannot_tell(e),
    }
}

/// Identity witness helper for callers that need to prove their store root
/// matches the handle they opened it through.
pub fn witnessed_identity(rooted: &checkpoint_fs::PlatformRootedDir) -> HandleIdentity {
    rooted.identity()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// HAZARDS W23: the executor's own boundary check (the one every delete,
    /// write and husk asks immediately before acting) compared names byte
    /// for byte, so `.GIT` and `.Checkpoints` were not boundaries.
    #[test]
    fn the_executor_boundary_folds_case_for_names_store_and_floors() {
        let root = Path::new("/p");
        let store = PathBuf::from("/p/.checkpoints");
        let floors = vec![PathBuf::from("/p/node_modules/.state")];
        let ask = |rel: &str| boundary_for(&root.join(rel), root, Some(&store), &floors);
        assert_eq!(ask(".GIT/hooks/post-checkout").as_deref(), Some(".git"));
        assert_eq!(ask("a/.Jj/x").as_deref(), Some(".jj"));
        assert_eq!(
            ask(".Checkpoint-Workspace").as_deref(),
            Some(".checkpoint-workspace")
        );
        assert_eq!(
            ask(".Checkpoints/heads/x.json").as_deref(),
            Some("checkpoint-store")
        );
        assert_eq!(
            ask("Node_Modules/.STATE/s").as_deref(),
            Some("state-lane-floor")
        );
        assert_eq!(ask(".checkpointsx/y"), None);
        assert_eq!(ask("src/main.rs"), None);
        // Containment itself never folds.
        assert!(!is_inside_dir(&store, &root.join(".Checkpoints/x")));
    }

    #[test]
    fn a_write_through_a_short_name_alias_is_a_boundary_where_short_names_exist() {
        let root = Path::new("/p");
        let got = write_boundary_for(&root.join("GIT~1/hooks/x"), root, None, &[]);
        if cfg!(windows) {
            assert_eq!(got.as_deref(), Some("possible-8.3-short-name"));
        } else {
            assert_eq!(got, None);
        }
        // A delete names the long name a listing gave it: never refused here.
        assert_eq!(boundary_for(&root.join("PROGRA~1"), root, None, &[]), None);
    }
}

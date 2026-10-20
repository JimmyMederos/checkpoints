//! Resolve-before-touch laws (`files-restore.mjs:98` resolveForUnlink and
//! its write twin, Wave 1 scope: the unlink resolution).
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
//! escape (JS 5D, 2026-08-09).

use checkpoint_format::JsonValue;

use std::path::{Component, Path, PathBuf};

use checkpoint_fs::backend::HandleIdentity;

/// Protected directory segments (`files-lane.mjs:605`,
/// git-agnostic:ratified-path-boundary): ANY path segment matching one of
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
    /// measure — never silently drop the target (re-review #3 correction).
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
    if let Some(store) = store_root_real {
        if is_inside_dir(store, resolved) {
            return Some("checkpoint-store".to_string());
        }
    }
    for floor in floor_paths {
        if is_inside_dir(floor, resolved) {
            return Some("state-lane-floor".to_string());
        }
    }
    let rel = resolved.strip_prefix(root_real).unwrap_or(resolved);
    if rel == Path::new(checkpoint_format::layout::WORKSPACE_MARKER) {
        return Some(checkpoint_format::layout::WORKSPACE_MARKER.to_string());
    }
    for segment in rel.components() {
        if let Component::Normal(name) = segment {
            if PROTECTED_DIR_NAMES.contains(&name.to_string_lossy().as_ref()) {
                return Some(name.to_string_lossy().to_string());
            }
        }
    }
    None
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
/// HANDLE-RELATIVE OBSERVATION (re-review #3 correction): every existence
/// and type question is asked of the OWNED rooted handle's component walk —
/// never ambient std::fs on the root's NAME. A renamed/replaced root after
/// authority acquisition cannot leak a different tree into the measurement,
/// because the handle holds the witnessed inode, not a path.
/// OBSERVATION-ONLY (round-9 audit): pure metadata reads through the owned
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
            // RULING (re-review #4, recorded in the receipt): a REGULAR
            // FILE or special where an ancestor directory should be makes
            // every deeper child PROVABLY absent under this name — the
            // frozen realpath(parent) answers ENOTDIR ("no such directory
            // here"), which is absence, not "cannot inspect". Nothing can
            // hide outside the root behind a plain file. Gone is deliberate.
            Ok(Some(_)) => return UnlinkResolution::Gone,
            Ok(None) => return UnlinkResolution::Gone,
            Err(e) => return cannot_tell(e),
        }
    }

    // Boundaries are asked BEFORE existence: a gone file behind a
    // boundary is still a boundary fact (parity with the frozen resolver).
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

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

use std::path::{Component, Path, PathBuf};

use checkpoint_fs::backend::HandleIdentity;

/// Protected directory segments (`files-lane.mjs:605`,
/// git-agnostic:ratified-path-boundary): ANY path segment matching one of
/// these names is a boundary, wherever it sits under the root.
pub const PROTECTED_DIR_NAMES: &[&str] = &[".git"];

/// Why an unlink at `rel_path` may not proceed, or how it may.
#[derive(Debug, Clone, PartialEq, Eq)]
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
pub fn resolve_for_unlink(
    authority: &crate::LiveTreeAuthority,
    rel_path: &str,
    store_root_real: Option<&Path>,
    floor_paths: &[PathBuf],
) -> std::io::Result<UnlinkResolution> {
    let root_real = authority.root_real();
    let full = root_real.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    let parent = full
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root_real.to_path_buf());

    // Realpath the PARENT (follow links on purpose); ENOENT means gone.
    let parent_real = match std::fs::canonicalize(&parent) {
        Ok(p) => p,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(UnlinkResolution::Gone);
        }
        Err(err) => return Err(err),
    };

    // Final component appended WITHOUT resolution.
    let resolved = match full.file_name() {
        Some(name) => parent_real.join(name),
        None => parent_real,
    };

    if !crate::is_inside_root(root_real, &resolved) {
        return Ok(UnlinkResolution::Escaped { resolved });
    }
    if let Some(boundary) = boundary_for(&resolved, root_real, store_root_real, floor_paths) {
        return Ok(UnlinkResolution::Protected { resolved, boundary });
    }

    // lstat, never stat: a link is a thing, not its target.
    let meta = match std::fs::symlink_metadata(&resolved) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(UnlinkResolution::Gone);
        }
        Err(err) => return Err(err),
    };
    if meta.is_dir() {
        return Ok(UnlinkResolution::Directory { resolved });
    }
    Ok(UnlinkResolution::Ok {
        is_link: meta.file_type().is_symlink(),
        size: meta.len(),
        resolved,
    })
}

/// Identity witness helper for callers that need to prove their store root
/// matches the handle they opened it through.
pub fn witnessed_identity(rooted: &checkpoint_fs::PlatformRootedDir) -> HandleIdentity {
    rooted.identity()
}

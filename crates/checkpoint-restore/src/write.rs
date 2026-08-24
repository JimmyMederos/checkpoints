//! The write twin (`files-restore.mjs:184` resolveForWrite): decide,
//! IMMEDIATELY BEFORE WRITING, where this write may land.
//!
//! Laws ported here:
//! - ONE syscall answers both hot-path questions (where the parent really
//!   is, whether it exists). ENOENT is the ordinary CREATE; an unreadable
//!   parent is not an absent one and propagates.
//! - THE ANCESTOR CHECK IS NOT DECORATION: `mkdir -p` through a link
//!   pointing at a not-yet-existing directory CREATES that directory
//!   outside the root before any downstream guard runs. So when creation
//!   is needed, the deepest EXISTING ancestor is resolved and judged FIRST
//!   (containment AND boundary); every directory mkdir then creates sits
//!   beneath a place already proven inside.
//! - mkdir runs ONLY when the parent is absent — otherwise the checks below
//!   judge the same place this would; two guards wearing one name.
//! - The landing place is re-resolved BY THE FILESYSTEM after the create,
//!   never spelled by a join. Containment + boundary are asked of THAT.
//! - The caller writes without following a link at the final component
//!   (staged-write + rename law lives with the executor, Wave 2).

use std::path::{Path, PathBuf};

use super::resolve::{boundary_for, is_inside_dir};
use crate::LiveTreeAuthority as _;

/// Why a write at `rel_path` may not proceed, or how it may. `at` names the
/// guard that spoke (`ancestor` vs `parent`) because the fix differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteResolution {
    /// The deepest existing ancestor escaped or sat behind a boundary.
    Escaped { resolved: PathBuf, at: &'static str },
    /// Inside the root but behind a boundary (store root / floor / .git).
    Protected {
        resolved: PathBuf,
        boundary: String,
        at: &'static str,
    },
    /// Clear to write. `resolved` is the REAL parent joined with the final
    /// component; create parents only through `created_parent`'s contract.
    Ok {
        resolved: PathBuf,
        parent_real: PathBuf,
    },
}

fn component_boundary(
    resolved: &Path,
    root_real: &Path,
    store_root_real: Option<&Path>,
    floor_paths: &[PathBuf],
) -> Option<String> {
    boundary_for(resolved, root_real, store_root_real, floor_paths)
}

pub fn resolve_for_write(
    authority: &crate::LiveTreeAuthority,
    rel_path: &str,
    store_root_real: Option<&Path>,
    floor_paths: &[PathBuf],
) -> std::io::Result<WriteResolution> {
    let root_real = authority.root_real();
    let full = root_real.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    let parent = full
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root_real.to_path_buf());

    // Where the parent really is; ENOENT is the ordinary create.
    let mut parent_real = match std::fs::canonicalize(&parent) {
        Ok(p) => Some(p),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };

    // ONLY WHEN SOMETHING WILL BE CREATED (see module doc).
    if parent_real.is_none() {
        // Deepest ancestor that EXISTS, walking up (the create case is
        // ordinary; most of this chain may legitimately be absent).
        let mut ancestor = parent
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root_real.to_path_buf());
        loop {
            if ancestor.exists() || ancestor == root_real {
                break;
            }
            match ancestor.parent() {
                Some(up) if up != ancestor => ancestor = up.to_path_buf(),
                _ => break,
            }
        }
        let ancestor_real = std::fs::canonicalize(&ancestor)?;
        if ancestor_real != root_real && !is_inside_dir(root_real, &ancestor_real) {
            return Ok(WriteResolution::Escaped {
                resolved: ancestor_real,
                at: "ancestor",
            });
        }
        if let Some(boundary) =
            component_boundary(&ancestor_real, root_real, store_root_real, floor_paths)
        {
            return Ok(WriteResolution::Protected {
                resolved: ancestor_real,
                boundary,
                at: "ancestor",
            });
        }

        std::fs::create_dir_all(&parent)?;
        // The place the write actually lands: resolved by the FILESYSTEM
        // after the create made it exist, never spelled by a join.
        parent_real = Some(std::fs::canonicalize(&parent)?);
    }
    let parent_real = parent_real.expect("parent resolved above");

    let resolved = full
        .file_name()
        .map(|name| parent_real.join(name))
        .unwrap_or_else(|| parent_real.clone());
    if !is_inside_dir(root_real, &resolved) {
        return Ok(WriteResolution::Escaped {
            resolved,
            at: "parent",
        });
    }
    if let Some(boundary) = component_boundary(&resolved, root_real, store_root_real, floor_paths) {
        return Ok(WriteResolution::Protected {
            resolved,
            boundary,
            at: "parent",
        });
    }
    Ok(WriteResolution::Ok {
        resolved,
        parent_real,
    })
}

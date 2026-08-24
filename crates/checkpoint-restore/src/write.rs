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
    /// The owned handle's component walk refused (symlink descent,
    /// type mismatch). Per R-G4-1 this SUPERSEDES escaped/protected
    /// classification: typed refusal, never a raw errno.
    Refused { detail: String },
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
    let rooted = authority.rooted();
    let norm = rel_path.replace('\\', "/");
    let full_rel = norm.trim_matches('/');
    let parent_rel = match full_rel.rfind('/') {
        Some(i) => full_rel[..i].to_string(),
        None => String::new(),
    };
    // HANDLE-RELATIVE ONLY (R-G4-1): every existence question and every
    // creation goes through the owned rooted handle, whose component walk
    // witnesses identity as it descends. Any walk refusal becomes a typed
    // Refused verdict — raw errnos cannot escape.
    let refused = |e: checkpoint_format::CheckpointError| WriteResolution::Refused {
        detail: e.to_string(),
    };

    let parent_exists = if parent_rel.is_empty() {
        true
    } else {
        match rooted.metadata(&parent_rel) {
            // R-G4-1: an existing parent that is NOT a real directory (a
            // symlink, file, or special) is a TYPED refusal — the handle
            // never reveals where a link lands, so refusing is stronger
            // than classifying.
            Ok(Some(meta)) if meta.kind == checkpoint_fs::backend::EntryKind::Dir => true,
            Ok(Some(meta)) => {
                return Ok(WriteResolution::Refused {
                    detail: format!(
                    "fs/type-mismatch: parent component {parent_rel:?} is {:?}, not a directory",
                    meta.kind
                ),
                })
            }
            Ok(None) => false,
            Err(e) => return Ok(refused(e)),
        }
    };

    if !parent_exists {
        let mut ancestor = parent_rel.clone();
        loop {
            let exists = if ancestor.is_empty() {
                true
            } else {
                match rooted.metadata(&ancestor) {
                    Ok(Some(_)) => true,
                    Ok(None) => false,
                    Err(e) => return Ok(refused(e)),
                }
            };
            if exists || !ancestor.contains('/') {
                break;
            }
            ancestor = ancestor[..ancestor.rfind('/').unwrap()].to_string();
        }

        let ancestor_abs = root_real.join(ancestor.replace('/', std::path::MAIN_SEPARATOR_STR));
        if !is_inside_dir(root_real, &ancestor_abs) {
            return Ok(WriteResolution::Escaped {
                resolved: ancestor_abs,
                at: "ancestor",
            });
        }
        if let Some(boundary) =
            component_boundary(&ancestor_abs, root_real, store_root_real, floor_paths)
        {
            return Ok(WriteResolution::Protected {
                resolved: ancestor_abs,
                boundary,
                at: "ancestor",
            });
        }

        // Creation THROUGH THE HANDLE: its ensure_dir_all re-witnesses each
        // component as it descends, closing the validate-then-create window
        // a parent swap would open.
        rooted
            .ensure_dir_all(&parent_rel)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
    }

    let resolved = root_real.join(full_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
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
        parent_real: root_real.join(if parent_rel.is_empty() {
            String::new()
        } else {
            parent_rel.replace('/', std::path::MAIN_SEPARATOR_STR)
        }),
        resolved,
    })
}

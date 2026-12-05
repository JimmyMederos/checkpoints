//! Resolve declared macOS floors before applying destination name policy.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use checkpoint_format::{error::refusal, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{apfs::ApfsBoundaryPolicy, PlatformRootedDir};
use checkpoint_reconcile::LiveTreeAuthority;

use super::lexical_resolve;

pub(super) fn resolve_macos_floors(
    authority: &LiveTreeAuthority,
    policy: ApfsBoundaryPolicy,
    floors: &[PathBuf],
) -> Result<Vec<PathBuf>, CheckpointError> {
    let root = authority.root_real();
    if !floors.is_empty() {
        authority.assert_root_path(root)?;
    }
    let mut protected = Vec::new();
    for floor in floors {
        let floor = lexical_resolve(floor);
        if let Some(relative) = relative_floor(authority, policy, &floor)? {
            if relative.to_str().is_none() {
                return Err(unproven(&floor, "the resolved floor is not UTF-8"));
            }
            if relative.as_os_str().is_empty() {
                protected.push(root.to_path_buf());
            } else {
                protected.push(root.join(relative));
            }
        }
    }
    Ok(protected)
}

/// The canonical existing prefix might be reached through a symlink that
/// only looks like the root under folding. Prove the physical relationship
/// first. Only an absent suffix may be projected using name comparison alone.
fn relative_floor(
    authority: &LiveTreeAuthority,
    policy: ApfsBoundaryPolicy,
    floor: &Path,
) -> Result<Option<PathBuf>, CheckpointError> {
    let root = authority.root_real();
    let (existing, missing) = canonical_prefix(floor)?;
    if let Some(relative) = policy.strip_prefix(root, &existing) {
        let prefix = existing.ancestors().nth(relative.components().count());
        let prefix = prefix.expect("stripping a prefix leaves its suffix");
        if prefix != root {
            if !is_directory(prefix, floor)? {
                return Ok(None);
            }
            match authority.assert_root_path(prefix) {
                Ok(()) => {}
                Err(e) if e.code == "fs/root-identity-changed" => return Ok(None),
                Err(e) => return Err(unproven(floor, e)),
            }
        }
        return Ok(Some(if missing.as_os_str().is_empty() {
            relative.to_path_buf()
        } else {
            relative.join(missing)
        }));
    }

    // A floor above the root protects the entire tree. For a missing tail,
    // apply policy to what remains after the shared existing ancestor.
    let Some(root_tail) = policy.strip_prefix(&existing, root) else {
        return Ok(None);
    };
    let ancestor = root.ancestors().nth(root_tail.components().count());
    let ancestor = ancestor.expect("stripping a prefix leaves its suffix");
    if existing != ancestor {
        if !is_directory(&existing, floor)? {
            return Ok(None);
        }
        let open = |path| PlatformRootedDir::open(path).map_err(|e| unproven(floor, e));
        if open(&existing)?.identity() != open(ancestor)?.identity() {
            return Ok(None);
        }
    }
    if let Some(relative) = policy.strip_prefix(root_tail, missing) {
        return Ok(Some(relative.to_path_buf()));
    }
    Ok(policy
        .strip_prefix(missing, root_tail)
        .map(|_| PathBuf::new()))
}

/// Follow the declaration's real path, including any symlinked ancestor.
/// If a suffix is absent, keep it in the canonical ancestor's namespace.
/// A dangling link or failed lookup could conceal an in-root floor.
fn canonical_prefix(floor: &Path) -> Result<(PathBuf, &Path), CheckpointError> {
    let absent = |kind| matches!(kind, ErrorKind::NotFound | ErrorKind::NotADirectory);
    for prefix in floor.ancestors() {
        match fs::canonicalize(prefix) {
            Ok(real) => {
                let missing = floor.strip_prefix(prefix).expect("floor ancestor");
                return Ok((real, missing));
            }
            Err(e) if absent(e.kind()) => match fs::symlink_metadata(prefix) {
                Err(probe) if absent(probe.kind()) => {}
                _ => return Err(unproven(floor, e)),
            },
            Err(e) => return Err(unproven(floor, e)),
        }
    }
    Err(unproven(floor, "no existing ancestor"))
}

fn is_directory(path: &Path, floor: &Path) -> Result<bool, CheckpointError> {
    fs::metadata(path)
        .map(|metadata| metadata.is_dir())
        .map_err(|e| unproven(floor, e))
}

fn unproven(floor: &Path, reason: impl std::fmt::Display) -> CheckpointError {
    refusal(
        "verbs/floor-unproven",
        format!(
            "could not resolve state-lane floor {} ({reason})",
            floor.display()
        ),
        JsonObject::from([("path", JsonValue::from(floor.display().to_string()))]),
    )
}

//! Resolve declared macOS floors before applying destination name policy.

use std::collections::BTreeSet;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::{env, fs};

use checkpoint_format::{error::refusal, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{
    apfs::{ApfsBoundaryPolicy, ApfsNamePolicy},
    PlatformRootedDir,
};
use checkpoint_reconcile::LiveTreeAuthority;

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
    let mut seen = BTreeSet::new();
    for declared in floors {
        let floor = if declared.is_absolute() {
            declared.clone()
        } else {
            env::current_dir()
                .map_err(|e| unproven(declared, e))?
                .join(declared)
        };
        let mut walk = FloorWalk::default();
        let missing = walk
            .follow(policy.names, &floor)
            .map_err(|e| unproven(&floor, e))?
            .unwrap_or(Path::new(""));
        // The walk has resolved links and `..`. Ask the kernel for the
        // spelling of that existing endpoint, including case aliases.
        let existing = fs::canonicalize(&walk.resolved).map_err(|e| unproven(&floor, e))?;
        let mut relative_paths = Vec::new();
        for link in walk.links {
            let parent = link.parent().expect("a symlink has a parent");
            if let Some(relative) = existing_relative(authority, policy, &floor, parent)? {
                let name = link.file_name().expect("a symlink has a name");
                relative_paths.push(relative.join(name));
            }
        }
        if let Some(target) = relative_floor(authority, policy, &floor, &existing, missing)? {
            // The unresolved tail is still literal. A parent step there
            // could reach an existing path that this boundary cannot name.
            if missing
                .components()
                .any(|part| part == Component::ParentDir)
            {
                return Err(unproven(
                    &floor,
                    "a parent step follows a missing component",
                ));
            }
            relative_paths.push(target);
        }
        for relative in relative_paths {
            let relative: PathBuf = relative
                .components()
                .filter(|part| *part != Component::CurDir)
                .collect();
            reject_ambiguous_components(policy.names, &relative)
                .map_err(|e| unproven(&floor, e))?;
            let Some(relative_text) = relative.to_str() else {
                return Err(unproven(&floor, "the resolved floor is not UTF-8"));
            };
            if seen.insert(policy.boundary_key(relative_text)) {
                protected.push(if relative_text.is_empty() {
                    root.to_path_buf()
                } else {
                    root.join(relative)
                });
            }
        }
    }
    Ok(protected)
}

#[derive(Default)]
struct FloorWalk {
    resolved: PathBuf,
    links: Vec<PathBuf>,
}

impl FloorWalk {
    /// Resolve components in kernel order, keeping each link at the parent
    /// where unlink would land. Return the untouched tail at the first
    /// absent component. A missing target while expanding a link is dangling.
    fn follow<'a>(
        &mut self,
        names: ApfsNamePolicy,
        path: &'a Path,
    ) -> io::Result<Option<&'a Path>> {
        const MAX_LINKS: usize = 40;
        // Check the entire declaration, including any missing suffix that
        // the component walk will leave unresolved.
        reject_ambiguous_components(names, path)?;
        let mut components = path.components();
        loop {
            let tail = components.as_path();
            match components.next() {
                Some(Component::RootDir) => self.resolved.push(std::path::MAIN_SEPARATOR_STR),
                Some(Component::Prefix(_)) => return Err(io::ErrorKind::InvalidInput.into()),
                Some(Component::CurDir) => self.require_directory()?,
                Some(Component::ParentDir) => {
                    fs::symlink_metadata(self.resolved.join(".."))?;
                    self.resolved.pop();
                }
                Some(Component::Normal(name)) => {
                    self.resolved.push(name);
                    let metadata = match fs::symlink_metadata(&self.resolved) {
                        Ok(metadata) => metadata,
                        Err(error)
                            if matches!(
                                error.kind(),
                                ErrorKind::NotFound | ErrorKind::NotADirectory
                            ) =>
                        {
                            self.resolved.pop();
                            return Ok(Some(tail));
                        }
                        Err(error) => return Err(error),
                    };
                    if metadata.is_symlink() {
                        if self.links.len() == MAX_LINKS {
                            return Err(io::Error::other(
                                "state-lane floor crosses more than 40 symlinks",
                            ));
                        }
                        let target = fs::read_link(&self.resolved)?;
                        self.links.push(self.resolved.clone());
                        self.resolved.pop();
                        if self.follow(names, &target)?.is_some() {
                            return Err(io::Error::new(
                                ErrorKind::NotFound,
                                "state-lane floor crosses a dangling symlink",
                            ));
                        }
                    }
                }
                None => break,
            }
        }
        // Path::components discards trailing separators and `.`. Both
        // require a directory when the OS resolves the same path.
        let raw = path.as_os_str().as_encoded_bytes();
        if raw.ends_with(b"/") || raw.ends_with(b"/.") {
            self.require_directory()?;
        }
        Ok(None)
    }

    fn require_directory(&self) -> io::Result<()> {
        fs::symlink_metadata(self.resolved.join(".")).map(|_| ())
    }
}

pub(super) fn reject_ambiguous_components(names: ApfsNamePolicy, path: &Path) -> io::Result<()> {
    let is_navigation_key = |key: &str| matches!(key, "" | "." | "..");
    for part in path.components() {
        let Component::Normal(name) = part else {
            continue;
        };
        let Some(name) = name.to_str().filter(|name| !name.is_ascii()) else {
            continue;
        };
        let key = names.comparison_key(name);
        if is_navigation_key(key.primary()) || key.uppercase().is_some_and(is_navigation_key) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("component {name:?} has an ambiguous APFS comparison key"),
            ));
        }
    }
    Ok(())
}

/// The canonical existing prefix might be reached through a symlink that
/// only looks like the root under folding. Prove the physical relationship
/// first. Only an absent suffix may be projected using name comparison alone.
fn relative_floor(
    authority: &LiveTreeAuthority,
    policy: ApfsBoundaryPolicy,
    floor: &Path,
    existing: &Path,
    missing: &Path,
) -> Result<Option<PathBuf>, CheckpointError> {
    let root = authority.root_real();
    if let Some(relative) = existing_relative(authority, policy, floor, existing)? {
        return Ok(Some(if missing.as_os_str().is_empty() {
            relative.to_path_buf()
        } else {
            relative.join(missing)
        }));
    }

    // A floor above the root protects the entire tree. For a missing tail,
    // apply policy to what remains after the shared existing ancestor.
    let Some(root_tail) = policy.strip_prefix(existing, root) else {
        return Ok(None);
    };
    let ancestor = root.ancestors().nth(root_tail.components().count());
    let ancestor = ancestor.expect("stripping a prefix leaves its suffix");
    if existing != ancestor {
        if !is_directory(existing, floor)? {
            return Ok(None);
        }
        let open = |path| PlatformRootedDir::open(path).map_err(|e| unproven(floor, e));
        if open(existing)?.identity() != open(ancestor)?.identity() {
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

fn existing_relative<'a>(
    authority: &LiveTreeAuthority,
    policy: ApfsBoundaryPolicy,
    floor: &Path,
    existing: &'a Path,
) -> Result<Option<&'a Path>, CheckpointError> {
    let root = authority.root_real();
    let Some(relative) = policy.strip_prefix(root, existing) else {
        return Ok(None);
    };
    let prefix = existing.ancestors().nth(relative.components().count());
    let prefix = prefix.expect("stripping a prefix leaves its suffix");
    if prefix == root {
        return Ok(Some(relative));
    }
    if !is_directory(prefix, floor)? {
        return Ok(None);
    }
    match authority.assert_root_path(prefix) {
        Ok(()) => Ok(Some(relative)),
        Err(e) if e.code == "fs/root-identity-changed" => Ok(None),
        Err(e) => Err(unproven(floor, e)),
    }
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

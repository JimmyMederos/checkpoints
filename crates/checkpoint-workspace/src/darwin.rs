//! Filesystem and name checks shared by fresh checkout and verification.

use std::collections::BTreeMap;
use std::path::Path;

use checkpoint_format::{error::refusal, CheckpointError, JsonObject};
use checkpoint_fs::{apfs::ApfsNamePolicy, PlatformRootedDir};

pub(crate) fn apfs(
    root: &PlatformRootedDir,
    path: &Path,
    role: &str,
) -> Result<ApfsNamePolicy, CheckpointError> {
    let kind = root.filesystem_type();
    if kind.as_ref().is_ok_and(|name| name == "apfs") {
        return Ok(root
            .apfs_name_policy()
            .unwrap_or(ApfsNamePolicy::CONSERVATIVE));
    }
    let why = match kind {
        Ok(name) => format!("the filesystem is {name:?}"),
        Err(err) => format!("the filesystem could not be determined ({err})"),
    };
    Err(unsupported(path, role, &why))
}

/// Hold the directory at `path` and require APFS there. When it cannot be
/// held (the root of an exFAT volume this user may not read, say), its
/// filesystem read by path still decides: a volume that is not APFS refuses
/// as one, before anything is written. Otherwise the open's own error stands.
pub(crate) fn open_apfs(
    path: &Path,
    role: &str,
) -> Result<(PlatformRootedDir, ApfsNamePolicy), CheckpointError> {
    match PlatformRootedDir::open(path) {
        Ok(root) => {
            let policy = apfs(&root, path, role)?;
            Ok((root, policy))
        }
        Err(err) => match checkpoint_fs::apfs::filesystem_type_at(path) {
            Ok(name) if name != "apfs" => Err(unsupported(
                path,
                role,
                &format!("the filesystem is {name:?}"),
            )),
            _ => Err(err),
        },
    }
}

fn unsupported(path: &Path, role: &str, why: &str) -> CheckpointError {
    refusal(
        "ws/unsupported-filesystem",
        format!(
            "{role} at {} requires APFS on macOS ({why})",
            path.display()
        ),
        JsonObject::new(),
    )
}

/// Check every spelling in the tree, including implicit directories.
/// Git paths are byte strings and an index imported from another volume might
/// name two different Git entries that resolve to one APFS entry.
pub(crate) fn check_tree<'a>(
    policy: ApfsNamePolicy,
    paths: impl IntoIterator<Item = &'a [u8]>,
) -> Result<(), CheckpointError> {
    let git_policy = ApfsNamePolicy::CONSERVATIVE;
    let git = git_policy.comparison_key(".git");
    let marker = policy.comparison_key(crate::registry::MARKER_FILE);
    let gitfile = policy.comparison_key(crate::register::admin::GITFILE_TEMP);
    let mut primary = BTreeMap::new();
    let mut uppercase = BTreeMap::new();
    for path in paths {
        let path = std::str::from_utf8(path)
            .map_err(|_| invalid_name("the Git tree contains a path that is not UTF-8"))?;
        checkpoint_fs::validate_rel_path(path)?;
        let mut parent = "";
        let mut end = 0;
        for name in path.split('/') {
            let key = policy.component_key(name)?;
            if git_policy.comparison_key(name).collides_with(&git)
                || (parent.is_empty()
                    && (key.collides_with(&marker) || key.collides_with(&gitfile)))
            {
                return Err(invalid_name(format!(
                    "Git path {path:?} aliases a reserved name"
                )));
            }
            for (index, key) in [
                (&mut primary, Some(key.primary())),
                (&mut uppercase, key.uppercase()),
            ] {
                if let Some(key) = key {
                    let former = index.entry((parent, key.to_owned())).or_insert(name);
                    if *former != name {
                        return Err(invalid_name(format!(
                            "Git path {path:?} aliases {former:?} in directory {parent:?} on APFS"
                        )));
                    }
                }
            }
            end += name.len();
            parent = &path[..end];
            end += 1;
        }
    }
    Ok(())
}

fn invalid_name(message: impl Into<String>) -> CheckpointError {
    refusal("ws/apfs-name-conflict", message, JsonObject::new())
}

/// Is `rel` below `root`, opened one component at a time without following a
/// link or crossing a mount, still the directory `held`? A path check that
/// follows links would accept a link swapped in at the name that leads to the
/// held directory, and a later rename by that name would then move the link.
pub(crate) fn held_at(
    root: &PlatformRootedDir,
    rel: &str,
    held: &PlatformRootedDir,
    what: &str,
) -> Result<(), CheckpointError> {
    let mut dir = root.try_clone()?;
    for part in rel.split('/') {
        dir = dir
            .open_child_root_no_xdev(part)
            .map_err(|err| moved(what, &err.message))?;
    }
    if dir.identity() != held.identity() {
        return Err(moved(what, "another directory is at its name"));
    }
    Ok(())
}

/// The refusal when a directory a fresh `ws new` holds is no longer at its
/// name: moved, replaced by a link or another directory, or mounted over.
/// `ws new` adds its macOS recovery advice to every refusal after intent.
pub(crate) fn moved(what: &str, why: &str) -> CheckpointError {
    refusal(
        "ws/new-staging-changed",
        format!("{what} changed while ckpt held it ({why})"),
        JsonObject::new(),
    )
}

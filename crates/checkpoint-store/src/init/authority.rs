use std::path::{Component, Path, PathBuf};

use checkpoint_format::CheckpointError;
use checkpoint_fs::{EntryKind, EntryMeta, HandleIdentity, PlatformRootedDir};

#[cfg(unix)]
use super::errors::parent_swapped;
use super::errors::{
    path_invalid_component, path_invalid_root, store_parent_symlink, store_root_symlink,
};
use super::InitAuthorityProbe;

/// Lexically normalize a requested store path into a NORMALIZED ABSOLUTE
/// path, before any authority acquisition (a hardening correction).
///
/// Algorithm:
///
/// 1. a RELATIVE input is first absolutized against
///    [`std::env::current_dir`] (`cwd.join(path)` — an absolute or
///    prefixed replacement input replaces the cwd wholesale);
/// 2. the components of that absolute path are then rebuilt left to right:
///    [`Component::Prefix`] (Windows drive/UNC/verbatim shapes) and
///    [`Component::RootDir`] are preserved VERBATIM; [`Component::CurDir`]
///    is skipped; repeated separators collapse naturally because
///    `components()` never yields them as separate entries;
/// 3. [`Component::ParentDir`] pops the last pushed NORMAL component via
///    [`PathBuf::pop`]. Popping past the root keeps the root: POSIX says
///    `/.. == /`, and on Windows `pop` stops at the prefix+root
///    (`C:\.. == C:\`) and at the bare prefix (`C:`), never below.
///
/// WHY LEXICAL, NOT SYMLINK-RESOLVING normalization: symlinks on the store
/// path are REFUSED by the anchor walk ([`acquire_parent_authority`] and the
/// final-component check), never followed. A canonicalize() pass would
/// RESOLVE those links first — doing the attacker's redirection for them,
/// and turning the typed `store/parent-symlink` refusal into silent
/// following. Lexical normalization only removes `.`/`..`/redundant
/// separators from what the user actually asked for; every remaining
/// component is still walked, lstat'ed, and refused if it is a link.
pub(crate) fn normalize_absolute_lexical(path: &Path) -> Result<PathBuf, CheckpointError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let cwd = std::env::current_dir().map_err(|e| {
            checkpoint_fs::error::io(
                e,
                "resolve the current directory",
                &path.display().to_string(),
            )
        })?;
        // A prefix-carrying input ("C:foo" drive-relative on Windows)
        // replaces the cwd here by push() semantics; such inputs stay
        // drive-relative lexically (documented unportable edge).
        cwd.join(path)
    };

    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // Clamps at the root: pop() is a no-op returning false on
                // "/", "C:\", and bare prefixes — never pops below them.
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    Ok(normalized)
}

/// Acquire authority over the store root through its PINNED PARENT (see the
/// module docs, "pinned parent authority"). Returns the child-root authority
/// on the store root itself for the caller's identity cross-check, along
/// with the held ancestors on its filesystem for a bootstrap barrier.
pub(super) fn acquire_store_root(
    root: &Path,
    probe: &impl InitAuthorityProbe,
) -> Result<(PlatformRootedDir, Vec<PlatformRootedDir>), CheckpointError> {
    // Normalize the requested store-root path
    // into a normalized ABSOLUTE LEXICAL path BEFORE anything derives from
    // it. Without this, `../store` lost its ParentDir component in the
    // anchor walk and the store silently landed at `./store`; `a/../b`
    // collapsed to `a/b`. Everything below (name, parent, probe path,
    // re-witness, anchor walk) consumes the normalized form; user-facing
    // refusals keep echoing the ORIGINAL `root`.
    let normalized = normalize_absolute_lexical(root)?;
    let name = normalized
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| path_invalid_root(root))?;
    let parent_path = match normalized.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."), // a bare relative store name sits in cwd
    };

    let (parent, mut ancestors) = acquire_parent_authority(&parent_path)?;
    let pinned_identity = parent.identity();

    // The acquisition window: a racing attacker swaps directories HERE.
    probe.on_parent_pinned(&parent_path);

    // Re-witness the NAME against the pinned identity (read-only ambient
    // lstat) BEFORE any effect. A swapped parent refuses typed instead of
    // creating anything through the redirected path.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let now = std::fs::symlink_metadata(&parent_path).map_err(|e| {
            checkpoint_fs::error::io(
                e,
                "re-witness store-root parent",
                &parent_path.display().to_string(),
            )
        })?;
        if (now.dev(), now.ino()) != (pinned_identity.device, pinned_identity.inode) {
            return Err(parent_swapped(root, &parent_path));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pinned_identity;
    }

    // Validate/resolve the final component WITHOUT following symlinks (C3):
    // lstat through the pinned handle answers what the NAME currently is.
    let seen = match parent.metadata(name)? {
        Some(meta) => match meta.kind {
            EntryKind::Dir => Some(meta),
            // Dangling or not — a symlinked store root is refused, never
            // followed: an attacker controlling the parent must not be able
            // to redirect the store onto a directory of their choosing.
            EntryKind::Symlink => return Err(store_root_symlink(root)),
            other => {
                return Err(checkpoint_fs::error::type_mismatch(
                    name,
                    "directory",
                    other.describe(),
                ))
            }
        },
        None => {
            parent.ensure_dir_all(name)?;
            None
        }
    };

    // Open the created/existing store root as a rooted authority THROUGH the
    // parent handle: no-follow on the name (a symlink swapped into the race
    // window fails typed `fs/type-mismatch`, never followed), identity
    // witnessed exactly like any authority acquisition (R2). See `enter`
    // for the mount rule.
    let store = enter(&parent, name, seen.as_ref())?;
    retain_ancestor(&mut ancestors, parent, &store);
    Ok((store, ancestors))
}

/// Open `name` beneath `parent` as a child root. Where any user can mount
/// over a directory (macOS), every authority refuses to cross a mount, but
/// the path the caller named may run across one (the firmlink into /Users,
/// a volume under /Volumes, a store on its own volume): a directory that
/// already existed is entered whatever it is mounted on, provided it is
/// still the directory `metadata` saw (a volume mounted there since refuses
/// `fs/mount-boundary`). A directory this run created must not turn out to
/// be a mount. Elsewhere this is a plain child-root open.
fn enter(
    parent: &PlatformRootedDir,
    name: &str,
    seen: Option<&EntryMeta>,
) -> Result<PlatformRootedDir, CheckpointError> {
    if !checkpoint_fs::UNPRIVILEGED_MOUNTS {
        return parent.open_child_root(name);
    }
    let Some(meta) = seen else {
        return parent.open_child_root(name);
    };
    let identity = meta.facts.and_then(|facts| {
        Some(HandleIdentity {
            device: facts.device?,
            inode: facts.inode?,
        })
    });
    match identity {
        Some(identity) => parent.open_child_root_across_mounts(name, identity),
        // Without the inspected identity there is nothing to hold the open
        // to: keep the mount refusal.
        None => parent.open_child_root(name),
    }
}

/// Acquire authority over the store-root PARENT without any AMBIENT MUTATION
/// (an ENOENT is never answered with a
/// `create_dir_all` fallback, which would give an attacker-controlled path ambient
/// birth over arbitrary directories):
///
/// 1. the component list is walked from the FILESYSTEM ROOT SIDE with
///    read-only lstats (through each pinned handle, never following a
///    terminal symlink) down to the deepest existing directory anchor. An
///    existing non-directory refuses typed `fs/type-mismatch`; an existing
///    SYMLINK refuses typed `store/parent-symlink` — never followed,
///    dangling or not, mirroring `store/root-symlink` one level up;
/// 2. every MISSING component is created THROUGH the currently held handle
///    (`ensure_dir_all` on a single validated component: create through the
///    pinned parent, no-follow reopen that type-checks whatever won any
///    creation race) and the child is re-opened as the next authority
///    ([`PlatformRootedDir::open_child_root`]: no-follow on the name, identity
///    witnessed) before descending — so a symlink swapped in at ANY missing
///    position between check and create fails typed instead of being
///    followed;
/// 3. the resulting DIRECT-parent authority is returned along with its
///    held ancestors on the same filesystem. The caller's
///    post-pin re-witness (ambient lstat of the parent NAME against the
///    pinned identity) then covers swaps at ANY ancestor position, because
///    the pinned identity is the deepest chain component resolved THROUGH
///    this handle chain: a renamed-and-replaced intermediate changes what
///    the parent path resolves to.
///
/// INPUT INVARIANT (REV 3): `parent_path` arrives already normalized by
/// [`normalize_absolute_lexical`] — absolute, no CurDir, no ParentDir, no
/// redundant separators. The Normal-only filter below therefore drops
/// NOTHING meaningful; it survives only as defense in depth for the
/// non-UTF-8 refusal.
fn acquire_parent_authority(
    parent_path: &Path,
) -> Result<(PlatformRootedDir, Vec<PlatformRootedDir>), CheckpointError> {
    let mut components: Vec<String> = Vec::new();
    for component in parent_path.components() {
        if let std::path::Component::Normal(part) = component {
            components.push(
                part.to_str()
                    .ok_or_else(|| path_invalid_component(parent_path))?
                    .to_string(),
            );
        }
    }
    if components.is_empty() {
        // The parent IS its own anchor (the filesystem root itself, `.`, or
        // a drive root): nothing above it can be created or misdirected.
        return Ok((PlatformRootedDir::open(parent_path)?, Vec::new()));
    }

    // Anchor at the filesystem-root side: the root prefix for absolute
    // paths, the working directory for relative ones.
    let anchor_path: PathBuf = if parent_path.is_absolute() {
        parent_path.ancestors().last().unwrap().to_path_buf()
    } else {
        PathBuf::from(".")
    };
    let mut authority = PlatformRootedDir::open(&anchor_path)?;
    let mut ancestors = Vec::new();
    for component in &components {
        let seen = match authority.metadata(component)? {
            Some(meta) => match meta.kind {
                EntryKind::Dir => Some(meta),
                EntryKind::Symlink => return Err(store_parent_symlink(parent_path)),
                other => {
                    return Err(checkpoint_fs::error::type_mismatch(
                        component,
                        "directory",
                        other.describe(),
                    ))
                }
            },
            None => {
                // Create ONE level, through the held handle — never an
                // ambient recursive ensure. The reopen inside type-checks
                // whatever won a creation race.
                authority.ensure_dir_all(component)?;
                None
            }
        };
        let child = enter(&authority, component, seen.as_ref())?;
        retain_ancestor(&mut ancestors, authority, &child);
        authority = child;
    }
    Ok((authority, ancestors))
}

fn retain_ancestor(
    ancestors: &mut Vec<PlatformRootedDir>,
    parent: PlatformRootedDir,
    child: &PlatformRootedDir,
) {
    if cfg!(unix) && parent.identity().device == child.identity().device {
        ancestors.push(parent);
    } else {
        // An existing mount starts a new chain. Init did not create the
        // mounted directory's entry on the containing filesystem.
        ancestors.clear();
    }
}

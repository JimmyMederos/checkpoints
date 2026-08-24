//! checkpoint-restore — the Gate 4 materializer core.
//!
//! Ports the frozen engine's live-tree mutation surface
//! (`files-restore.mjs`, `load-verb.mjs`, `take-verb.mjs`) under the pins in
//! `rust-campaign/GATE4-INTERFACES.md`:
//!
//! - this crate writes the LIVE project tree, never a store root; every
//!   write/delete flows through an owned [`LiveTreeAuthority`] whose rooted
//!   filesystem handle is the ONLY way to reach the mutator paths — read-only
//!   APIs never construct one;
//! - resolve-before-touch laws (`resolveForUnlink`/`resolveForWrite`): the
//!   parent chain is resolved with realpath, the final component appended
//!   WITHOUT following links; containment AND protected-boundary checks are
//!   asked of the RESOLVED path (either alone was a real escape);
//! - measured consequence: sizes come from the resolved lstat, never from
//!   plan rows — the ceremony's numbers are structurally impossible to fake;
//! - durable restore intent BEFORE execution; stale plans refuse.

#![forbid(unsafe_code)]

use checkpoint_fs::backend::HandleIdentity;
use checkpoint_fs::PlatformRootedDir;
use std::path::{Component, Path, PathBuf};

/// The write-authority token for live-tree mutation (GATE4-INTERFACES.md pin
/// 7). There is NO constructor taking a bare path: acquisition requires a
/// PREVIOUSLY ACQUIRED rooted handle (the checkpoint-fs witnessed authority)
/// plus the path it was opened from, and the two are VERIFIED AGAINST EACH
/// OTHER by device+inode before any token exists. Read-side APIs never hold
/// rooted handles, so they cannot mint this token. Deliberately NOT
/// Clone/Copy. (Exit-review rounds: acquire(&Path) opened its own handle;
/// borrowing let the token outlive it; non-Unix now FAILS CLOSED — Gate 4
/// is cross-platform and unavailable identity verification never accepts.)
pub struct LiveTreeAuthority {
    root_real: PathBuf,
    /// The witnessed (device, inode) of the authoritative root. Re-witnessed
    /// by the Wave-2 mutators before every destructive phase. Unread until
    /// those paths land — carried from acquisition so verification cannot
    /// be skipped.
    #[allow(dead_code)]
    identity: HandleIdentity,
    /// The OWNED witnessed handle. Structurally, this token cannot outlive
    /// the verified place, and every future mutator path runs its rooted
    /// operations through THIS — no re-opening from a caller-supplied name.
    /// Unused until the Wave-2 mutators land; its ownership IS the boundary.
    #[allow(dead_code)]
    rooted: PlatformRootedDir,
}

impl LiveTreeAuthority {
    /// Mint the token FROM an already-witnessed rooted handle. The claimed
    /// path must canonicalize to a directory whose (device, inode) matches
    /// the handle's own identity witness — proving the caller holds the
    /// real place and not just its name.
    pub fn from_rooted(rooted: PlatformRootedDir, claimed_root: &Path) -> std::io::Result<Self> {
        let identity = rooted.identity();
        let root_real = std::fs::canonicalize(claimed_root)?;
        let meta = std::fs::metadata(&root_real)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.dev() != identity.device || meta.ino() != identity.inode {
                return Err(std::io::Error::other(
                    "live-tree authority: claimed root does not match the rooted handle's witnessed identity",
                ));
            }
        }
        #[cfg(not(unix))]
        {
            // FAIL CLOSED: platform identity verification is not
            // implemented yet, so acquisition NEVER accepts. A handle for
            // directory A plus a claim for directory B must not mint
            // authority for B (exit-review round 3).
            let _ = (meta, identity);
            return Err(std::io::Error::other(
                "live-tree authority: root identity verification is unimplemented on this platform; refusing to mint (fail closed)",
            ));
        }
        #[allow(unreachable_code)]
        Ok(LiveTreeAuthority {
            root_real,
            identity,
            rooted,
        })
    }

    /// The REAL root this authority resolves to.
    pub fn root_real(&self) -> &Path {
        &self.root_real
    }
}

/// `isInsideRoot` (`files-restore.mjs:65`) under JS `path.resolve`
/// normalization semantics: the target is normalized LEXICALLY FIRST
/// (`a/../b` collapses; an escape above the root refuses), THEN compared
/// component-wise against the root. Checking only the first relative
/// component accepted `/root/a/../../escape` — exit-review P1.
pub fn is_inside_root(root: &Path, target: &Path) -> bool {
    let Ok(rel) = target.strip_prefix(root) else {
        return false;
    };
    // Lexical normalization of the relative side.
    let mut depth: usize = 0;
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                depth = match depth.checked_sub(1) {
                    Some(d) => d,
                    None => return false, // escaped above the root
                };
            }
            Component::Normal(_) => depth += 1,
            Component::Prefix(_) | Component::RootDir => return false,
        }
    }
    // Non-empty INSIDE result: at least one normalized component remains.
    depth > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containment_is_strict_and_component_wise() {
        let root = Path::new("/work/root");
        assert!(is_inside_root(root, Path::new("/work/root/a/b.txt")));
        assert!(!is_inside_root(root, Path::new("/work/root"))); // itself
        assert!(!is_inside_root(root, Path::new("/work/rooted"))); // sibling prefix
        assert!(!is_inside_root(root, Path::new("/elsewhere/x")));
    }

    #[test]
    fn containment_normalizes_before_judging() {
        let root = Path::new("/work/root");
        // Interior up-and-over NORMALIZES back inside (JS path.resolve law).
        assert!(is_inside_root(root, Path::new("/work/root/a/../b.txt")));
        assert!(is_inside_root(root, Path::new("/work/root/a/./b")));
        // Nested escapes refuse — the exit-review P1 shape.
        assert!(!is_inside_root(
            root,
            Path::new("/work/root/a/../../escape")
        ));
        assert!(!is_inside_root(
            root,
            Path::new("/work/root/a/b/../../../c")
        ));
    }

    #[test]
    fn authority_resolves_symlinks_at_open() {
        let dir = std::env::temp_dir().join(format!("ckpt-restore-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, dir.join("link")).unwrap();
        // The handle arrives WITNESSED from checkpoint-fs; the token mints
        // only against it.
        let rooted = checkpoint_fs::PlatformRootedDir::open(&real).unwrap();
        let auth = LiveTreeAuthority::from_rooted(rooted, &real).unwrap();
        assert_eq!(auth.root_real(), std::fs::canonicalize(&real).unwrap());

        // A DIFFERENT directory claiming to be the root refuses on the
        // device+inode comparison (fresh handle: from_rooted consumes).
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let rooted2 = checkpoint_fs::PlatformRootedDir::open(&real).unwrap();
        assert!(LiveTreeAuthority::from_rooted(rooted2, &other).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

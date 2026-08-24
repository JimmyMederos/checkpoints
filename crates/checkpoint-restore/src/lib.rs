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

use std::path::{Component, Path, PathBuf};

/// The write-authority token for live-tree mutation. Constructed only from a
/// verified rooted handle; readers cannot mint one (GATE4-INTERFACES.md pin
/// 7). Deliberately NOT Clone.
pub struct LiveTreeAuthority {
    root_real: PathBuf,
}

impl LiveTreeAuthority {
    /// Open the authority over an EXISTING directory, resolving symlinks so
    /// every later containment judgement compares real places, not strings.
    pub fn open(root: &Path) -> std::io::Result<Self> {
        let root_real = std::fs::canonicalize(root)?;
        Ok(LiveTreeAuthority { root_real })
    }

    /// The REAL root this authority resolves to.
    pub fn root_real(&self) -> &Path {
        &self.root_real
    }
}

/// `isInsideRoot` (`files-restore.mjs:65`): strict containment of `target`
/// inside `root`, both normalized. Empty relative path is NOT inside.
pub fn is_inside_root(root: &Path, target: &Path) -> bool {
    let rel = match target.strip_prefix(root) {
        Ok(rel) => rel,
        Err(_) => return false,
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    // A prefix match can still be a SIBLING (`/roo` vs `/root`); require a
    // clean component decomposition with no parent escapes.
    !matches!(rel.components().next(), Some(Component::ParentDir) | None)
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
    fn authority_resolves_symlinks_at_open() {
        let dir = std::env::temp_dir().join(format!("ckpt-restore-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real, dir.join("link")).unwrap();
            let auth = LiveTreeAuthority::open(&dir.join("link")).unwrap();
            assert_eq!(auth.root_real(), std::fs::canonicalize(&real).unwrap());
        }
        #[cfg(not(unix))]
        {
            let auth = LiveTreeAuthority::open(&real).unwrap();
            assert_eq!(auth.root_real(), std::fs::canonicalize(&real).unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

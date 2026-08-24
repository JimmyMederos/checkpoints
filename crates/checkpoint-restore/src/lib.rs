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

use checkpoint_fs::PlatformRootedDir;
use std::path::{Component, Path, PathBuf};

/// The write-authority token for live-tree mutation (GATE4-INTERFACES.md pin
/// 7). There is NO public constructor over an arbitrary path: acquisition is
/// WITNESSED — the caller must first hold a rooted filesystem handle from
/// checkpoint-fs for the SAME root, and the authority binds that handle so
/// the mutator cannot outlive the verified place. Readers never touch
/// rooted handles, therefore readers cannot mint one. Deliberately NOT
/// Clone/Copy.
pub struct LiveTreeAuthority {
    root_real: PathBuf,
    _rooted: PlatformRootedDir,
}

impl LiveTreeAuthority {
    /// Acquire the authority THROUGH a witnessed rooted handle. Both must
    /// resolve to the same real directory; symlinks are resolved so every
    /// later containment judgement compares real places, not strings.
    pub fn acquire(root: &Path) -> std::io::Result<Self> {
        let rooted =
            PlatformRootedDir::open(root).map_err(|e| std::io::Error::other(e.to_string()))?;
        let root_real = std::fs::canonicalize(root)?;
        Ok(LiveTreeAuthority {
            root_real,
            _rooted: rooted,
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
        {
            std::os::unix::fs::symlink(&real, dir.join("link")).unwrap();
            let auth = LiveTreeAuthority::acquire(&dir.join("link")).unwrap();
            assert_eq!(auth.root_real(), std::fs::canonicalize(&real).unwrap());
        }
        #[cfg(not(unix))]
        {
            let auth = LiveTreeAuthority::acquire(&real).unwrap();
            assert_eq!(auth.root_real(), std::fs::canonicalize(&real).unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

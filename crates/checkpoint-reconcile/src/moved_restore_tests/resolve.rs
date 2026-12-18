#![cfg(test)]

mod resolve_tests {
    use std::path::{Path, PathBuf};

    use crate::resolve::{resolve_for_unlink, UnlinkResolution};
    use crate::LiveTreeAuthority;

    struct TempRoot(PathBuf);
    impl TempRoot {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("ckpt-restore-resolve-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(p.join("inner")).unwrap();
            TempRoot(p)
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = checkpoint_testdir::remove_tree(&self.0);
        }
    }

    fn authority(root: &Path) -> LiveTreeAuthority {
        let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
        LiveTreeAuthority::from_rooted(rooted, root).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn parent_link_swap_escapes_and_refuses() {
        let t = TempRoot::new("escape");
        // GENUINELY outside the root: a sibling directory in temp.
        let outside =
            std::env::temp_dir().join(format!("ckpt-restore-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        let _outside_guard = checkpoint_testdir::TestDir::adopt(&outside);
        std::fs::write(outside.join("secret.txt"), b"x").unwrap();
        // inner is a REAL dir; swap it for a link to outside AFTER planning.
        std::fs::remove_dir_all(t.0.join("inner")).unwrap();
        std::os::unix::fs::symlink(&outside, t.0.join("inner")).unwrap();
        let auth = authority(&t.0);
        // R-G4-1: a symlinked ANCESTOR is a typed CannotTell — the owned
        // handle will not reveal where the link lands, so refusing beats
        // both classifying AND the lie of "gone".
        match resolve_for_unlink(&auth, "inner/secret.txt", None, &[]) {
            UnlinkResolution::CannotTell { error } => {
                assert_eq!(error.code, "fs/type-mismatch");
            }
            other => panic!("expected cannot-tell, got {other:?}"),
        }
        // The link AT the target itself is unlinked AS A LINK (ok, is_link).
        std::os::unix::fs::symlink("/definitely/elsewhere", t.0.join("inner2-link")).unwrap();
        match resolve_for_unlink(&auth, "inner2-link", None, &[]) {
            UnlinkResolution::Ok { is_link, .. } => assert!(is_link),
            other => panic!("expected ok link, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn gone_directory_and_boundaries() {
        let t = TempRoot::new("states");
        let auth = authority(&t.0);
        std::fs::write(t.0.join("f.txt"), b"hello").unwrap();
        assert!(matches!(
            resolve_for_unlink(&auth, "missing.txt", None, &[]),
            UnlinkResolution::Gone
        ));
        assert!(matches!(
            resolve_for_unlink(&auth, "inner", None, &[]),
            UnlinkResolution::Directory { .. }
        ));
        match resolve_for_unlink(&auth, "f.txt", None, &[]) {
            UnlinkResolution::Ok { size, is_link, .. } => {
                assert_eq!(size, 5);
                assert!(!is_link);
            }
            other => panic!("expected ok, got {other:?}"),
        }
        // Protected: .git segment anywhere under the root.
        std::fs::create_dir_all(t.0.join(".git/hooks")).unwrap();
        assert!(matches!(
            resolve_for_unlink(&auth, ".git/hooks/pre-commit", None, &[]),
            UnlinkResolution::Protected { boundary, .. } if boundary == ".git"
        ));
        // Protected: store root boundary (real-resolved).
        let store = t.0.join("mystore");
        std::fs::create_dir_all(&store).unwrap();
        let store_real = std::fs::canonicalize(&store).unwrap();
        assert!(matches!(
            resolve_for_unlink(&auth, "mystore/x", Some(store_real.as_path()), &[]),
            UnlinkResolution::Protected { boundary, .. } if boundary == "checkpoint-store"
        ));
    }
}

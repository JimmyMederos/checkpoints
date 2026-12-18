#![cfg(test)]

mod tests {
    use std::path::Path;

    use crate::{is_inside_root, LiveTreeAuthority};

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
        // Interior up-and-over NORMALIZES back inside (path.resolve law).
        assert!(is_inside_root(root, Path::new("/work/root/a/../b.txt")));
        assert!(is_inside_root(root, Path::new("/work/root/a/./b")));
        // Nested escapes refuse.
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
        let dir =
            std::env::temp_dir().join(format!("ckpt-restore-auth-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let _dir_guard = checkpoint_testdir::TestDir::adopt(&dir);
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

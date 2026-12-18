#![cfg(test)]

mod write_observe_tests {
    use crate::write::{observe_for_write, WriteResolution};
    use crate::LiveTreeAuthority;

    #[test]
    fn existing_parent_observation_is_ok_not_needs_create() {
        // RE-REVIEW CORRECTION: converting every Ok to NeedsCreate
        // misreported ordinary writes as creations. Existing-parent
        // observations stay Ok; only the absent-parent branch speaks
        // NeedsCreate — and observation never creates anything either way.
        let dir = std::env::temp_dir().join(format!("ckpt-observe-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a")).unwrap();
        let _dir_guard = checkpoint_testdir::TestDir::adopt(&dir);
        let auth = {
            let rooted = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
            LiveTreeAuthority::from_rooted(rooted, &dir).unwrap()
        };
        match observe_for_write(&auth, "a/f.txt", None, &[]).unwrap() {
            WriteResolution::Ok { resolved, .. } => {
                // The authority resolves through the real path (on Windows
                // that is the \?\ verbatim form), so compare against it.
                assert_eq!(
                    resolved,
                    std::fs::canonicalize(&dir).unwrap().join("a/f.txt")
                )
            }
            other => panic!("existing parent must observe Ok, got {other:?}"),
        }
        // Absent parent: NeedsCreate, and NOTHING created on disk.
        match observe_for_write(&auth, "missing/f.txt", None, &[]).unwrap() {
            WriteResolution::NeedsCreate { .. } => {}
            other => panic!("expected needs-create, got {other:?}"),
        }
        assert!(!dir.join("missing").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

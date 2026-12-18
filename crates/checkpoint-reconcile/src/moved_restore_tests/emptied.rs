#![cfg(test)]

mod emptied_tests {
    use crate::announce::ManifestEntry;
    use crate::describe::derive_emptied_directories;
    use crate::LiveTreeAuthority;

    fn authority(root: &std::path::Path) -> LiveTreeAuthority {
        let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
        LiveTreeAuthority::from_rooted(rooted, root).unwrap()
    }

    #[test]
    fn emptied_dirs_derive_from_real_reads_not_plan_guesses() {
        let dir = std::env::temp_dir().join(format!("ckpt-emptied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("inner/leaf")).unwrap();
        let _dir_guard = checkpoint_testdir::TestDir::adopt(&dir);
        std::fs::write(dir.join("inner/leaf/doomed.txt"), b"x").unwrap();
        std::fs::write(dir.join("inner/keeper.txt"), b"y").unwrap();
        std::fs::create_dir_all(dir.join("emptyline/leaf")).unwrap();
        std::fs::write(dir.join("emptyline/leaf/gone.txt"), b"z").unwrap();
        let auth = authority(&dir);
        let doomed = vec![
            "inner/leaf/doomed.txt".to_string(),
            "emptyline/leaf/gone.txt".to_string(),
        ];
        let (emptied, kept) = derive_emptied_directories(&auth, &doomed, &[]).unwrap();
        assert!(
            emptied.contains(&"inner/leaf".to_string()),
            "leaf empties: {emptied:?}"
        );
        assert!(emptied.contains(&"emptyline/leaf".to_string()));
        // inner KEEPS keeper.txt — named with the count.
        let kept_inner = kept.iter().find(|(d, _)| d == "inner").expect("inner kept");
        assert_eq!(kept_inner.1, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_survivor_prevents_husk_announcement() {
        // ORACLE LAW: a directory holding a manifest entry is never a husk —
        // the restore writes it back underneath the deletes.
        let dir = std::env::temp_dir().join(format!("ckpt-survives-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let _dir_guard = checkpoint_testdir::TestDir::adopt(&dir);
        std::fs::write(dir.join("sub/old.txt"), b"x").unwrap();
        let auth = authority(&dir);
        let doomed = vec!["sub/old.txt".to_string()];
        let survivors = vec![ManifestEntry::File {
            path: "sub/new.txt".into(),
            digest: "0".repeat(64),
            size: 1,
            mode: None,
        }];
        let (emptied, _) = derive_emptied_directories(&auth, &doomed, &survivors).unwrap();
        assert!(emptied.is_empty(), "survivor keeps sub alive: {emptied:?}");
        // And without the survivor it empties again.
        let (emptied, _) = derive_emptied_directories(&auth, &doomed, &[]).unwrap();
        assert_eq!(emptied, vec!["sub".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_sibling_parent_is_disjoint_kept_or_emptied_never_both() {
        // p/a/file and p/b/file both doomed: ONE pass over pre-collected
        // candidates decides p exactly once.
        let dir = std::env::temp_dir().join(format!("ckpt-sibs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("p/a")).unwrap();
        let _dir_guard = checkpoint_testdir::TestDir::adopt(&dir);
        std::fs::create_dir_all(dir.join("p/b")).unwrap();
        std::fs::write(dir.join("p/a/file"), b"x").unwrap();
        std::fs::write(dir.join("p/b/file"), b"y").unwrap();
        std::fs::write(dir.join("p/keeper"), b"z").unwrap();
        let auth = authority(&dir);
        let doomed = vec!["p/a/file".to_string(), "p/b/file".to_string()];
        let (emptied, kept) = derive_emptied_directories(&auth, &doomed, &[]).unwrap();
        assert!(emptied.iter().all(|e| e != "p"), "p keeps a child");
        assert_eq!(
            kept.iter().filter(|(d, _)| d == "p").count(),
            1,
            "p appears exactly once among kept: {kept:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn emptied_dirs_derive_parent_under_dt_unknown_and_keep_on_metadata_error() {
        use checkpoint_fs::dt_unknown_test::{force_unknown_entries, on_metadata};

        let dir =
            std::env::temp_dir().join(format!("ckpt-emptied-dt-unknown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("emptyline/leaf")).unwrap();
        let _dir_guard = checkpoint_testdir::TestDir::adopt(&dir);
        std::fs::write(dir.join("emptyline/leaf/gone.txt"), b"z").unwrap();
        let auth = authority(&dir);
        let doomed = vec!["emptyline/leaf/gone.txt".to_string()];

        // Under DT_UNKNOWN, `emptyline/leaf` resolves as a dir and is in
        // `emptied`, so its parent `emptyline` is also reported as emptied.
        {
            let _unknown = force_unknown_entries();
            let (emptied, kept) = derive_emptied_directories(&auth, &doomed, &[]).unwrap();
            assert_eq!(
                emptied,
                vec!["emptyline/leaf".to_string(), "emptyline".to_string()],
                "kept: {kept:?}"
            );
            assert!(kept.is_empty(), "{kept:?}");
        }

        // On metadata failure for `emptyline/leaf`, fail-safe-by-design keeps
        // the parent instead of reporting it as emptied.
        {
            let _unknown = force_unknown_entries();
            let _meta = on_metadata(|rel| {
                if rel == "emptyline/leaf" {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected EACCES on husk child metadata",
                    ));
                }
                Ok(())
            });
            let (emptied, kept) = derive_emptied_directories(&auth, &doomed, &[]).unwrap();
            assert_eq!(emptied, vec!["emptyline/leaf".to_string()]);
            assert_eq!(kept, vec![("emptyline".to_string(), 1)]);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

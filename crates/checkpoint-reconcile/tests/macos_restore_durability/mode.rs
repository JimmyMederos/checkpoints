use std::os::unix::fs::{MetadataExt, PermissionsExt};

use checkpoint_fs::directory_sync_test::observe_file;

use super::*;

fn file_id(path: &Path) -> HandleIdentity {
    let metadata = fs::metadata(path).unwrap();
    HandleIdentity {
        device: metadata.dev(),
        inode: u128::from(metadata.ino()),
    }
}

#[test]
fn a_mode_only_repair_syncs_the_changed_inode_and_can_retry_a_failure() {
    for fail_first in [false, true] {
        let restore = Restore::new();
        let file = restore.tree.join("file");
        fs::write(&file, BYTES).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let original = file_id(&file);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _hook = observe_file({
            let seen = Arc::clone(&seen);
            move |id, mode| {
                seen.lock().unwrap().push((id, mode & 0o7777));
                if fail_first && id == original {
                    return Err(io::Error::from_raw_os_error(5)); // EIO
                }
                Ok(())
            }
        });
        let wanted = plan(
            &[],
            vec![Write::File {
                path: "file".into(),
                digest: sha256_hex(BYTES),
                size: BYTES.len() as u64,
                mode: Some(0o755),
            }],
        );
        let first = restore.run(&wanted, None);
        assert_eq!(file_id(&file), original);
        assert_eq!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(id, _)| *id == original)
                .copied()
                .collect::<Vec<_>>(),
            [(original, 0o755)]
        );

        if fail_first {
            let error = first.unwrap_err();
            assert_eq!(error.code, "restore/chmod-failed", "{error}");
            assert!(error.message.contains("EIO"), "{error}");
            let prior = restore.interrupted();
            let outcome = restore.run(&wanted, Some(prior)).unwrap();
            assert_eq!(outcome.written, ["file"]);
            let replacement = file_id(&file);
            assert_ne!(replacement, original);
            assert_eq!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .filter(|(id, _)| *id == replacement)
                    .copied()
                    .collect::<Vec<_>>(),
                [(replacement, 0o755)]
            );
        } else {
            let outcome = first.unwrap();
            assert_eq!(outcome.mode_repaired, ["file"]);
            assert!(outcome.written.is_empty());
        }
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o7777, 0o755);
        assert_eq!(fs::read(&file).unwrap(), BYTES);
        restore.assert_complete();
    }
}

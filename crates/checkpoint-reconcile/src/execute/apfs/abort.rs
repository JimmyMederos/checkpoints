//! APFS binding updates for whole-tree `--abort` runs that clear emptyable
//! blocking directories before restoring the original file or symlink.

use checkpoint_fs::EntryKind;

use super::Bindings;
use crate::apfs::join;

impl Bindings {
    /// Drop the blocking directory leaf from each cleared write target so the
    /// write pass expects the name to be vacant after Phase 4b removes it.
    pub(crate) fn clear_blocking_write_targets(&mut self, cleared_writes: &[String]) {
        for planned in cleared_writes {
            let Some(target) = self.writes.get_mut(planned) else {
                continue;
            };
            if target
                .existing_leaf
                .is_some_and(|leaf| leaf.kind == EntryKind::Dir)
            {
                target.components.pop();
                let leaf = planned
                    .rsplit_once('/')
                    .map_or(planned.as_str(), |(_, name)| name);
                let parent = target
                    .components
                    .last()
                    .map_or("", |binding| binding.listed.as_str());
                let new_path = join(parent, leaf);
                target.existing_leaf = None;
                target.vacant = Some(new_path.clone());
                target.path = new_path;
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use checkpoint_cas::BlobReader;
    use checkpoint_format::{sha256_hex, CheckpointError};
    #[cfg(target_os = "linux")]
    use checkpoint_fs::apfs::ApfsNamePolicy;
    use checkpoint_fs::PlatformRootedDir;

    use crate::announce::{ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
    use crate::describe::{
        inspect_intent, record_intent, AnnouncedTotals, Lineage, RestoreInspection, RestoreIntent,
        RestorePhase, RestoreTarget, VERB_RESTORE_FILES,
    };
    use crate::execute::{
        confirm_plan_abort, execute_restore_abort, ExecuteArgs, RestoreContext, RestorePlan,
    };
    use crate::{LiveTreeAuthority, RescueDigests, RescueRef, RescueSink};

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = checkpoint_testdir::remove_tree(&self.0);
        }
    }

    struct ScanRescue;
    impl RescueSink for ScanRescue {
        fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
            Ok(RescueRef {
                ref_: "pre-abort-1206@abcd1234".to_string(),
                head: Some("pre-abort-1206".to_string()),
                id: None,
                digests: Some(RescueDigests::scan(root)?),
            })
        }
    }

    fn scratch(tag: &str) -> Scratch {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-apfs-abort-{tag}-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn apfs_authority(root: &Path) -> LiveTreeAuthority {
        let rooted = PlatformRootedDir::open(root).unwrap();
        let authority = LiveTreeAuthority::from_rooted(rooted, root).unwrap();
        #[cfg(target_os = "linux")]
        let authority = LiveTreeAuthority {
            apfs_names: Some(ApfsNamePolicy::CONSERVATIVE),
            ..authority
        };
        authority
    }

    fn write_blob(store_root: &Path, bytes: &[u8]) -> String {
        let digest = sha256_hex(bytes);
        let shard = store_root.join("objects").join(&digest[..2]);
        fs::create_dir_all(&shard).unwrap();
        fs::write(shard.join(&digest), bytes).unwrap();
        digest
    }

    #[test]
    fn apfs_whole_tree_abort_clears_blocking_dirs_and_restores_original_files() {
        let scratch = scratch("swap");
        let tree = scratch.0.join("tree");
        let store_root = scratch.0.join("store");
        let control = store_root.join("restore");
        fs::create_dir_all(tree.join("a/sub")).unwrap();
        fs::create_dir_all(tree.join("nested/f")).unwrap();
        fs::create_dir_all(&control).unwrap();
        fs::write(tree.join("a/b"), b"written-b").unwrap();
        fs::write(tree.join("a/sub/c"), b"written-c").unwrap();
        fs::write(tree.join("nested/f/child"), b"written-child").unwrap();

        let orig_a = b"original file a";
        let orig_nested = b"original nested file";
        let digest_a = write_blob(&store_root, orig_a);
        let digest_nested = write_blob(&store_root, orig_nested);
        let blobs = BlobReader::new(&checkpoint_format::layout(&store_root));
        let auth = apfs_authority(&tree);

        let prior = RestoreIntent {
            phase: RestorePhase::Writing,
            root: auth.root_real().to_string_lossy().into_owned(),
            root_id: auth.identity_summary(),
            rescue_ref: "pre-restore-1206@11111111".to_string(),
            rescue_head: Some("pre-restore-1206".to_string()),
            announced: AnnouncedTotals {
                count: 2,
                total_bytes: 35,
                overwrite_count: 0,
                overwrite_bytes: 0,
            },
            confirmed_unusual: true,
            unusual_reasons: vec![],
            planned_deletes: vec!["a".into(), "nested/f".into()],
            planned_writes: vec!["a/b".into(), "a/sub/c".into(), "nested/f/child".into()],
            plan_digest: None,
            started_at: "2026-01-01T00:00:00.000Z".to_string(),
            finished_at: None,
            lineage: Some(Lineage {
                attempt: 1,
                target: RestoreTarget {
                    verb: VERB_RESTORE_FILES.to_string(),
                    target_id: "1".repeat(64),
                    target_head: Some("main".to_string()),
                    target_ref: "main".to_string(),
                    scope: None,
                    resolved_scope: None,
                },
                rescue_id: None,
                later_rescues: vec![],
                durability_unconfirmed: false,
                durability_dirs: None,
                resolved_planned_paths: false,
                current_ignore: Default::default(),
            }),
        };
        record_intent(&control, &prior).unwrap();

        let plan = RestorePlan {
            delete_paths: vec!["a/b".into(), "a/sub/c".into(), "nested/f/child".into()],
            source_tip: None,
            entries: vec![
                ManifestEntry::File {
                    path: "a".into(),
                    digest: digest_a,
                    size: orig_a.len() as u64,
                    mode: None,
                },
                ManifestEntry::File {
                    path: "nested/f".into(),
                    digest: digest_nested,
                    size: orig_nested.len() as u64,
                    mode: None,
                },
            ],
            store_root_real: Some(store_root.clone()),
            floor_paths: vec![],
            protected_by_boundary: vec![],
            inert_by_boundary: vec![],
            root_override: None,
            current_ignore: Default::default(),
        };
        let ctx = RestoreContext {
            supersede: Some(prior),
            ..RestoreContext::default()
        };
        let token =
            confirm_plan_abort(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true, &ctx).unwrap();
        let control_rooted = PlatformRootedDir::open(&control).unwrap();
        let outcome = execute_restore_abort(
            &auth,
            &plan,
            &ExecuteArgs::held(control.clone(), &control_rooted),
            Some(&token),
            Some(&ScanRescue),
            Some(&blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
            &ctx,
        )
        .unwrap();

        assert_eq!(fs::read(tree.join("a")).unwrap(), orig_a);
        assert_eq!(fs::read(tree.join("nested/f")).unwrap(), orig_nested);
        assert!(outcome.removed_dirs.contains(&"a/sub".to_string()));
        assert!(outcome.removed_dirs.contains(&"a".to_string()));
        assert!(outcome.removed_dirs.contains(&"nested/f".to_string()));
        assert!(matches!(
            inspect_intent(&control).unwrap(),
            RestoreInspection::Complete(_)
        ));
    }
}

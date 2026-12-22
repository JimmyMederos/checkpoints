use std::collections::HashSet;
use std::path::{Path, PathBuf};

use checkpoint_capture::payload::MemorySink;
use checkpoint_capture::{CaptureRequest, IgnoreSet};
use checkpoint_format::{sha256_hex, JsonValue};
use checkpoint_fs::{NameSemantics, PlatformRootedDir};

use super::{non_apfs_required_rescue_paths, NameResolver};
use crate::announce::ManifestEntry;
use crate::{LiveTreeAuthority, RescueDigests};
// Only the executor test below, which does not run on macOS (APFS).
#[cfg(not(target_os = "macos"))]
use {
    crate::announce::DEFAULT_DELETE_THRESHOLDS,
    crate::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan},
    crate::{RescueRef, RescueSink},
    checkpoint_format::CheckpointError,
};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ckpt-required-rescue-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

fn write_entry(path: &str, bytes: &[u8]) -> ManifestEntry {
    ManifestEntry::File {
        path: path.to_string(),
        digest: sha256_hex(bytes),
        size: bytes.len() as u64,
        mode: None,
    }
}

fn non_apfs_ci_authority(root: &Path) -> LiveTreeAuthority {
    let rooted = PlatformRootedDir::open(root).unwrap();
    let authority = LiveTreeAuthority::from_rooted(rooted, root).unwrap();
    LiveTreeAuthority {
        names: NameSemantics {
            case_insensitive: true,
            ..authority.names
        },
        per_dir_casefold: false,
        apfs_names: None,
        native_apfs: false,
        ..authority
    }
}

fn write_rel(root: &Path, rel: &str, bytes: &[u8]) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(full, bytes).unwrap();
}

#[test]
fn non_apfs_required_rescue_paths_resolves_on_disk_leaves_without_following_links() {
    let dir = scratch("resolve");
    let root = dir.0.join("tree");
    let outside = dir.0.join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    write_rel(&outside, "x", b"outside-secret");

    write_rel(&root, "build/x", b"local-precious");
    write_rel(&root, "build/sibling.txt", b"ignored-sibling");
    write_rel(&root, "build/sub/Y", b"deep-folded");
    write_rel(&root, "foo.tmp", b"leaf-folded");
    write_rel(&root, "exact.txt", b"exact");
    write_rel(&root, "a_dir/child", b"inside-dir");
    write_rel(&root, "a_file", b"file-at-parent");
    write_rel(&root, "skipped/file", b"boundary");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, root.join("sym_dir")).unwrap();
        std::os::unix::fs::symlink("exact.txt", root.join("a_link")).unwrap();
    }

    let entries = vec![
        write_entry("build/x", b"ckpt"),
        write_entry("build/sub/Y", b"ckpt"),
        write_entry("foo.tmp", b"ckpt"),
        write_entry("exact.txt", b"ckpt"),
        write_entry("a_dir", b"ckpt"),
        write_entry("a_file/child", b"ckpt"),
        write_entry("sym_dir/x", b"ckpt"),
        write_entry("a_link", b"ckpt"),
        write_entry("absent/file", b"ckpt"),
        write_entry("skipped/file", b"ckpt"),
    ];
    let skipped = HashSet::from(["skipped/file"]);
    let authority = non_apfs_ci_authority(&root);
    let required =
        non_apfs_required_rescue_paths(&mut NameResolver::new(&authority), &entries, &skipped)
            .unwrap();

    let mut expected = vec![
        "build/sub/Y".to_string(),
        "build/x".to_string(),
        "exact.txt".to_string(),
        "foo.tmp".to_string(),
    ];
    #[cfg(unix)]
    expected.push("a_link".to_string());
    expected.sort();
    let mut actual: Vec<_> = required.into_iter().map(|(_, path)| path).collect();
    actual.sort();
    assert_eq!(actual, expected);

    // Also works when listings report DT_UNKNOWN (EntryKind::Unknown).
    let required_dt_unknown = {
        let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
        non_apfs_required_rescue_paths(&mut NameResolver::new(&authority), &entries, &skipped)
            .unwrap()
    };
    let mut actual: Vec<_> = required_dt_unknown
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    actual.sort();
    assert_eq!(actual, expected);
}

#[test]
fn required_leaves_do_not_expand_the_rescue_selection() {
    let dir = scratch("capture");
    let root = dir.0.join("tree");
    write_rel(&root, ".ckptignore", b"build/\n*.tmp\n");
    write_rel(&root, "build/x", b"local-precious");
    write_rel(&root, "build/sibling.txt", b"ignored-sibling");
    write_rel(&root, "foo.tmp", b"local-tmp");
    write_rel(&root, "other.tmp", b"ignored-tmp");
    write_rel(&root, "keep.txt", b"kept");

    let authority = non_apfs_ci_authority(&root);
    let entries = vec![
        write_entry("build/x", b"from-checkpoint"),
        write_entry("foo.tmp", b"from-checkpoint"),
        write_entry("keep.txt", b"from-checkpoint"),
    ];
    let required = non_apfs_required_rescue_paths(
        &mut NameResolver::new(&authority),
        &entries,
        &HashSet::new(),
    )
    .unwrap();
    let req_refs: Vec<&str> = required.iter().map(|(_, path)| path.as_str()).collect();
    assert_eq!(req_refs, ["build/x", "foo.tmp", "keep.txt"]);

    let selectors = vec!["build".to_string(), "foo.tmp".to_string()];
    let request = CaptureRequest {
        ignore: Some(IgnoreSet::from_text("build/\n*.tmp\n")),
        scope_selectors: Some(selectors.clone()),
        ..CaptureRequest::default()
    };
    let mut sink = MemorySink::default();
    let outcome = authority
        .capture_rescue_files(request, &req_refs, &mut sink)
        .unwrap();
    let digests = RescueDigests::from_payload_for(&outcome.payload, true);

    // The required leaves bypass ignore only inside the selection.
    assert!(digests.get("Build/x").is_some());
    assert!(digests.get("build/x").is_some());
    assert!(digests.get("Foo.TMP").is_some());
    assert!(digests.get("keep.txt").is_none());
    assert_eq!(
        crate::manifest::TreeManifest::from_payload(&outcome.payload)
            .unwrap()
            .scope(),
        Some(selectors.as_slice())
    );
    // Ignored siblings were NOT pulled into the rescue.
    assert!(digests.get("build/sibling.txt").is_none());
    assert!(digests.get("other.tmp").is_none());
    // The original ignore patterns stay recorded verbatim in the rescue payload.
    let patterns: Vec<&str> = outcome
        .payload
        .as_object()
        .and_then(|o| o.get("ignore"))
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("patterns"))
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(JsonValue::as_str)
        .collect();
    assert_eq!(patterns, vec!["build/", "*.tmp"]);
}

#[test]
fn folding_hints_without_a_case_insensitive_root_still_require_rescue() {
    let dir = scratch("uncertain");
    write_rel(&dir.0, "build/kept", b"local bytes");
    for names in [
        NameSemantics {
            uncertain: true,
            ..NameSemantics::default()
        },
        NameSemantics {
            may_fold_case: true,
            ..NameSemantics::default()
        },
    ] {
        let authority = LiveTreeAuthority {
            names,
            ..non_apfs_ci_authority(&dir.0)
        };
        let entries = [write_entry("build/kept", b"checkpoint bytes")];
        let required = non_apfs_required_rescue_paths(
            &mut NameResolver::new(&authority),
            &entries,
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(
            required,
            [(String::from("build/kept"), String::from("build/kept"))]
        );
        let mut sink = MemorySink::default();
        let outcome = authority
            .capture_rescue_files(
                CaptureRequest {
                    ignore: Some(IgnoreSet::from_text("build/")),
                    scope_selectors: Some(vec!["build".into()]),
                    ..CaptureRequest::default()
                },
                &[&required[0].1],
                &mut sink,
            )
            .unwrap();
        let digests = RescueDigests::from_payload_for(&outcome.payload, false);
        assert!(digests.get("build/kept").is_some());
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn non_apfs_execute_passes_required_leaves_to_sink_and_refuses_pre_intent_if_missed() {
    struct IgnoringSink;
    impl RescueSink for IgnoringSink {
        fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
            Ok(RescueRef {
                ref_: "pre-restore@1".into(),
                head: Some("pre-restore".into()),
                id: None,
                digests: Some(RescueDigests::scan(root)?),
            })
        }
    }

    struct HonoringSink {
        ignore: IgnoreSet,
    }
    impl RescueSink for HonoringSink {
        fn capture(&self, _root: &Path) -> Result<RescueRef, CheckpointError> {
            unreachable!("execute calls capture_from_authority")
        }

        fn capture_from_authority(
            &self,
            authority: &LiveTreeAuthority,
            required: &[&str],
        ) -> Result<RescueRef, CheckpointError> {
            let mut sink = MemorySink::default();
            let outcome = authority.capture_rescue_files(
                CaptureRequest {
                    ignore: Some(self.ignore.clone()),
                    ..CaptureRequest::default()
                },
                required,
                &mut sink,
            )?;
            let case_insensitive =
                authority.apfs_names().is_none() && authority.name_semantics().case_insensitive;
            Ok(RescueRef {
                ref_: "pre-restore@2".into(),
                head: Some("pre-restore".into()),
                id: None,
                digests: Some(RescueDigests::from_payload_for(
                    &outcome.payload,
                    case_insensitive,
                )),
            })
        }
    }

    let dir = scratch("execute-required");
    let tree = dir.0.join("tree");
    let store = dir.0.join("store");
    let control = store.join("restore");
    std::fs::create_dir_all(&control).unwrap();
    write_rel(&tree, ".ckptignore", b"build/\n");
    write_rel(&tree, "build/x", b"local-precious");
    write_rel(&tree, "build/sibling.txt", b"ignored-sibling");
    write_rel(&tree, "stray.txt", b"doomed");

    let restored = b"from-checkpoint";
    let digest = sha256_hex(restored);
    let shard = store.join("objects").join(&digest[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&digest), restored).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store));

    // 1. A sink that ignores `required` skips `build/x`: executor refuses
    // pre-intent before deleting `stray.txt` or writing restore-intent.json.
    let authority = non_apfs_ci_authority(&tree);
    let plan = RestorePlan {
        delete_paths: vec!["stray.txt".into()],
        entries: vec![write_entry("build/x", restored)],
        source_tip: None,
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        root_override: None,
        current_ignore: Default::default(),
    };
    let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let err = execute_restore(
        &authority,
        &plan,
        &ExecuteArgs {
            control_dir: control.clone(),
            control: None,
            dry_run: false,
        },
        Some(&token),
        Some(&IgnoringSink),
        Some(&blobs),
        None,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/changed-after-rescue", "{}", err.message);
    assert!(
        err.message
            .contains("the rescue did not capture \"build/x\"")
            && err.message.contains(".ckptignore")
            && err.message.contains("Nothing was changed"),
        "{}",
        err.message
    );
    assert_eq!(std::fs::read(tree.join("stray.txt")).unwrap(), b"doomed");
    assert_eq!(
        std::fs::read(tree.join("build/x")).unwrap(),
        b"local-precious"
    );
    assert!(!control.join("restore-intent.json").exists());

    // 2. A sink that honors `required` (like StoreRescue) captures `build/x`
    // even under `build/`, so restoring (or `--abort`ing) `build/x` completes
    // cleanly while leaving `build/sibling.txt` untouched.
    let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let outcome = execute_restore(
        &authority,
        &plan,
        &ExecuteArgs {
            control_dir: control.clone(),
            control: None,
            dry_run: false,
        },
        Some(&token),
        Some(&HonoringSink {
            ignore: IgnoreSet::from_text("build/\n"),
        }),
        Some(&blobs),
        None,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    assert_eq!(outcome.deleted, vec!["stray.txt"]);
    assert_eq!(outcome.written, vec!["build/x"]);
    assert_eq!(std::fs::read(tree.join("build/x")).unwrap(), restored);
    assert_eq!(
        std::fs::read(tree.join("build/sibling.txt")).unwrap(),
        b"ignored-sibling"
    );
    assert!(!tree.join("stray.txt").exists());
}

#[cfg(not(target_os = "macos"))]
#[test]
fn case_sensitive_execute_refuses_pre_intent_before_writing_when_rescue_misses_an_overwrite() {
    struct EmptySink;
    impl RescueSink for EmptySink {
        fn capture(&self, _root: &Path) -> Result<RescueRef, CheckpointError> {
            Ok(RescueRef {
                ref_: crate::NOTHING_TO_RESCUE.into(),
                head: None,
                id: None,
                digests: Some(RescueDigests::empty()),
            })
        }
    }

    let dir = scratch("cs-pre-intent-coverage");
    let tree = dir.0.join("tree");
    let store = dir.0.join("store");
    let control = store.join("restore");
    std::fs::create_dir_all(&control).unwrap();
    write_rel(&tree, "dir/b.txt", b"existing target b");

    let restored_a = b"from-rescue-a";
    let restored_b = b"from-rescue-b";
    for bytes in [restored_a.as_slice(), restored_b.as_slice()] {
        let digest = sha256_hex(bytes);
        let shard = store.join("objects").join(&digest[..2]);
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::write(shard.join(&digest), bytes).unwrap();
    }
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store));
    let rooted = PlatformRootedDir::open(&tree).unwrap();
    let authority = LiveTreeAuthority {
        names: NameSemantics::default(),
        apfs_names: None,
        native_apfs: false,
        ..LiveTreeAuthority::from_rooted(rooted, &tree).unwrap()
    };
    let plan = RestorePlan {
        delete_paths: vec![],
        entries: vec![
            write_entry("dir/a.txt", restored_a),
            write_entry("dir/b.txt", restored_b),
        ],
        source_tip: None,
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        root_override: None,
        current_ignore: Default::default(),
    };
    let token = confirm_plan(&authority, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let err = execute_restore(
        &authority,
        &plan,
        &ExecuteArgs {
            control_dir: control.clone(),
            control: None,
            dry_run: false,
        },
        Some(&token),
        Some(&EmptySink),
        Some(&blobs),
        None,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/changed-after-rescue", "{}", err.message);
    assert!(
        err.message.contains("Nothing was changed"),
        "expected pre-intent refusal, got: {}",
        err.message
    );
    assert!(
        !tree.join("dir/a.txt").exists(),
        "must not create dir/a.txt before proving rescue coverage of dir/b.txt"
    );
    assert_eq!(
        std::fs::read(tree.join("dir/b.txt")).unwrap(),
        b"existing target b"
    );
    assert!(
        !control.join("restore-intent.json").exists(),
        "must not write restore-intent.json when rescue missed dir/b.txt"
    );
}

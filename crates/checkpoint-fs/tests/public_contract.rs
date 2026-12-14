//! Executable snapshot for the public surface and refusal vocabulary.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[test]
fn frozen_root_surface_still_compiles() {
    #[allow(unused_imports)]
    use checkpoint_fs::{
        validate_rel_path, ByteBudget, ContentExpectation, DirEntryInfo, EntryKind, EntryMeta,
        HandleIdentity, PlatformDir, PlatformRootedDir, PublishOptions, PublishOutcome, RootedDir,
        SpecialKind, StagedPublication, StreamOutcome, SymlinkOutcome, MAX_PATH_COMPONENTS,
        MODE_MASK,
    };

    #[cfg(windows)]
    #[allow(unused_imports)]
    use checkpoint_fs::WinRootedDir;
    #[cfg(target_os = "linux")]
    #[allow(unused_imports)]
    use checkpoint_fs::{CapRootedDir, StdRootedDir};

    let _ = (MAX_PATH_COMPONENTS, MODE_MASK);
}

#[test]
fn frozen_module_surface_still_compiles() {
    #[allow(unused_imports)]
    use checkpoint_fs::backend::{
        file_identity, DirEntryInfo, DirHandle, EntryKind, EntryMeta, HandleIdentity, PlatformGap,
        SpecialKind,
    };
    #[allow(unused_imports)]
    use checkpoint_fs::budget::{override_hint, BudgetPolicy, ByteBudget, BUDGET_OVERRIDES_ENV};
    #[allow(unused_imports)]
    use checkpoint_fs::error::{
        budget_exceeded, io, path_invalid, platform_unavailable, type_mismatch,
    };
    #[allow(unused_imports)]
    use checkpoint_fs::path::{validate_rel_path, MAX_PATH_COMPONENTS};
    #[allow(unused_imports)]
    use checkpoint_fs::rooted::{
        ContentExpectation, PublishOptions, PublishOutcome, RootedDir, StagedPublication,
        StreamOutcome, SymlinkOutcome, MODE_MASK,
    };

    let _ = (
        ByteBudget::STORE_CONFIG,
        ByteBudget::CURRENT_HEAD,
        ByteBudget::HEAD,
        ByteBudget::RECORD,
        ByteBudget::RESTORE_INTENT,
        ByteBudget::JOURNAL_LINE,
        ByteBudget::JOURNAL_BYTES,
        ByteBudget::JOURNAL_ROWS,
        ByteBudget::JOURNAL_ROW_BYTES,
        ByteBudget::JOURNAL_WITNESS_BYTES,
        ByteBudget::ENV_STATE_MANIFEST,
        ByteBudget::FILES_MANIFEST,
        ByteBudget::FILES_CONTENT,
        ByteBudget::DIR_ENTRIES,
        ByteBudget::WALK_DIRS,
        ByteBudget::WALK_ENTRIES,
        ByteBudget::WALK_RECORDS,
        ByteBudget::WALK_RECORD_BYTES,
        ByteBudget::POLICY_ROLES,
        PublishOptions::DURABLE,
        PublishOptions::ATOMIC_ONLY,
    );

    #[cfg(target_os = "linux")]
    {
        let _ = std::mem::size_of::<checkpoint_fs::backend::std_impl::StdDir>();
        let _ = std::mem::size_of::<checkpoint_fs::backend::cap_impl::CapDir>();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::mem::size_of::<checkpoint_fs::backend::std_impl::StdDir>();
        let _ = checkpoint_fs::StdRootedDir::apfs_name_policy;
        let _ = checkpoint_fs::apfs::ApfsNamePolicy::component_key;
    }
    #[cfg(windows)]
    {
        let _ = std::mem::size_of::<checkpoint_fs::backend::windows_impl::WinDir>();
        let _ = checkpoint_fs::backend::windows_impl::ERROR_CANT_RESOLVE_FILENAME;
        let _ = checkpoint_fs::backend::windows_impl::ERROR_DIRECTORY;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = checkpoint_fs::backend::unavailable_impl::UnavailableDir;
        let _ = checkpoint_fs::backend::unavailable_impl::SELECTED_ON;
    }
}

#[allow(dead_code)]
fn frozen_rooted_methods_still_compile<D: checkpoint_fs::backend::DirHandle>(
    root: &mut checkpoint_fs::RootedDir<D>,
) {
    use checkpoint_fs::{
        ByteBudget, ContentExpectation, PublishOptions, PublishOutcome, RootedDir,
        StagedPublication, StreamOutcome, SymlinkOutcome,
    };

    let _ = RootedDir::<D>::open;
    let _ = RootedDir::<D>::identity;
    let _ = RootedDir::<D>::forbid_identity;
    let _ = RootedDir::<D>::open_child_root;
    let _ = RootedDir::<D>::open_child_root_no_xdev;
    let _ = RootedDir::<D>::child_is_mount_root;
    let _ = RootedDir::<D>::root_entries;
    let _ = RootedDir::<D>::revalidate;
    let _ = RootedDir::<D>::revalidate_binding;
    let _ = RootedDir::<D>::metadata;
    let _ = RootedDir::<D>::read_dir;
    let _ = RootedDir::<D>::symlink_target;
    let _ = RootedDir::<D>::open_regular_file;
    let _ = RootedDir::<D>::read_dir_bounded;
    let _ = RootedDir::<D>::stream_file;
    let _ = RootedDir::<D>::hash_file_streaming;
    let _ = RootedDir::<D>::read_file_bounded;
    let _ = RootedDir::<D>::ensure_dir_all;
    let _ = RootedDir::<D>::durable_write;
    let _ = RootedDir::<D>::durable_write_with_mode;
    let _ = RootedDir::<D>::durable_promote;
    let _ = RootedDir::<D>::stage_publication;
    let _ = RootedDir::<D>::stage_named_publication;
    let _ = RootedDir::<D>::create_symlink;
    let _ = RootedDir::<D>::chmod;
    let _ = RootedDir::<D>::remove_entry;
    let _ = RootedDir::<D>::remove_empty_dir;
    let _ = StagedPublication::<D>::staging_name;
    let _ = StagedPublication::<D>::promote;
    let _ = StagedPublication::<D>::discard;

    let expectation = ContentExpectation {
        sha256_hex: "",
        budget: ByteBudget::custom("contract", 0),
    };
    let options = PublishOptions {
        fsync: false,
        on_boundary: None,
        on_pre_promote: None,
        expected_content: Some(expectation),
    };
    let stream = StreamOutcome { bytes: 0 };
    let publish = PublishOutcome { dir_synced: false };
    let link = SymlinkOutcome::Created;
    let replaced = SymlinkOutcome::Replaced {
        replaced: checkpoint_fs::EntryKind::File,
    };
    let _ = (
        root,
        options.fsync,
        options.on_boundary,
        options.on_pre_promote,
        options.expected_content,
        expectation.sha256_hex,
        expectation.budget,
        stream.bytes,
        publish.dir_synced,
        link,
        replaced,
    );
}

#[test]
fn cleanup_modules_remain_private() {
    let rooted = fs::read_to_string(source_root().join("rooted.rs")).expect("read rooted.rs");
    for module in ["identity", "publication", "read", "tree"] {
        assert_eq!(
            rooted
                .lines()
                .filter(|line| line.trim() == format!("mod {module};"))
                .count(),
            1,
            "{module} must exist exactly once as a private module"
        );
        assert!(!rooted
            .lines()
            .any(|line| line.trim() == format!("pub mod {module};")));
    }
}

#[test]
fn fs_owned_refusal_snapshot_is_exact() {
    let mut files = Vec::new();
    rust_files(&source_root(), &mut files);
    let mut found = BTreeSet::new();
    for file in files {
        let source = fs::read_to_string(file).expect("read Rust source");
        for quoted in source.split('"').skip(1).step_by(2) {
            if quoted.starts_with("fs/") && refusal_shape(quoted) {
                found.insert(quoted.to_string());
            }
        }
    }

    let expected = BTreeSet::from([
        "fs/apfs-name-unwritable",
        "fs/aside-lost",
        "fs/budget-exceeded",
        "fs/budget-override-invalid",
        "fs/case-sensitive-directory",
        "fs/cloud-sync-root",
        "fs/delete-semantics-unavailable",
        "fs/file-identity-changed",
        "fs/forbidden-identity",
        "fs/fresh-tree-changed",
        "fs/held-open",
        "fs/link-unsupported",
        "fs/mount-boundary",
        "fs/mount-guard-unavailable",
        "fs/name-taken-aside-kept",
        "fs/path-invalid",
        "fs/platform-unavailable",
        "fs/private-dir-changed",
        "fs/promote-unverified",
        "fs/removal-recovery-conflict",
        "fs/removal-recovery-failed",
        "fs/removal-transition-exists",
        "fs/replaced-half-done",
        "fs/reparse-point-refused",
        "fs/root-identity-changed",
        "fs/type-mismatch",
        "fs/unsupported-volume",
    ])
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(found, expected);
}

fn refusal_shape(value: &str) -> bool {
    let Some((family, code)) = value.split_once('/') else {
        return false;
    };
    !family.is_empty()
        && !code.is_empty()
        && family
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch == '-')
        && code
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.file_name().is_some_and(|name| name != "tests.rs")
            && path.extension().is_some_and(|extension| extension == "rs")
        {
            out.push(path);
        }
    }
}

#[test]
fn witnessed_durable_removal_surface_is_typed_and_opaque() {
    type FsResult<T> = Result<T, checkpoint_format::CheckpointError>;
    type StageFn = fn(
        &checkpoint_fs::PlatformRootedDir,
        &str,
        &str,
        &checkpoint_fs::RemovalWitness,
    ) -> FsResult<Option<checkpoint_fs::StagedRemoval>>;
    type ClaimFn = fn(
        &checkpoint_fs::PlatformRootedDir,
        &str,
        &[u8],
    ) -> FsResult<Option<checkpoint_fs::RemovalWitness>>;
    let _: fn(
        &checkpoint_fs::PlatformRootedDir,
    ) -> Result<checkpoint_fs::PlatformRootedDir, checkpoint_format::CheckpointError> =
        checkpoint_fs::PlatformRootedDir::try_clone;
    let _: fn(
        &checkpoint_fs::PlatformRootedDir,
        &std::path::Path,
    ) -> Result<(), checkpoint_format::CheckpointError> =
        checkpoint_fs::PlatformRootedDir::assert_path_binding;
    let _: fn(
        &checkpoint_fs::PlatformRootedDir,
        &str,
    )
        -> Result<Option<checkpoint_fs::RemovalWitness>, checkpoint_format::CheckpointError> =
        checkpoint_fs::PlatformRootedDir::witness_regular_file;
    let _: StageFn = checkpoint_fs::PlatformRootedDir::stage_witnessed_removal;
    let _: fn(
        &checkpoint_fs::PlatformRootedDir,
        &checkpoint_fs::StagedRemoval,
    ) -> Result<(), checkpoint_format::CheckpointError> =
        checkpoint_fs::PlatformRootedDir::finish_staged_removal;
    let _: fn(
        &checkpoint_fs::PlatformRootedDir,
        &str,
        &str,
        &checkpoint_fs::StagedRemoval,
    ) -> Result<bool, checkpoint_format::CheckpointError> =
        checkpoint_fs::PlatformRootedDir::restore_staged_removal;
    let _: fn(&checkpoint_fs::RemovalWitness) -> u64 = checkpoint_fs::RemovalWitness::len;
    let _: fn(&checkpoint_fs::RemovalWitness) -> bool = checkpoint_fs::RemovalWitness::is_empty;
    let _: fn(&checkpoint_fs::RemovalWitness) -> f64 = checkpoint_fs::RemovalWitness::modified_ms;
    let _: fn(
        &checkpoint_fs::RemovalWitness,
        u64,
    ) -> Result<Vec<u8>, checkpoint_format::CheckpointError> =
        checkpoint_fs::RemovalWitness::read_bounded;
    let _: ClaimFn = checkpoint_fs::PlatformRootedDir::create_file_exclusive_durable;
    fn promote_noreplace_compiles(
        staged: checkpoint_fs::StagedPublication<'_, checkpoint_fs::PlatformDir>,
        parent: &str,
        name: &str,
        options: checkpoint_fs::PublishOptions<'_>,
    ) -> Result<checkpoint_fs::PublishOutcome, checkpoint_format::CheckpointError> {
        staged.promote_noreplace(parent, name, options)
    }
    let _ = promote_noreplace_compiles;
}

#[test]
fn removal_marker_name_contract_is_exact() {
    use checkpoint_fs::{is_removal_marker_name, parse_removal_marker_name};

    let blob_target = format!("blob-{}", "a".repeat(64));
    let attributable = format!("marker.{blob_target}.1a2b-0123456789abcdef.tmp");
    assert_eq!(
        parse_removal_marker_name(&attributable),
        Some(Some(blob_target.as_str()))
    );
    assert!(is_removal_marker_name(&attributable));

    let swept_target = "swept-1a2b-0123456789abcdef.tmp";
    let swept_marker = format!("marker.{swept_target}.1a2b-fedcba9876543210.tmp");
    assert_eq!(
        parse_removal_marker_name(&swept_marker),
        Some(Some(swept_target))
    );
    assert!(is_removal_marker_name(&swept_marker));

    let fallback = "marker-1a2b-0123456789abcdef.tmp";
    assert_eq!(parse_removal_marker_name(fallback), Some(None));
    assert!(is_removal_marker_name(fallback));

    for rejected in [
        "marker..1a2b-0123456789abcdef.tmp",
        "marker.blob-abc.1a2b-short.tmp",
        "marker.blob-abc.1a2b-0123456789ABCDEF.tmp",
        "marker-1a2b-0123456789abcdef.keep",
        "other.blob-abc.1a2b-0123456789abcdef.tmp",
        "swept-1a2b-0123456789abcdef.tmp",
    ] {
        assert_eq!(
            parse_removal_marker_name(rejected),
            None,
            "must reject {rejected:?}"
        );
        assert!(!is_removal_marker_name(rejected));
    }
}

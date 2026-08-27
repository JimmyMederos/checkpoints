//! Executable snapshot for the Wave 3 public surface and refusal vocabulary.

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
    #[cfg(windows)]
    {
        let _ = std::mem::size_of::<checkpoint_fs::backend::windows_impl::WinDir>();
        let _ = checkpoint_fs::backend::windows_impl::ERROR_CANT_RESOLVE_FILENAME;
        let _ = checkpoint_fs::backend::windows_impl::ERROR_DIRECTORY;
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = checkpoint_fs::backend::unavailable_impl::UnavailableDir;
        let _ = checkpoint_fs::backend::unavailable_impl::SELECTED_ON;
    }
}

#[test]
fn cleanup_modules_remain_private() {
    let rooted = fs::read_to_string(source_root().join("rooted.rs")).expect("read rooted.rs");
    for module in ["identity", "publication", "read", "tree"] {
        // The modules are introduced during this wave. Until then their
        // absence is valid; once present, they must never become public.
        if rooted
            .lines()
            .any(|line| line.trim() == format!("mod {module};"))
        {
            assert!(!rooted
                .lines()
                .any(|line| line.trim() == format!("pub mod {module};")));
        }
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
        "fs/budget-exceeded",
        "fs/budget-override-invalid",
        "fs/forbidden-identity",
        "fs/path-invalid",
        "fs/platform-unavailable",
        "fs/promote-unverified",
        "fs/root-identity-changed",
        "fs/type-mismatch",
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

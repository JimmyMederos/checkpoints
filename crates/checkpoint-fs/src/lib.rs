//! checkpoint-fs — rooted filesystem authority.
//!
//! Built against `docs/FS-THREAT-MODEL.md`. Ordinary code
//! in this workspace is unsafe-free (§6 U1). This crate is
//! `#![deny(unsafe_code)]` with platform-scoped exceptions (§6 U2/U3):
//! the Windows backend (`backend::windows_impl`), the single macOS `fpathconf`
//! call in `std_impl/apfs_case.rs::StdDir::pathconf_case_sensitive`, and the
//! Darwin mount census (`mounts/darwin.rs`). On Linux all three exceptions are
//! compiled out.
//!
//! What this crate guarantees (the tests under `tests/` are the evidence;
//! see `docs/FS-THREAT-MODEL.md`):
//!
//! - [`RootedDir`]: one opened directory is the authority; all operations
//!   are component-by-component relative to opened handles (C2/R1), with
//!   no-follow on every component (C3), type checks on the handle (C4),
//!   path validation before any syscall (C5), absent-as-an-answer error
//!   normalization (C8), and atomic destination-local publication with
//!   file-fsync + rename + dir-fsync (C7/R5). Link and mode effects
//!   ([`RootedDir::create_symlink`], [`RootedDir::chmod`]) follow the same
//!   no-follow discipline end to end.
//! - [`ByteBudget`]: role-specific streaming budgets (§8); reads stream and
//!   refuse oversized input from the handle's measured size before reading.
//! - The containment core exists behind [`backend::DirHandle`] per platform:
//!   std-only via `/proc/self/fd` (Linux, zero unsafe), cap-std as the
//!   evaluated comparison backend (Linux-only), and `windows-sys`
//!   handle-relative `NtCreateFile` opens (Windows; the U2 unsafe module).
#![deny(unsafe_code)]

/// Space available to the calling account on this filesystem. These are
/// point-in-time readings. Other processes can affect the difference.
#[cfg(target_os = "linux")]
pub fn available_space(path: &std::path::Path) -> std::io::Result<u64> {
    let stat = rustix::io::retry_on_intr(|| rustix::fs::statvfs(path))?;
    stat.f_bavail
        .checked_mul(stat.f_frsize)
        .ok_or_else(|| std::io::Error::other("available space overflow"))
}

pub mod account;
pub mod apfs;
pub mod backend;
pub mod barriers;
pub mod budget;
pub mod error;
pub mod lockfile;
pub mod mounts;
pub mod ntfs;
pub mod path;
pub mod process;
pub mod rooted;
pub mod wait_limit;

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "test-directory-sync"
))]
#[doc(hidden)]
pub mod directory_sync_test;

#[cfg(feature = "test-dt-unknown")]
#[doc(hidden)]
pub mod dt_unknown_test;

#[cfg(feature = "test-dt-unknown")]
pub(crate) fn rewrite_listing(mut entries: Vec<DirEntryInfo>) -> Vec<DirEntryInfo> {
    dt_unknown_test::apply_listing(&mut entries);
    entries
}

#[cfg(not(feature = "test-dt-unknown"))]
#[inline(always)]
pub(crate) fn rewrite_listing(entries: Vec<DirEntryInfo>) -> Vec<DirEntryInfo> {
    entries
}

/// Flush a held regular file through the platform's durability barrier.
/// Rust's `sync_all` uses `F_FULLFSYNC` on macOS.
pub fn sync_regular_file(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(all(target_os = "macos", feature = "test-directory-sync"))]
    directory_sync_test::before_file_sync(file)?;
    barriers::file();
    file.sync_all()
}

pub(crate) fn write_file_at(
    file: &mut std::fs::File,
    bytes: &[u8],
    _rel: &str,
) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        feature = "test-directory-sync"
    ))]
    if directory_sync_test::take_write_fault(_rel, directory_sync_test::WritePhase::Write) {
        file.write_all(&bytes[..bytes.len() / 2])?;
        return Err(std::io::Error::from_raw_os_error(5));
    }
    file.write_all(bytes)
}

pub(crate) fn sync_file_at(file: &std::fs::File, _rel: &str) -> std::io::Result<()> {
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        feature = "test-directory-sync"
    ))]
    if directory_sync_test::take_write_fault(_rel, directory_sync_test::WritePhase::FileSync) {
        return Err(std::io::Error::from_raw_os_error(5));
    }
    sync_regular_file(file)
}

pub(crate) fn sync_parent_at(dir: &impl backend::DirHandle, _rel: &str) -> std::io::Result<bool> {
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        feature = "test-directory-sync"
    ))]
    if directory_sync_test::take_write_fault(_rel, directory_sync_test::WritePhase::ParentSync) {
        return Err(std::io::Error::from_raw_os_error(5));
    }
    dir.sync_dir()
}

/// Whether a failed flush of a file through a READ handle means only that this
/// filesystem will not flush through a read handle, so retrying through a
/// write handle on the same file is sound.
///
/// - Unix: `EBADF` (some filesystems, e.g. older NFS/CIFS clients and FUSE
///   servers, refuse `fsync` on an `O_RDONLY` descriptor) and `EINVAL` (the
///   descriptor does not support synchronization). Nothing else: `EIO`,
///   `ENOSPC`, `EDQUOT` and their kin are writeback errors, which Linux
///   reports ONCE per open file description (`errseq_t`), so a fresh
///   descriptor's `fsync` can succeed and hide data that never reached the
///   disk. `EROFS` and everything unknown also fail closed.
/// - Windows: `ERROR_ACCESS_DENIED` (`FlushFileBuffers` needs write access).
pub fn fsync_needs_write_handle(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        use rustix::io::Errno;
        let code = error.raw_os_error();
        code == Some(Errno::BADF.raw_os_error()) || code == Some(Errno::INVAL.raw_os_error())
    }
    #[cfg(windows)]
    {
        const ERROR_ACCESS_DENIED: i32 = 5;
        error.raw_os_error() == Some(ERROR_ACCESS_DENIED)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

#[cfg(unix)]
pub use backend::open_directory_nofollow;
pub use backend::{
    file_id, open_regular_nofollow, DirEntryInfo, DirSemanticsProbe, EntryKind, EntryMeta, FileId,
    HandleIdentity, NameSemantics, ReplaceProbe, SharingConflict, SpecialKind, StatFacts,
    SyncVerified, Unlinked, WorkspaceRefusal,
};
pub use budget::ByteBudget;
pub use path::{
    lexical_resolve, relative_posix_prefix, validate_child_name, validate_rel_path,
    MAX_PATH_COMPONENTS,
};
pub use rooted::{
    is_removal_marker_name, parse_removal_marker_name, ChildName, ContentExpectation, Existing,
    ExistingGuard, FileObservation, FreshDir, FreshTree, LockOpen, PublishOptions, PublishOutcome,
    RemovalWitness, RootedDir, StagedPublication, StagedRemoval, StreamOutcome, SymlinkOutcome,
    WriteStagingCheck, WriteStagingPhase, MODE_MASK,
};

/// Whether this platform's production backend ([`PlatformRootedDir`]) makes
/// a whole filesystem durable in one call ([`RootedDir::sync_filesystem`],
/// `syncfs` on Linux). Where it does not, a writer that must be durable
/// before it says so (a restore recording `complete`) syncs every file it
/// writes before the rename that publishes it (`FlushFileBuffers` on
/// Windows) and every directory it wrote into.
pub const FILESYSTEM_SYNC_AVAILABLE: bool = cfg!(target_os = "linux");

/// Whether an unprivileged process can mount a filesystem over a directory
/// it owns (macOS: `hdiutil attach -mountpoint`, any disk image or FUSE
/// volume). Where it can, a mount may appear inside a tree (or a store)
/// between a walk's listing and its reads or writes, so EVERY rooted
/// authority there refuses to cross a mount in every open
/// ([`RootedDir::refuse_mount_crossing`] is on from [`RootedDir::open`], and
/// child roots inherit it). On
/// Linux minting a mount needs privilege the threat model does not grant
/// (docs/FS-THREAT-MODEL.md), and Windows mount points are reparse points
/// the backend never enters.
pub const UNPRIVILEGED_MOUNTS: bool = cfg!(target_os = "macos");

/// [`NameSemantics`] of the directory at `path`: this platform's, plus what
/// the filesystem holding it says. A directory that cannot be opened is
/// judged by the strictest rules (fail closed).
pub fn name_semantics_at(path: &std::path::Path) -> NameSemantics {
    match PlatformRootedDir::open(path) {
        Ok(root) => root.name_semantics().or(NameSemantics::PLATFORM),
        Err(_) => NameSemantics::STRICTEST,
    }
}

/// The descriptor backend (rustix `*at` syscalls): the
/// production backend on Linux and macOS. On macOS the CLI runs only the
/// verbs its safety case covers so far (`checkpoint-cli`'s `platform_scope`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub type StdRootedDir = RootedDir<backend::std_impl::StdDir>;

/// The cap-std comparison backend, available on Linux with `cap-comparison`.
#[cfg(all(target_os = "linux", feature = "cap-comparison"))]
pub type CapRootedDir = RootedDir<backend::cap_impl::CapDir>;

/// The Windows process probe (`OpenProcess` / `GetProcessTimes`), for the
/// store lock's liveness check. It lives in the Windows backend.
#[cfg(windows)]
pub use backend::windows_impl::{
    directory_changeable_by as windows_directory_changeable_by,
    directory_shared_with as windows_directory_shared_with, file_links as windows_file_links,
    is_volume_root as windows_is_volume_root,
    no_bind_link_on_the_way as windows_no_bind_link_on_the_way,
    owner_is_mine as windows_owner_is_mine, process_probe as windows_process_probe,
    system_folders as windows_system_folders, volume_facts as windows_volume_facts,
    windows_boot_id, windows_boot_time, windows_boot_time_ms, windows_machine_guid,
    windows_uptime_ms, workspace_admission as windows_workspace_admission, AdoptionSurvey, HeldAs,
    Holder, HolderAnswer, HolderOptions, Newest, NewestWrite, NtfsFacts, OpenCheck, ProcessProbe,
    RemovalCheck, Sampled, SystemFolders, TreeChanges, TreeSurvey, Unadmitted, Unanswered,
    UsnJournal, VolumeFacts, STREAM_MARKS,
};

/// `ws run` on Windows: a command in a job object of its own, and the
/// console events its runner holds (DESIGN §6).
#[cfg(windows)]
pub mod windows_job {
    pub use crate::backend::windows_impl::{
        command_line, console_interrupts, hold_console_events, process_names, spawn_in_job,
        ConsoleEvent, ConsoleEvents, JobChild, OnConsoleEvent,
    };
}

/// The Windows handle-relative backend (`windows-sys`; the U2 unsafe module).
#[cfg(windows)]
pub type WinRootedDir = RootedDir<backend::windows_impl::WinDir>;

/// THE SELECTED PRODUCTION ROOT for this platform: every downstream crate holds THIS alias, so the workspace
/// compiles on all three OS targets while runtime authority stays platform-
/// honest.
///
/// - linux and macOS: the descriptor (`openat`) backend ([`StdRootedDir`])
/// - windows: the Win32 no-reparse handle backend (`WinRootedDir`)
/// - any other unix: the fail-closed fallback — compiles everywhere,
///   refuses every operation at runtime with `fs/platform-unavailable`
///   until a certified backend lands (which needs evidence, never an assumption).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub type PlatformRootedDir = StdRootedDir;
#[cfg(windows)]
pub type PlatformRootedDir = WinRootedDir;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub type PlatformRootedDir = RootedDir<backend::unavailable_impl::UnavailableDir>;

/// The selected inner `DirHandle` backend type (for generic authorities
/// parameterized on the backend itself rather than the rooted wrapper).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub type PlatformDir = backend::std_impl::StdDir;
#[cfg(windows)]
pub type PlatformDir = backend::windows_impl::WinDir;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub type PlatformDir = backend::unavailable_impl::UnavailableDir;

/// Ask the kernel to start writing `file`'s dirty pages back now, without
/// waiting (`posix_fadvise(DONTNEED)`, which on Linux begins writeback of
/// the range); a later `sync_data` then waits for less. Best effort: an
/// error, or a platform without it, changes nothing but speed.
pub fn start_writeback(file: &std::fs::File) {
    #[cfg(target_os = "linux")]
    {
        let _ = rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = file;
}

#[cfg(test)]
mod fsync_classification_tests {
    use super::fsync_needs_write_handle;
    use std::io;

    #[test]
    fn only_read_handle_refusals_retry_through_a_write_handle() {
        #[cfg(unix)]
        {
            use rustix::io::Errno;
            for retry in [Errno::BADF, Errno::INVAL].map(Errno::raw_os_error) {
                assert!(
                    fsync_needs_write_handle(&io::Error::from_raw_os_error(retry)),
                    "errno {retry}"
                );
            }
            for fail_closed in [
                Errno::IO,
                Errno::NOSPC,
                Errno::DQUOT,
                Errno::ROFS,
                Errno::PERM,
                Errno::ACCESS,
                Errno::INTR,
                Errno::NOTSUP,
            ]
            .map(Errno::raw_os_error)
            {
                assert!(
                    !fsync_needs_write_handle(&io::Error::from_raw_os_error(fail_closed)),
                    "errno {fail_closed} must fail closed"
                );
            }
        }
        #[cfg(windows)]
        {
            assert!(fsync_needs_write_handle(&io::Error::from_raw_os_error(5)));
            // ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL, ERROR_WRITE_PROTECT,
            // ERROR_CRC.
            for fail_closed in [39, 112, 19, 23] {
                assert!(!fsync_needs_write_handle(&io::Error::from_raw_os_error(
                    fail_closed
                )));
            }
        }
        // A synthesized error with no OS code never retries.
        assert!(!fsync_needs_write_handle(&io::Error::other("synthetic")));
        assert!(!fsync_needs_write_handle(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }
}

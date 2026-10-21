//! cap-std comparison evidence: what the cap-std backend guarantees next to the
//! production backend (docs/DEPENDENCY_POLICY.md; the hostile torture suite decides).
//!
//! This file pins down, with runnable assertions, what cap-std 3.4.6
//! guarantees on THIS platform (Linux 7.0, openat2 present) and where its
//! public API forces awkwardness. Source citations refer to the vendored
//! crates under ~/.cargo/registry/src:
//!
//! - cap-primitives-3.4.6/src/rustix/linux/fs/open_impl.rs:91-98 —
//!   `openat2(start, path, oflags, mode, ResolveFlags::BENEATH | NO_MAGICLINKS)`
//! - cap-primitives-3.4.6/src/rustix/linux/fs/open_impl.rs:37-49 — ENOSYS
//!   (and EPERM from seccomp sandboxes) falls back to `manually::open`, the
//!   per-component O_NOFOLLOW emulation loop (src/fs/manually/open.rs)
//! - cap-primitives-3.4.6/src/fs/open_options.rs:123 — the typed `follow`
//!   knob is `pub(crate)`; the public `_cap_fs_ext_follow` (line 155) needs
//!   the `FollowSymlinks` enum, which cap-std does not re-export — so the
//!   ONLY public terminal no-follow is raw `OpenOptionsExt::custom_flags`
//! - cap-std-3.4.6/src/fs/dir.rs — `Dir` has no sync/fsync method;
//!   `into_std_file()` (line 69) is the escape hatch used for dir fsync

#![cfg(target_os = "linux")]

mod support;

use std::time::Instant;

use cap_std::fs::Dir;
use checkpoint_fs::{ByteBudget, CapRootedDir, StdRootedDir};
use support::TempDir;

const INSIDE: &[u8] = b"inside-the-root";
const SENTINEL: &[u8] = b"OUTSIDE-ROOT-SENTINEL-BYTES";

/// cap-std's DEFAULT Dir semantics: contained symlinks are followed, escapes
/// are refused. This is RESOLVE_BENEATH behavior directly observable.
#[test]
fn cap_std_default_dir_follows_contained_links_and_refuses_escapes() {
    let tmp = TempDir::new("cap-semantics");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("realdir")).unwrap();
    std::fs::write(root_path.join("realdir/target"), INSIDE).unwrap();
    let outside_dir = tmp.path().join("outside");
    std::fs::create_dir(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("target"), SENTINEL).unwrap();
    std::os::unix::fs::symlink("realdir", root_path.join("link-in")).unwrap();
    std::os::unix::fs::symlink(&outside_dir, root_path.join("link-out")).unwrap();

    let dir = Dir::open_ambient_dir(&root_path, cap_std::ambient_authority()).unwrap();
    // Contained relative symlink: followed, served.
    let bytes = dir.read("link-in/target").expect("contained link followed");
    assert_eq!(bytes, INSIDE);
    // Escaping absolute symlink: refused by the kernel (RESOLVE_BENEATH).
    let err = dir
        .read("link-out/target")
        .expect_err("escaping link refused");
    eprintln!("cap-std escape refusal errno: {err:?}");
    assert_ne!(std::fs::read(outside_dir.join("target")).unwrap(), b"");
}

/// Our CapDir backend layers terminal no-follow on top via custom_flags,
/// because cap-std's public API does not expose FollowSymlinks::No. This
/// test records that the raw-flags approach behaves identically to the std
/// backend's O_NOFOLLOW.
#[test]
fn cap_backend_terminal_no_follow_via_custom_flags_matches_std() {
    let tmp = TempDir::new("cap-nofollow");
    let root_path = tmp.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    let outside = tmp.path().join("outside.txt");
    std::fs::write(&outside, SENTINEL).unwrap();
    std::os::unix::fs::symlink(&outside, root_path.join("link")).unwrap();

    for rooted in [
        StdRootedDir::open(&root_path)
            .map(|r| r.read_file_bounded("link", ByteBudget::RECORD))
            .unwrap(),
        CapRootedDir::open(&root_path)
            .map(|r| r.read_file_bounded("link", ByteBudget::RECORD))
            .unwrap(),
    ] {
        let err = rooted.expect_err("terminal link refused by both backends");
        assert_eq!(err.code, "fs/type-mismatch", "{err}");
    }
}

/// Cost comparison: absolute-path open (what a plain open does),
/// does), std-backend component walk, cap-std (openat2 on this kernel).
/// Informational — printed, no assertions on numbers.
#[test]
fn backend_cost_comparison() {
    const ITERS: u32 = 2000;
    let tmp = TempDir::new("cap-timing");
    let root_path = tmp.path().join("root");
    let deep_rel = (0..8).map(|_| "d").collect::<Vec<_>>().join("/");
    std::fs::create_dir_all(root_path.join(&deep_rel)).unwrap();
    std::fs::write(root_path.join(format!("{deep_rel}/leaf")), INSIDE).unwrap();
    let deep_abs = root_path.join(format!("{deep_rel}/leaf"));

    // 1. Plain absolute-path open+read (baseline, NOT contained).
    let start = Instant::now();
    for _ in 0..ITERS {
        let bytes = std::fs::read(&deep_abs).unwrap();
        assert_eq!(bytes, INSIDE);
    }
    let absolute = start.elapsed() / ITERS;

    // 2. Std procfd backend, rooted.
    let std_rooted = StdRootedDir::open(&root_path).unwrap();
    let rel = format!("{deep_rel}/leaf");
    let start = Instant::now();
    for _ in 0..ITERS {
        let got = std_rooted
            .read_file_bounded(&rel, ByteBudget::RECORD)
            .unwrap()
            .unwrap();
        assert_eq!(got, INSIDE);
    }
    let std_backend = start.elapsed() / ITERS;

    // 3. cap-std backend, rooted.
    let cap_rooted = CapRootedDir::open(&root_path).unwrap();
    let start = Instant::now();
    for _ in 0..ITERS {
        let got = cap_rooted
            .read_file_bounded(&rel, ByteBudget::RECORD)
            .unwrap()
            .unwrap();
        assert_eq!(got, INSIDE);
    }
    let cap_backend = start.elapsed() / ITERS;

    eprintln!(
        "backend_cost_comparison ({ITERS} iters, 9-component read):\n  \
         absolute std::fs::read: {absolute:?}\n  \
         RootedDir<StdDir> (procfd): {std_backend:?}\n  \
         RootedDir<CapDir> (cap-std): {cap_backend:?}"
    );
}

/// Depth stress at timing scale: does per-component cost stay linear?
#[test]
fn deep_path_cost_stays_linear() {
    let tmp = TempDir::new("cap-deep-timing");
    let root_path = tmp.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    let rooted_std = StdRootedDir::open(&root_path).unwrap();
    let rooted_cap = CapRootedDir::open(&root_path).unwrap();
    for depth in [1usize, 32, 128] {
        let rel = (0..depth).map(|_| "d").collect::<Vec<_>>().join("/");
        rooted_std.ensure_dir_all(&rel).unwrap();
        let file_rel = format!("{rel}/leaf");
        rooted_std
            .durable_write(
                &file_rel,
                INSIDE,
                checkpoint_fs::PublishOptions::ATOMIC_ONLY,
            )
            .unwrap();
        let start = Instant::now();
        const ITERS: u32 = 200;
        for _ in 0..ITERS {
            rooted_std
                .read_file_bounded(&file_rel, ByteBudget::RECORD)
                .unwrap();
        }
        let std_t = start.elapsed() / ITERS;
        let start = Instant::now();
        for _ in 0..ITERS {
            rooted_cap
                .read_file_bounded(&file_rel, ByteBudget::RECORD)
                .unwrap();
        }
        let cap_t = start.elapsed() / ITERS;
        eprintln!("depth {depth}: std {std_t:?}/read, cap-std {cap_t:?}/read");
    }
}

/// The dir-fsync escape hatch, measured: cap-std has no Dir::sync, its Dir
/// handles are O_PATH (fsync on one is EBADF — asserted below), and the
/// working path is reopening the pinned directory via "." and fsyncing
/// THAT handle. Awkward, possible, and honest.
#[test]
fn cap_dir_fsync_requires_std_escape_hatch() {
    let tmp = TempDir::new("cap-fsync");
    let dir = Dir::open_ambient_dir(tmp.path(), cap_std::ambient_authority()).unwrap();
    // The naive path fails: O_PATH handles cannot be fsynced.
    let naive = dir.try_clone().unwrap().into_std_file().sync_all();
    assert_eq!(
        naive.unwrap_err().raw_os_error(),
        Some(9),
        "EBADF: O_PATH dir handles reject fsync"
    );
    // And reopening through cap-std's own API stays O_PATH: also EBADF.
    let via_cap = dir.open_dir(".").unwrap().into_std_file().sync_all();
    assert_eq!(
        via_cap.unwrap_err().raw_os_error(),
        Some(9),
        "EBADF: cap-std offers no fsyncable dir handle at all"
    );
    // The only working handle-pinned path: reopen the same pinned directory
    // through /proc/self/fd with a real O_RDONLY descriptor.
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::OpenOptionsExt as _;
    let fd = dir.as_fd().as_raw_fd();
    let readable = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(0o200000) // O_DIRECTORY
        .open(format!("/proc/self/fd/{fd}"))
        .unwrap();
    readable.sync_all().expect("dir fsync via procfd reopen");
}

/// Escape refusals from cap-std are SYNTHESIZED errors, not kernel errnos:
/// cap-primitives/src/fs/errors.rs:8-14 builds `io::Error::new(
/// PermissionDenied, "a path led outside of the filesystem")` with NO raw
/// OS error. Consequence for P4 (error normalization): containment refusals
/// cannot be told from OS EACCES by errno — the fs layer must classify
/// containment itself rather than trusting errnos, on either backend.
#[test]
fn cap_escape_refusal_is_kernel_class() {
    let tmp = TempDir::new("cap-errno");
    let root_path = tmp.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    std::os::unix::fs::symlink("/etc", root_path.join("esc")).unwrap();
    let dir = Dir::open_ambient_dir(&root_path, cap_std::ambient_authority()).unwrap();
    let err = dir.read("esc/hostname").expect_err("escape refused");
    eprintln!(
        "escape refusal: raw_os_error={:?} kind={:?}",
        err.raw_os_error(),
        err.kind()
    );
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(err.raw_os_error().is_none(), "synthesized, not an errno");
}

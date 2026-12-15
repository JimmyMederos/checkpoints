//! Windows execution leg for the `windows-sys` containment backend
//! (the Windows backend is meant to be EXECUTED, not just compiled; the CI
//! `test-windows` job runs it).
//!
//! The same laws as the Linux torture/link-mode suites, adapted to the
//! win32 surface (FS-THREAT-MODEL §5 P2, A3/A5/A7; C2/C3/C5/C8; R2/R5):
//!
//! - every lookup is handle-relative and no-follow: a symlink/junction at
//!   ANY component — terminal or parent — is a typed refusal, never a
//!   traversal (asserted with an outside sentinel that must stay untouched);
//! - link targets may point anywhere (A5): stored verbatim, never followed;
//! - chmod maps to the read-only attribute through a no-follow handle and
//!   never touches a link's target;
//! - durable publication works; `dir_synced` is `true` on NTFS, where the
//!   directory is flushed through a write handle (B9), and honest elsewhere (R5);
//! - absent is an answer (C8); hostile path strings refuse before any
//!   syscall (C5).
//!
//! Symlink creation on stock Windows requires privilege or developer mode
//! (a platform limit).
//! Where a planted link cannot be created this suite prints a LOUD skip
//! line and still runs the whole non-link subset — the transcript records
//! exactly which legs executed. A skip is never silent and never a pass.

#![cfg(windows)]
// `set_readonly(false)` warns about Unix world-writability; this file is Windows-only.
#![allow(clippy::permissions_set_readonly_false)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use checkpoint_fs::{ByteBudget, EntryKind, PublishOptions, SymlinkOutcome, WinRootedDir};

mod support;
use support::TempDir;

#[path = "windows_leg/bind_links.rs"]
mod bind_links;
#[path = "windows_leg/containment.rs"]
mod containment;
#[path = "windows_leg/groundwork.rs"]
mod groundwork;
#[path = "windows_leg/names.rs"]
mod names;
#[path = "windows_leg/parent_acl.rs"]
mod parent_acl;
#[path = "windows_leg/private_dir.rs"]
mod private_dir;
#[path = "windows_leg/sharing.rs"]
mod sharing;
#[path = "windows_leg/short_names.rs"]
mod short_names;
/// Create a fixture symlink, or report the win32 privilege limit LOUDLY.
/// Returns false only when the OS refused for privilege reasons; any other
/// failure panics (a broken fixture is a broken test, not a skip).
fn plant_link(target: &std::path::Path, link: &std::path::Path) -> bool {
    match std::os::windows::fs::symlink_file(target, link) {
        Ok(()) => true,
        Err(e) if e.raw_os_error() == Some(1314) => {
            eprintln!(
                "SKIP-LOUD: ERROR_PRIVILEGE_NOT_HELD — symlink fixtures unavailable on this \
                 machine (no developer mode / SeCreateSymbolicLinkPrivilege); link legs skipped, \
                 every non-link leg still executed"
            );
            false
        }
        Err(e) => panic!("fixture symlink failed for {link:?}: {e:?}"),
    }
}

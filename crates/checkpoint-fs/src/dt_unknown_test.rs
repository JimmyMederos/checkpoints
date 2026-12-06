//! Test-only simulation of filesystems that emit `DT_UNKNOWN`
//! (`EntryKind::Unknown`) from directory listings (e.g. XFS `ftype=0`, some
//! NFS and FUSE mounts), plus observation and fault injection of no-follow
//! metadata calls.
//!
//! Scoped per-thread via `thread_local!` with RAII guards so parallel test
//! threads never interfere with each other and a panicking test restores its
//! previous state cleanly.

use std::cell::RefCell;
use std::io;
use std::sync::Arc;

use crate::backend::{DirEntryInfo, EntryKind};

type MetaHook = Arc<dyn Fn(&str) -> io::Result<()>>;

#[derive(Default)]
struct State {
    force_unknown: bool,
    meta_hooks: Vec<MetaHook>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// While alive on the current thread, every `RootedDir` directory listing
/// rewrites its entries' `kind` to [`EntryKind::Unknown`].
#[must_use]
pub struct ForceUnknownGuard {
    previous: bool,
}

impl Drop for ForceUnknownGuard {
    fn drop(&mut self) {
        STATE.with(|cell| {
            cell.borrow_mut().force_unknown = self.previous;
        });
    }
}

/// Rewrite every `RootedDir` directory listing on the current thread to report
/// [`EntryKind::Unknown`], simulating a `DT_UNKNOWN` filesystem.
pub fn force_unknown_entries() -> ForceUnknownGuard {
    let previous = STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        let prev = state.force_unknown;
        state.force_unknown = true;
        prev
    });
    ForceUnknownGuard { previous }
}

/// While alive on the current thread, every `RootedDir::metadata` and
/// `RootedDir::walk_metadata` call invokes the registered hook with `rel`
/// before calling the backend; returning `Err` simulates a metadata failure.
#[must_use]
pub struct MetadataHookGuard {
    hook: MetaHook,
}

impl Drop for MetadataHookGuard {
    fn drop(&mut self) {
        STATE.with(|cell| {
            cell.borrow_mut()
                .meta_hooks
                .retain(|h| !Arc::ptr_eq(h, &self.hook));
        });
    }
}

/// Observe or fault-inject `RootedDir::metadata` / `walk_metadata` on the
/// current thread.
pub fn on_metadata(hook: impl Fn(&str) -> io::Result<()> + 'static) -> MetadataHookGuard {
    let hook: MetaHook = Arc::new(hook);
    STATE.with(|cell| {
        cell.borrow_mut().meta_hooks.push(Arc::clone(&hook));
    });
    MetadataHookGuard { hook }
}

pub(crate) fn apply_listing(entries: &mut [DirEntryInfo]) {
    let force = STATE.with(|cell| cell.borrow().force_unknown);
    if force {
        for entry in entries {
            entry.kind = EntryKind::Unknown;
        }
    }
}

pub(crate) fn before_metadata(rel: &str) -> io::Result<()> {
    let hooks = STATE.with(|cell| cell.borrow().meta_hooks.clone());
    for hook in hooks {
        hook(rel)?;
    }
    Ok(())
}

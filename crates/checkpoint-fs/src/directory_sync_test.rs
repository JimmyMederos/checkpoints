//! Test-only observation of directory opens and fault injection at fsync.

use std::ffi::OsStr;
use std::io;
use std::sync::{Arc, Mutex};

use crate::{backend::DirHandle, HandleIdentity};

type Hook = Arc<dyn Fn(HandleIdentity) -> io::Result<()> + Send + Sync>;
static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

#[must_use]
pub struct SyncHook(Hook);

impl Drop for SyncHook {
    fn drop(&mut self) {
        HOOKS
            .lock()
            .unwrap()
            .retain(|hook| !Arc::ptr_eq(hook, &self.0));
    }
}

/// Observe attempts on real handles, including from publication workers.
/// An error simulates a failed fsync for that directory. Tests select their
/// own identities to avoid affecting parallel fixtures.
pub fn observe(
    hook: impl Fn(HandleIdentity) -> io::Result<()> + Send + Sync + 'static,
) -> SyncHook {
    let hook: Hook = Arc::new(hook);
    HOOKS.lock().unwrap().push(Arc::clone(&hook));
    SyncHook(hook)
}

pub(crate) fn before_sync(dir: &impl DirHandle) -> io::Result<()> {
    let hooks = HOOKS.lock().unwrap().clone();
    if !hooks.is_empty() {
        let identity = dir.identity()?;
        for hook in hooks {
            hook(identity)?;
        }
    }
    Ok(())
}

type OpenProbe = Arc<dyn Fn(HandleIdentity, &OsStr) + Send + Sync>;
static OPEN_PROBES: Mutex<Vec<OpenProbe>> = Mutex::new(Vec::new());

#[must_use]
pub struct OpenHook(OpenProbe);

impl Drop for OpenHook {
    fn drop(&mut self) {
        OPEN_PROBES
            .lock()
            .unwrap()
            .retain(|probe| !Arc::ptr_eq(probe, &self.0));
    }
}

/// Observe attempts to acquire a child descriptor in the no-cross-mount
/// walk. A refusal before the open must never reach this probe.
pub fn observe_open(probe: impl Fn(HandleIdentity, &OsStr) + Send + Sync + 'static) -> OpenHook {
    let probe: OpenProbe = Arc::new(probe);
    OPEN_PROBES.lock().unwrap().push(Arc::clone(&probe));
    OpenHook(probe)
}

pub(crate) fn before_subdir_open(parent: HandleIdentity, name: &OsStr) {
    let probes = OPEN_PROBES.lock().unwrap().clone();
    for probe in probes {
        probe(parent, name);
    }
}

//! Test-only observation and fault injection at the held directory's fsync.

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

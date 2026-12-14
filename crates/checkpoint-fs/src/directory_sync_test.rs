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

type FileHook = Arc<dyn Fn(HandleIdentity, u32) -> io::Result<()> + Send + Sync>;
static FILE_HOOKS: Mutex<Vec<FileHook>> = Mutex::new(Vec::new());

#[must_use]
pub struct FileSyncHook(FileHook);

impl Drop for FileSyncHook {
    fn drop(&mut self) {
        FILE_HOOKS
            .lock()
            .unwrap()
            .retain(|hook| !Arc::ptr_eq(hook, &self.0));
    }
}

/// Observe the identity and current mode of the held file at its fsync.
pub fn observe_file(
    hook: impl Fn(HandleIdentity, u32) -> io::Result<()> + Send + Sync + 'static,
) -> FileSyncHook {
    let hook: FileHook = Arc::new(hook);
    FILE_HOOKS.lock().unwrap().push(Arc::clone(&hook));
    FileSyncHook(hook)
}

#[cfg(target_os = "macos")]
pub(crate) fn before_file_sync(file: &std::fs::File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let hooks = FILE_HOOKS.lock().unwrap().clone();
    if !hooks.is_empty() {
        let metadata = file.metadata()?;
        let identity = HandleIdentity {
            device: metadata.dev(),
            inode: u128::from(metadata.ino()),
        };
        for hook in hooks {
            hook(identity, metadata.mode())?;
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

#[cfg(target_os = "macos")]
pub(crate) fn before_subdir_open(parent: HandleIdentity, name: &OsStr) {
    let probes = OPEN_PROBES.lock().unwrap().clone();
    for probe in probes {
        probe(parent, name);
    }
}

/// A publication operation that can be faulted by destination name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WritePhase {
    Write,
    FileSync,
    ParentSync,
}

thread_local! {
    static WRITE_FAULT: std::cell::Cell<Option<(&'static str, WritePhase)>> =
        const { std::cell::Cell::new(None) };
}

/// Inject one EIO in this thread. A write fault writes a prefix first.
pub fn with_write_fault<T>(rel: &'static str, phase: WritePhase, run: impl FnOnce() -> T) -> T {
    struct Reset(Option<(&'static str, WritePhase)>);
    impl Drop for Reset {
        fn drop(&mut self) {
            WRITE_FAULT.set(self.0);
        }
    }
    let _reset = Reset(WRITE_FAULT.replace(Some((rel, phase))));
    let result = run();
    assert!(
        WRITE_FAULT.get().is_none(),
        "publication fault did not fire"
    );
    result
}

pub(crate) fn take_write_fault(rel: &str, phase: WritePhase) -> bool {
    if WRITE_FAULT.get() == Some((rel, phase)) {
        WRITE_FAULT.set(None);
        true
    } else {
        false
    }
}

//! Held or explicitly store-relative restore control access.

use std::path::PathBuf;

use checkpoint_format::CheckpointError;
use checkpoint_fs::PlatformRootedDir;

use crate::describe::{inspect_intent_at, inspect_intent_no_follow, RestoreInspection};

#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
pub enum RestoreControl<'a> {
    /// The directory in which the restore guard was taken.
    Held(&'a PlatformRootedDir),
    /// Direct executor access rooted at the held store. `relative` is a
    /// validated store-internal path, independent of any display spelling.
    StoreRelative {
        store: &'a PlatformRootedDir,
        relative: &'a str,
    },
}

#[cfg(not(target_os = "macos"))]
pub type RestoreControl<'a> = &'a PlatformRootedDir;

/// Executor inputs beyond the plan.
pub struct ExecuteArgs<'a> {
    /// The control directory's display name. A macOS execution uses the
    /// handle or relative path in `control` for all effects.
    pub control_dir: PathBuf,
    /// Restore-guard directory or an explicit path below a held store.
    /// Guard holders pass the exact directory they locked (HAZARDS R19).
    /// A Windows or Linux run without a guard uses `control_dir` directly.
    /// A preview without a handle reads the named parent's direct child.
    pub control: Option<RestoreControl<'a>>,
    /// Read the current intent and measure the plan without filesystem effects.
    pub dry_run: bool,
}

impl<'a> ExecuteArgs<'a> {
    /// Execute through the directory in which the caller holds the restore guard.
    pub fn held(control_dir: PathBuf, control: &'a PlatformRootedDir) -> Self {
        #[cfg(target_os = "macos")]
        let control = RestoreControl::Held(control);
        Self {
            control_dir,
            control: Some(control),
            dry_run: false,
        }
    }

    /// Name a control directory beneath a store the caller already holds.
    #[cfg(target_os = "macos")]
    pub fn in_store(
        store: &'a PlatformRootedDir,
        relative: &'a str,
        control_dir: PathBuf,
        dry_run: bool,
    ) -> Self {
        Self {
            control_dir,
            control: Some(RestoreControl::StoreRelative { store, relative }),
            dry_run,
        }
    }

    pub(super) fn held_control(&self) -> Option<&'a PlatformRootedDir> {
        #[cfg(target_os = "macos")]
        return match self.control {
            Some(RestoreControl::Held(control)) => Some(control),
            _ => None,
        };
        #[cfg(not(target_os = "macos"))]
        self.control
    }

    pub(super) fn inspect(&self) -> std::io::Result<RestoreInspection> {
        if let Some(control) = self.held_control() {
            return inspect_intent_at(control);
        }
        #[cfg(target_os = "macos")]
        if let Some(RestoreControl::StoreRelative { store, relative }) = self.control {
            return crate::describe::inspect_control_at(store, relative);
        }
        inspect_intent_no_follow(&self.control_dir)
    }

    pub(super) fn open(&self) -> Result<PlatformRootedDir, CheckpointError> {
        #[cfg(target_os = "macos")]
        {
            let Some(RestoreControl::StoreRelative { store, relative }) = self.control else {
                return Err(missing_control());
            };
            crate::describe::open_control_at(store, relative)
                .map_err(crate::describe::intent_record_failed)
        }
        #[cfg(not(target_os = "macos"))]
        crate::describe::open_control_dir(&self.control_dir)
    }
}

#[cfg(target_os = "macos")]
pub(super) fn missing_control() -> CheckpointError {
    super::refuse(
        "restore/no-control-dir",
        "restore needs a held control directory or a control path relative to the held store root",
        checkpoint_format::JsonObject::new(),
    )
}

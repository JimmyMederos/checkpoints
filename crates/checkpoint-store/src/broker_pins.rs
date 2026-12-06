//! Fail-closed admission for the broker pin registry.
//!
//! The broker prototype that wrote these pins is not on main (it is archived
//! at tag `archive/prototypes-2026-11-02` in the private archive), but a store touched by one of its builds may
//! still carry them. Every build on main detects that state and refuses GC:
//! collecting without honouring the pins could delete content they retain.
//! Keep this detection even though nothing here writes pins.
//!
//! The stamped store config and mandatory registry are two independent
//! presence witnesses. Neither a missing registry nor a removed config marker
//! turns a managed store into an ordinary store. Removing *both* is outside
//! this in-store detection boundary.

use std::collections::BTreeSet;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, StoreConfig};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::Root;

pub const CONFIG_KEY: &str = "broker_pins";
pub const REGISTRY_FILE: &str = "broker-pins.json";

#[derive(Default, PartialEq)]
pub(crate) struct PinSnapshot {
    pub roots: Vec<Root>,
    pub checkpoint_ids: BTreeSet<String>,
    pub registry_integrity: Option<String>,
}

pub(crate) fn pin_error(message: impl Into<String>) -> CheckpointError {
    refusal("broker/pins-unavailable", message, JsonObject::new())
}

/// Presence checks run in every build; no build on main has a broker
/// implementation that could assess the pins.
pub(crate) fn requires_registry(
    authority: &PlatformRootedDir,
    config: &StoreConfig,
) -> Result<bool, CheckpointError> {
    let marker = config.value().contains_key(CONFIG_KEY);
    let registry = authority.metadata(REGISTRY_FILE)?.is_some();
    if marker != registry {
        return Err(pin_error(
            "broker config marker and mandatory pin registry disagree; refusing collection",
        ));
    }
    Ok(marker)
}

/// The pins GC must honour: none for an ordinary store, and a refusal for a
/// store that requires the registry (this build cannot read it). A read-only
/// preview compares pre/post snapshots and refuses a changed registry.
pub(crate) fn gc_snapshot(
    root: &std::path::Path,
    authority: &PlatformRootedDir,
    config: &StoreConfig,
) -> Result<PinSnapshot, CheckpointError> {
    if !requires_registry(authority, config)? {
        return Ok(PinSnapshot::default());
    }
    let _ = root;
    Err(pin_error(
        "this build cannot assess required broker pins; refusing collection",
    ))
}

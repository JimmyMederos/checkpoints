//! Fail-closed admission for the unshipped broker pin registry.
//!
//! The stamped store config and mandatory registry are two independent
//! presence witnesses. Neither a missing registry nor a removed config marker
//! turns a managed store into an ordinary store. Removing *both* is outside
//! this in-store detection boundary: the separate-principal coordinator must
//! retain its enrolled instance identity and open the expected managed store.
//! No old-store conversion or schema-major allocation is supplied here.

use std::collections::BTreeSet;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, StoreConfig};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::Root;

pub const CONFIG_KEY: &str = "broker_pins";
pub const REGISTRY_FILE: &str = "broker-pins.json";

#[cfg(feature = "broker-prototype")]
mod managed;
#[cfg(all(feature = "broker-prototype", target_os = "linux"))]
pub(crate) use managed::plan_digest;
#[cfg(feature = "broker-prototype")]
pub use managed::{linked_plan_digest, BrokerPins, PinGeneration, RetainedMembership};

#[derive(Default, PartialEq)]
pub(crate) struct PinSnapshot {
    pub roots: Vec<Root>,
    pub checkpoint_ids: BTreeSet<String>,
    pub registry_integrity: Option<String>,
}

pub(crate) fn pin_error(message: impl Into<String>) -> CheckpointError {
    refusal("broker/pins-unavailable", message, JsonObject::new())
}

/// Presence checks run even in builds that have no broker implementation.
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

/// The caller holds the store mutation lock when it uses these roots for
/// effects. A read-only preview compares complete pre/post registry snapshots
/// and refuses a changed registry; it does not mutate lock bookkeeping.
pub(crate) fn gc_snapshot(
    root: &std::path::Path,
    authority: &PlatformRootedDir,
    config: &StoreConfig,
) -> Result<PinSnapshot, CheckpointError> {
    if !requires_registry(authority, config)? {
        return Ok(PinSnapshot::default());
    }
    #[cfg(feature = "broker-prototype")]
    {
        managed::gc_snapshot(root, authority, config)
    }
    #[cfg(not(feature = "broker-prototype"))]
    {
        let _ = root;
        Err(pin_error(
            "this build cannot assess required broker pins; refusing collection",
        ))
    }
}

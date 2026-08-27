use checkpoint_format::config::{stamp_config, STORE_FILE, STORE_SCHEMA_VERSION};
use checkpoint_format::records::SCHEMA_VERSION;
use checkpoint_format::{canonical_bytes, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::ByteBudget;
use checkpoint_history::lanes::LaneRegistryReader;

use super::DEFAULT_SCRYPT_N;
use crate::publish::Publisher;
use crate::rand::{base64, random_bytes};
use crate::time::iso_ms_utc;

/// `needsBootstrap(found)` (`store.mjs:1401`): no config, no KDF salt block,
/// or a non-string `integrity` all require bootstrap work.
pub(super) fn needs_bootstrap(config: Option<&JsonObject>) -> bool {
    match config {
        None => true,
        Some(config) => {
            !config
                .get("settings")
                .and_then(JsonValue::as_object)
                .is_some_and(|settings| settings.contains_key("env_key_kdf"))
                || !matches!(config.get("integrity"), Some(JsonValue::Str(_)))
        }
    }
}

/// `writeConfig` (`store.mjs:61-74`): stamp, serialize canonically, durableWrite.
///
/// The durable write carries the store-config role's content expectation
/// (`sha256(bytes)` computed BEFORE staging), so a bootstrap/repair receipt
/// certifies the PROMOTED bytes at `store.json`, not merely a staged inode.
pub(super) fn write_config(
    publisher: &Publisher,
    config: &JsonObject,
) -> Result<JsonObject, CheckpointError> {
    let stamped = stamp_config(config)?;
    let bytes = canonical_bytes(&JsonValue::Object(stamped.clone()))?;
    crate::record::durable_write_via_tmp_verified(
        publisher,
        STORE_FILE,
        &bytes,
        ByteBudget::STORE_CONFIG,
    )?;
    Ok(stamped)
}

/// The fresh-config draft (`store.mjs:1482-1488`) plus the registry snapshot
/// the constructor passes as `lanes` (the CLI registers files/env/state,
/// `bin/checkpoint.mjs:213`; the read model lives in checkpoint-history).
pub(super) fn fresh_config(
    project_id: &str,
    root_id: &str,
    now_epoch_ms: u64,
) -> Result<JsonObject, CheckpointError> {
    Ok(JsonObject::from([
        ("schema_version", JsonValue::from(STORE_SCHEMA_VERSION)),
        ("record_schema_version", JsonValue::from(SCHEMA_VERSION)),
        ("project_id", JsonValue::from(project_id)),
        ("root_id", JsonValue::from(root_id)),
        (
            "created_at",
            JsonValue::from(iso_ms_utc(now_epoch_ms as i64)),
        ),
        (
            "settings",
            JsonValue::Object(JsonObject::from([(
                "env_key_kdf",
                JsonValue::Object(new_kdf_settings()?),
            )])),
        ),
        ("lanes", registry_snapshot()),
    ]))
}

/// `newKdfSettings` (`store.mjs:69-71`) over `DEFAULT_SCRYPT`
/// (`envelope.mjs:172`): scrypt with a fresh public 16-byte salt.
///
/// The salt is OS entropy via [`crate::rand`] — getrandom exclusively, no
/// deterministic fallback (wave-1 hardening: the old fallback was ALWAYS
/// used on Windows, making salts predictable). An unavailable entropy source
/// refuses typed `random/entropy-unavailable`; a store is never bootstrapped
/// over a predictable salt.
pub fn new_kdf_settings() -> Result<JsonObject, CheckpointError> {
    let salt = random_bytes(16)?;
    Ok(JsonObject::from([
        ("algorithm", JsonValue::from("scrypt")),
        ("salt", JsonValue::from(base64(&salt))),
        ("N", JsonValue::Int(DEFAULT_SCRYPT_N)),
        ("r", JsonValue::Int(8)),
        ("p", JsonValue::Int(1)),
    ]))
}

/// `registry.snapshot()` (`lanes.mjs:90-98`): names default-sorted, each lane
/// as `{name, codec_version, capabilities}` — no codecs, just the contract.
/// Derived from checkpoint-history's pinned engine lanes so the write-side
/// snapshot cannot drift from the read-side model.
fn registry_snapshot() -> JsonValue {
    let registry = LaneRegistryReader::engine_lanes();
    JsonValue::Array(
        registry
            .names()
            .into_iter()
            .map(|name| {
                let lane = registry
                    .get(name)
                    .expect("name comes from the same registry");
                JsonValue::Object(JsonObject::from([
                    ("name", JsonValue::from(lane.name)),
                    ("codec_version", JsonValue::Int(lane.codec_version)),
                    (
                        "capabilities",
                        JsonValue::Object(JsonObject::from([
                            ("restorable", JsonValue::Bool(lane.capabilities.restorable)),
                            (
                                "report_only",
                                JsonValue::Bool(lane.capabilities.report_only),
                            ),
                            (
                                "scopes",
                                JsonValue::Array(
                                    lane.capabilities
                                        .scopes
                                        .iter()
                                        .map(|scope| JsonValue::from(scope.as_str()))
                                        .collect(),
                                ),
                            ),
                        ])),
                    ),
                ]))
            })
            .collect(),
    )
}

//! B-owned durable transaction state. Missing/ambiguous state never means done.

use std::collections::BTreeSet;

use checkpoint_format::canonical::{hash_canonical, omit};
use checkpoint_format::{canonicalize, parse_json_bytes, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{validate_rel_path, ByteBudget, HandleIdentity};

use super::{failure, BrokerConfig, MAX_LEAVES};
use crate::Publisher;

pub(super) const JOURNAL_BUDGET: ByteBudget = ByteBudget {
    role: "broker-journal",
    bytes: 1024 * 1024,
};

#[derive(Clone, Debug)]
pub(super) struct Leaf {
    pub path: String,
    pub slot_id: String,
    pub identity: HandleIdentity,
    pub checkpoint_id: String,
    pub record_path: String,
    pub hash: String,
    pub size: u64,
    pub mode: u32,
    pub disposition: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct Journal {
    pub generation: u64,
    pub checkpoint_ids: Vec<String>,
    pub state: String,
    pub leaves: Vec<Leaf>,
}

pub(super) fn id_value(id: HandleIdentity) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("device", JsonValue::from(id.device.to_string())),
        ("inode", JsonValue::from(id.inode.to_string())),
    ]))
}

fn identity(value: &JsonValue) -> Result<HandleIdentity, CheckpointError> {
    let o = value
        .as_object()
        .ok_or_else(|| failure("broker/journal-invalid", "invalid identity"))?;
    Ok(HandleIdentity {
        device: text(o, "device")?
            .parse()
            .map_err(|_| failure("broker/journal-invalid", "invalid device"))?,
        inode: text(o, "inode")?
            .parse()
            .map_err(|_| failure("broker/journal-invalid", "invalid inode"))?,
    })
}

pub(super) fn text<'a>(o: &'a JsonObject, key: &str) -> Result<&'a str, CheckpointError> {
    o.get(key)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| failure("broker/journal-invalid", &format!("missing string {key}")))
}

pub(super) fn number(o: &JsonObject, key: &str) -> Result<u64, CheckpointError> {
    o.get(key)
        .and_then(JsonValue::as_int)
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| failure("broker/journal-invalid", &format!("invalid number {key}")))
}

/// The prototype promises the Linux FILES mode contract as well as bytes.
/// Missing or out-of-range authority cannot silently become a default mode.
pub(super) fn mode(o: &JsonObject) -> Result<u32, CheckpointError> {
    let value = number(o, "mode")?;
    if value > u64::from(checkpoint_fs::MODE_MASK) {
        return Err(failure(
            "broker/mode-invalid",
            "mode exceeds the FILES permission mask",
        ));
    }
    Ok(value as u32)
}

pub(super) fn valid_operation(id: &str) -> Result<(), CheckpointError> {
    if id.is_empty() || id.len() > 48 || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(failure(
            "broker/operation-invalid",
            "operation IDs require 1–48 ASCII letters, digits or hyphens",
        ));
    }
    Ok(())
}

pub(super) fn relative(path: &str) -> Result<(), CheckpointError> {
    let parts = validate_rel_path(path)?;
    if parts.is_empty()
        || parts.iter().any(|p| {
            [
                ".git",
                ".checkpoints",
                ".hg",
                ".svn",
                ".bzr",
                ".jj",
                ".sl",
                ".checkpoint-workspace",
            ]
            .contains(&p.as_str())
        })
    {
        return Err(failure(
            "broker/profile-refused",
            "Git/store paths are outside the transaction prototype",
        ));
    }
    Ok(())
}

fn journal_path(config: &BrokerConfig) -> String {
    format!("broker-ops/{}.json", config.operation_id)
}

impl Journal {
    pub fn value(&self, config: &BrokerConfig) -> JsonObject {
        let leaves = self
            .leaves
            .iter()
            .map(|leaf| {
                JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(leaf.path.clone())),
                    ("slot_id", JsonValue::from(leaf.slot_id.clone())),
                    ("identity", id_value(leaf.identity)),
                    ("checkpoint_id", JsonValue::from(leaf.checkpoint_id.clone())),
                    ("record_path", JsonValue::from(leaf.record_path.clone())),
                    ("hash", JsonValue::from(leaf.hash.clone())),
                    ("size", JsonValue::Int(leaf.size as i64)),
                    ("mode", JsonValue::Int(leaf.mode.into())),
                    ("disposition", JsonValue::from(leaf.disposition.clone())),
                    (
                        "error",
                        leaf.error
                            .as_ref()
                            .map(|s| JsonValue::from(s.clone()))
                            .unwrap_or(JsonValue::Null),
                    ),
                ]))
            })
            .collect();
        JsonObject::from([
            ("version", JsonValue::Int(1)),
            ("instance_id", JsonValue::from(config.instance_id.clone())),
            ("operation_id", JsonValue::from(config.operation_id.clone())),
            ("project_id", JsonValue::from(config.project_id.clone())),
            ("source_identity", id_value(config.source_identity)),
            ("store_identity", id_value(config.store_identity)),
            ("protected_identity", id_value(config.protected_identity)),
            ("project_uid", JsonValue::Int(config.project_uid.into())),
            ("mount_id", JsonValue::from(config.mount_id.to_string())),
            ("pin_generation", JsonValue::Int(self.generation as i64)),
            (
                "checkpoint_ids",
                JsonValue::Array(
                    self.checkpoint_ids
                        .iter()
                        .cloned()
                        .map(JsonValue::from)
                        .collect(),
                ),
            ),
            ("state", JsonValue::from(self.state.clone())),
            ("leaves", JsonValue::Array(leaves)),
        ])
    }

    pub fn write(
        &self,
        publisher: &Publisher,
        config: &BrokerConfig,
    ) -> Result<(), CheckpointError> {
        let mut value = self.value(config);
        value.set(
            "plan_digest",
            JsonValue::from(crate::broker_pins::plan_digest(&value)?),
        );
        let digest = hash_canonical(&JsonValue::Object(value.clone()))?;
        value.set("integrity", JsonValue::from(digest));
        let bytes = canonicalize(&JsonValue::Object(value))?;
        if bytes.len() as u64 > JOURNAL_BUDGET.bytes {
            return Err(failure(
                "broker/journal-budget",
                "operation exceeds the journal byte budget",
            ));
        }
        crate::record::durable_write_via_tmp_verified(
            publisher,
            &journal_path(config),
            bytes.as_bytes(),
            JOURNAL_BUDGET,
        )
    }

    pub fn write_plan(
        &self,
        publisher: &Publisher,
        config: &BrokerConfig,
    ) -> Result<(), CheckpointError> {
        let mut value = self.value(config);
        value.set(
            "plan_digest",
            JsonValue::from(crate::broker_pins::plan_digest(&value)?),
        );
        value.set(
            "integrity",
            JsonValue::from(hash_canonical(&JsonValue::Object(value.clone()))?),
        );
        let bytes = canonicalize(&JsonValue::Object(value))?;
        if bytes.len() as u64 > JOURNAL_BUDGET.bytes {
            return Err(failure(
                "broker/journal-budget",
                "immutable plan exceeds byte budget",
            ));
        }
        let path = format!("broker-ops/{}.plan.json", config.operation_id);
        if !publisher
            .rooted()
            .create_file_exclusive_durable(&path, bytes.as_bytes())?
            .is_some()
        {
            return Err(failure(
                "broker/operation-exists",
                "immutable operation plan already exists",
            ));
        }
        Ok(())
    }

    pub fn read(
        publisher: &Publisher,
        config: &BrokerConfig,
    ) -> Result<Option<Self>, CheckpointError> {
        let Some(bytes) = publisher
            .rooted()
            .read_file_bounded(&journal_path(config), JOURNAL_BUDGET)?
        else {
            return Ok(None);
        };
        let value = parse_json_bytes(&bytes)?;
        let o = value
            .as_object()
            .ok_or_else(|| failure("broker/journal-invalid", "journal is not an object"))?;
        let digest = hash_canonical(&JsonValue::Object(omit(o, &["integrity"])))?;
        if text(o, "integrity")? != digest
            || number(o, "version")? != 1
            || text(o, "instance_id")? != config.instance_id
            || text(o, "operation_id")? != config.operation_id
            || text(o, "project_id")? != config.project_id
            || number(o, "project_uid")? != u64::from(config.project_uid)
            || text(o, "mount_id")? != config.mount_id.to_string()
        {
            return Err(failure(
                "broker/journal-invalid",
                "journal integrity or enrollment binding differs",
            ));
        }
        let plan_bytes = publisher
            .rooted()
            .read_file_bounded(
                &format!("broker-ops/{}.plan.json", config.operation_id),
                JOURNAL_BUDGET,
            )?
            .ok_or_else(|| failure("broker/journal-invalid", "immutable plan is missing"))?;
        let plan = parse_json_bytes(&plan_bytes)?;
        let plan = plan
            .as_object()
            .ok_or_else(|| failure("broker/journal-invalid", "invalid immutable plan"))?;
        let plan_stamp = hash_canonical(&JsonValue::Object(omit(plan, &["integrity"])))?;
        let projected = crate::broker_pins::plan_digest(o)?;
        if text(plan, "integrity")? != plan_stamp
            || text(plan, "plan_digest")? != crate::broker_pins::plan_digest(plan)?
            || text(o, "plan_digest")? != projected
            || projected != text(plan, "plan_digest")?
        {
            return Err(failure(
                "broker/journal-invalid",
                "operation membership differs from its immutable plan",
            ));
        }
        for (key, expected) in [
            ("source_identity", config.source_identity),
            ("store_identity", config.store_identity),
            ("protected_identity", config.protected_identity),
        ] {
            if identity(
                o.get(key).ok_or_else(|| {
                    failure("broker/journal-invalid", "missing enrollment identity")
                })?,
            )? != expected
            {
                return Err(failure(
                    "broker/journal-invalid",
                    "journal belongs to another enrolled root",
                ));
            }
        }
        let generation = number(o, "pin_generation")?;
        if generation == 0 {
            return Err(failure("broker/journal-invalid", "zero pin generation"));
        }
        let ids = o
            .get("checkpoint_ids")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| failure("broker/journal-invalid", "missing checkpoints"))?;
        let mut checkpoint_ids = Vec::new();
        for id in ids {
            let id = id
                .as_str()
                .ok_or_else(|| failure("broker/journal-invalid", "invalid checkpoint"))?;
            checkpoint_format::RecordId::new(id)?;
            if checkpoint_ids.iter().any(|old| old == id) {
                return Err(failure("broker/journal-invalid", "duplicate checkpoint"));
            }
            checkpoint_ids.push(id.to_string());
        }
        if checkpoint_ids.is_empty() || checkpoint_ids.len() > 1024 {
            return Err(failure(
                "broker/journal-invalid",
                "invalid checkpoint count",
            ));
        }
        let state = text(o, "state")?.to_string();
        if !["active", "complete"].contains(&state.as_str()) {
            return Err(failure(
                "broker/journal-invalid",
                "unknown transaction state",
            ));
        }
        let values = o
            .get("leaves")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| failure("broker/journal-invalid", "missing leaves"))?;
        if values.is_empty() || values.len() > MAX_LEAVES {
            return Err(failure("broker/journal-invalid", "invalid leaf count"));
        }
        let mut paths = BTreeSet::new();
        let mut slots = BTreeSet::new();
        let mut leaves = Vec::new();
        for (i, value) in values.iter().enumerate() {
            let row = value
                .as_object()
                .ok_or_else(|| failure("broker/journal-invalid", "invalid leaf"))?;
            let path = text(row, "path")?.to_string();
            relative(&path)?;
            let record_path = text(row, "record_path")?.to_string();
            relative(&record_path)?;
            let slot_id = text(row, "slot_id")?.to_string();
            if slot_id != format!("{}-{i:04}", config.operation_id)
                || !paths.insert(path.clone())
                || !slots.insert(slot_id.clone())
            {
                return Err(failure(
                    "broker/journal-invalid",
                    "duplicate or unbound leaf slot",
                ));
            }
            let checkpoint_id = text(row, "checkpoint_id")?.to_string();
            if !checkpoint_ids.contains(&checkpoint_id) {
                return Err(failure(
                    "broker/journal-invalid",
                    "leaf checkpoint is not pinned",
                ));
            }
            let hash = text(row, "hash")?.to_string();
            checkpoint_format::ContentHash::new(hash.clone())?;
            let size = number(row, "size")?;
            if size > checkpoint_capture::MAX_CAPTURE_FILE_BYTES {
                return Err(failure(
                    "broker/journal-invalid",
                    "leaf exceeds capture budget",
                ));
            }
            let disposition = text(row, "disposition")?.to_string();
            if ![
                "pending",
                "prepared",
                "moved",
                "deleting",
                "retained",
                "returning",
                "removed",
                "returned",
                "unknown",
            ]
            .contains(&disposition.as_str())
            {
                return Err(failure(
                    "broker/journal-invalid",
                    "unknown leaf disposition",
                ));
            }
            if state == "complete" && !["removed", "returned"].contains(&disposition.as_str()) {
                return Err(failure(
                    "broker/journal-invalid",
                    "nonterminal leaf in completed operation",
                ));
            }
            leaves.push(Leaf {
                path,
                slot_id,
                identity: identity(
                    row.get("identity").ok_or_else(|| {
                        failure("broker/journal-invalid", "missing leaf identity")
                    })?,
                )?,
                checkpoint_id,
                record_path,
                hash,
                size,
                mode: mode(row)?,
                disposition,
                error: row
                    .get("error")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned),
            });
        }
        Ok(Some(Self {
            generation,
            checkpoint_ids,
            state,
            leaves,
        }))
    }
}

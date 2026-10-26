//! Version 2 linked-parent pins. No regular child transaction can release them.
use super::*;

const ENTRY_LIMIT: usize = 2048;
const LINKED_TERMINAL_BUDGET: ByteBudget = ByteBudget::custom("linked-terminal", 4 * 1024 * 1024);
const WORKSPACE_BUDGET: ByteBudget = ByteBudget::custom("linked-workspace-record", 256 * 1024);
const BINDINGS: &[&str] = &[
    "instance_id",
    "operation_id",
    "project_id",
    "workspace_id",
    "workspace_path",
    "worktree_id",
    "marker_nonce",
    "git_path",
    "common_path",
    "project_uid",
    "mount_id",
    "source_identity",
    "source_parent_identity",
    "git_identity",
    "git_parent_identity",
    "common_identity",
    "store_identity",
    "protected_identity",
];

fn absolute_path(value: &str) -> bool {
    use std::path::{Component, Path};
    value.len() <= 4096
        && Path::new(value).is_absolute()
        && Path::new(value).components().all(|part| {
            matches!(
                part,
                Component::Prefix(_) | Component::RootDir | Component::Normal(_)
            )
        })
}

fn binding_identity(object: &JsonObject, key: &str) -> Result<(u64, u64), CheckpointError> {
    identity(
        object
            .get(key)
            .ok_or_else(|| pin_error("missing linked enrolled identity"))?,
    )
}

/// Canonical digest of the complete immutable linked plan. Outcome and rescue
/// fields are excluded; entry kind, explicit null root slots, original roots,
/// paths and membership cannot change between begin and terminal completion.
/// This helper validates shape; it does not authorize filesystem effects.
pub fn linked_plan_digest(object: &JsonObject) -> Result<String, CheckpointError> {
    for key in [
        "instance_id",
        "operation_id",
        "workspace_id",
        "worktree_id",
        "marker_nonce",
    ] {
        if !token(field(object, key)?) {
            return Err(pin_error("invalid linked plan identifier"));
        }
    }
    let workspace_id = field(object, "workspace_id")?;
    if !workspace_id.strip_prefix("ws-").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return Err(pin_error("invalid linked workspace registry ID"));
    }
    if field(object, "project_id")?.is_empty() || field(object, "project_id")?.len() > 256 {
        return Err(pin_error("invalid linked project ID"));
    }
    for key in ["workspace_path", "git_path", "common_path"] {
        if !absolute_path(field(object, key)?) {
            return Err(pin_error(
                "linked enrollment paths must be absolute and normalized",
            ));
        }
    }
    for key in [
        "source_identity",
        "source_parent_identity",
        "git_identity",
        "git_parent_identity",
        "common_identity",
        "store_identity",
        "protected_identity",
    ] {
        binding_identity(object, key)?;
    }
    if object
        .get("project_uid")
        .and_then(JsonValue::as_int)
        .and_then(|uid| u32::try_from(uid).ok())
        .is_none()
        || field(object, "mount_id")?
            .parse::<u64>()
            .ok()
            .filter(|id| *id != 0)
            .is_none()
    {
        return Err(pin_error("invalid linked owner or mount binding"));
    }
    let entries = object
        .get("entries")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| pin_error("linked plan has no entry inventory"))?;
    let entry_limit = match object.get("version").and_then(JsonValue::as_int) {
        Some(2) => 256,
        Some(3) => ENTRY_LIMIT,
        _ => return Err(pin_error("unsupported linked operation format")),
    };
    if entries.is_empty() || entries.len() > entry_limit {
        return Err(pin_error("linked plan entry bound exceeded"));
    }
    let mut keys = BTreeSet::new();
    let mut slots = BTreeSet::new();
    let mut paths = BTreeSet::new();
    let mut roots = BTreeSet::new();
    let mut projected = Vec::new();
    for entry in entries {
        let entry = entry
            .as_object()
            .ok_or_else(|| pin_error("invalid linked plan entry"))?;
        let key = field(entry, "key")?;
        let role = field(entry, "source_role")?;
        let path = field(entry, "path")?;
        let kind = field(entry, "kind")?;
        let parts = checkpoint_fs::validate_rel_path(path)?;
        if !token(key)
            || !keys.insert(key.to_string())
            || parts.is_empty()
            || parts.join("/") != path
            || !paths.insert((role.to_string(), path.to_string()))
        {
            return Err(pin_error("invalid or repeated linked entry key/path"));
        }
        let observed = binding_identity(entry, "identity")?;
        if kind == "managed-root" {
            let (path_key, identity_key) = match role {
                "worktree-parent" => ("workspace_path", "source_identity"),
                "admin-parent" => ("git_path", "git_identity"),
                _ => return Err(pin_error("invalid linked managed-root role")),
            };
            if !roots.insert(role.to_string())
                || parts.len() != 1
                || std::path::Path::new(field(object, path_key)?)
                    .file_name()
                    .and_then(|name| name.to_str())
                    != Some(path)
                || observed != binding_identity(object, identity_key)?
                || entry.get("slot_id") != Some(&JsonValue::Null)
            {
                return Err(pin_error(
                    "linked root entry differs from its enrolled child",
                ));
            }
        } else {
            if !matches!(kind, "file" | "directory") || !matches!(role, "worktree" | "admin") {
                return Err(pin_error("unsupported linked entry kind or source role"));
            }
            let slot = field(entry, "slot_id")?;
            if !token(slot) || !slots.insert(slot.to_string()) {
                return Err(pin_error("invalid or repeated linked private slot"));
            }
        }
        let mut row = JsonObject::new();
        for key in ["key", "source_role", "path", "slot_id", "identity", "kind"] {
            row.set(
                key,
                entry
                    .get(key)
                    .expect("validated linked entry field")
                    .clone(),
            );
        }
        projected.push(JsonValue::Object(row));
    }
    if roots.len() != 2 {
        return Err(pin_error(
            "linked plan must include both enrolled managed roots",
        ));
    }
    let mut projection = JsonObject::new();
    match object.get("version").and_then(JsonValue::as_int) {
        Some(2) => {} // Preserve existing v2 digests exactly.
        Some(3) => {
            projection.set("version", JsonValue::Int(3));
        }
        _ => return Err(pin_error("unsupported linked operation format")),
    }
    for key in BINDINGS {
        projection.set(
            *key,
            object.get(key).expect("validated linked binding").clone(),
        );
    }
    projection.set("entries", JsonValue::Array(projected));
    checkpoint_format::hash_canonical(&JsonValue::Object(projection))
}

fn read_linked_stamped(
    authority: &PlatformRootedDir,
    path: &str,
) -> Result<JsonObject, CheckpointError> {
    let object = read_stamped(authority, path, LINKED_TERMINAL_BUDGET)?;
    if object.get("version") == Some(&JsonValue::Int(2)) {
        // Legacy v2 keeps its exact original byte bound as well as its
        // original 256-entry cap. The wider budget belongs only to v3.
        read_stamped(authority, path, TERMINAL_BUDGET)
    } else {
        Ok(object)
    }
}

pub(super) fn load_plan(
    registry: &Registry,
    authority: &PlatformRootedDir,
    operation_id: &str,
) -> Result<(JsonObject, String), CheckpointError> {
    let plan = read_linked_stamped(authority, &format!("linked-ops/{operation_id}.plan.json"))?;
    let digest = linked_plan_digest(&plan)?;
    let store = authority.identity();
    if !matches!(plan.get("version").and_then(JsonValue::as_int), Some(2 | 3))
        || field(&plan, "instance_id")? != registry.instance
        || field(&plan, "operation_id")? != operation_id
        || field(&plan, "project_id")? != registry.project
        || field(&plan, "plan_digest")? != digest
        || binding_identity(&plan, "store_identity")? != (store.device, store.inode)
    {
        return Err(pin_error(
            "linked immutable plan differs from enrolled store/operation",
        ));
    }
    Ok((plan, digest))
}

fn verify_workspace(
    authority: &PlatformRootedDir,
    plan: &JsonObject,
    operation_id: &str,
    receipt: &PinGeneration,
) -> Result<(), CheckpointError> {
    // This is the actual workspace registry, durably written by the trusted
    // coordinator. It uses its existing integer-only schema, not a copied
    // terminal Boolean or an invented signed receipt.
    let workspace_id = field(plan, "workspace_id")?;
    let bytes = authority
        .read_file_bounded(&format!("workspaces/{workspace_id}.json"), WORKSPACE_BUDGET)?
        .ok_or_else(|| pin_error("linked workspace registry record is missing"))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| pin_error("workspace registry is not UTF-8"))?;
    let record = parse_json(text)?
        .into_object()
        .ok_or_else(|| pin_error("invalid workspace registry shape"))?;
    if record.get("schema") != Some(&JsonValue::Int(1))
        || field(&record, "workspace_id")? != workspace_id
        || field(&record, "path")? != field(plan, "workspace_path")?
        || field(&record, "project_id")? != field(plan, "project_id")?
        || field(&record, "marker_nonce")? != field(plan, "marker_nonce")?
        || field(&record, "backend")? != "broker-linked-prototype"
        || field(&record, "state")? != "reclaimed"
    {
        return Err(pin_error(
            "workspace registry is not reclaimed for the enrolled linked workspace",
        ));
    }
    let reclaim = record
        .get("reclaim")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| pin_error("workspace registry has no durable reclaim proof"))?;
    let (device, inode) = binding_identity(plan, "source_identity")?;
    let rescue_checkpoint = field(reclaim, "rescue_checkpoint")?;
    if field(reclaim, "op")? != operation_id
        || field(reclaim, "phase")? != "done"
        || field(reclaim, "dir_identity")? != format!("{device}:{inode}")
        || field(reclaim, "reclaimed_at")?.is_empty()
        || !receipt
            .checkpoint_ids
            .iter()
            .any(|id| id == rescue_checkpoint)
    {
        return Err(pin_error(
            "workspace reclaim proof does not match the complete linked operation",
        ));
    }
    Ok(())
}

impl<'a> BrokerPins<'a> {
    /// Enroll a fresh private linked-only store. No v1 conversion is allowed.
    pub fn enable_fresh_linked(
        publisher: &'a Publisher,
        instance_id: &str,
    ) -> Result<Self, CheckpointError> {
        Self::enable_version(publisher, instance_id, LINKED_VERSION)
    }

    /// The complete immutable plan must already be durable at its fixed path.
    /// Register its independent parent union before any source/admin effect.
    pub fn begin_linked(
        &self,
        operation_id: &str,
        checkpoint_ids: &[String],
    ) -> Result<PinGeneration, CheckpointError> {
        self.begin_protocol(operation_id, checkpoint_ids, true)
    }

    /// Release only the complete parent operation after every file, directory
    /// and both managed roots are removed and the actual registry is reclaimed.
    /// All reads, closure verification and the tombstone share the store lock.
    pub fn finish_linked(&self, operation_id: &str) -> Result<PinGeneration, CheckpointError> {
        if !token(operation_id) {
            return Err(pin_error("invalid linked operation ID"));
        }
        self.locked("broker-pin-finish-linked", |registry, authority| {
            if registry.version != LINKED_VERSION {
                return Err(pin_error("linked finish cannot discharge regular pins"));
            }
            let index = registry
                .operations
                .iter()
                .position(|operation| operation.id == operation_id)
                .ok_or_else(|| pin_error("unknown linked parent operation"))?;
            let receipt = registry.operations[index].receipt();
            let (plan, digest) = load_plan(registry, authority, operation_id)?;
            let initial_ids = plan
                .get("checkpoint_ids")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| pin_error("linked plan has no initial checkpoint union"))?;
            if ids(initial_ids)? != registry.operations[index].generations[0] {
                return Err(pin_error(
                    "linked immutable initial checkpoint union changed",
                ));
            }
            if registry.operations[index].linked_plan_digest.as_deref() != Some(digest.as_str()) {
                return Err(pin_error(
                    "linked immutable plan changed after pin registration",
                ));
            }
            let terminal =
                read_linked_stamped(authority, &format!("linked-ops/{operation_id}.json"))?;
            if terminal.get("version") != plan.get("version")
                || field(&terminal, "state")? != "complete"
                || field(&terminal, "plan_digest")? != digest
                || linked_plan_digest(&terminal)? != digest
                || terminal.get("pin_generation")
                    != Some(&JsonValue::Int(receipt.generation as i64))
            {
                return Err(pin_error(
                    "linked terminal does not cover the current immutable plan/generation",
                ));
            }
            let terminal_ids = terminal
                .get("checkpoint_ids")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| pin_error("linked terminal has no immutable checkpoint union"))?;
            if ids(terminal_ids)?.into_iter().collect::<Vec<_>>() != receipt.checkpoint_ids {
                return Err(pin_error(
                    "linked terminal differs from the current parent pin union",
                ));
            }
            for entry in terminal
                .get("entries")
                .and_then(JsonValue::as_array)
                .expect("validated linked entries")
            {
                if field(
                    entry.as_object().expect("validated linked entry"),
                    "disposition",
                )? != "removed"
                {
                    return Err(pin_error(
                        "linked terminal includes an entry that was not removed",
                    ));
                }
            }
            verify_workspace(authority, &plan, operation_id, &receipt)?;
            if !registry.operations[index].released {
                verify_closure(
                    &self.publisher.paths().root,
                    authority,
                    &registry.snapshot().roots,
                )?;
                registry.operations[index].released = true;
                registry.write(self.publisher)?;
                checkpoint_format::seam::broker_pin_crash_point(
                    "broker-pins:release-durable-before-return",
                );
            }
            Ok(receipt)
        })
    }
}

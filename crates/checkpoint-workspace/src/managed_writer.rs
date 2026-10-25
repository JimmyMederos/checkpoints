//! Explicit admission for the fresh supervised writer prototype. The trusted
//! root supervisor owns process custody and the anonymous channel. This type
//! cannot be deserialized from an operator-provided assertion or token file.
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::HandleIdentity;

use crate::linked_transaction::LinkedConfig;

/// One-use in-process authority for one exact enrolled linked operation.
/// There is intentionally no Clone, public constructor, or persisted token.
pub struct WriterHandover {
    enrollment: JsonObject,
    evidence: JsonObject,
}

fn failure() -> CheckpointError {
    checkpoint_format::error::refusal("ws/writer-handover-unavailable",
        "managed retirement requires a fresh authenticated supervisor handover for this exact enrollment",
        JsonObject::new())
}

fn identity(identity: HandleIdentity) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("device", JsonValue::from(identity.device.to_string())),
        ("inode", JsonValue::from(identity.inode.to_string())),
    ]))
}

fn enrollment(config: &LinkedConfig) -> Result<JsonObject, CheckpointError> {
    Ok(JsonObject::from([
        ("instance_id", JsonValue::from(config.instance_id.clone())),
        ("operation_id", JsonValue::from(config.operation_id.clone())),
        ("workspace_id", JsonValue::from(config.workspace_id.clone())),
        ("project_id", JsonValue::from(config.project_id.clone())),
        ("project_uid", JsonValue::Int(config.project_uid.into())),
        (
            "workspace_path",
            JsonValue::from(config.workspace.to_str().ok_or_else(failure)?),
        ),
        ("source_identity", identity(config.source_identity)),
        (
            "source_parent_identity",
            identity(config.source_parent_identity),
        ),
        ("store_identity", identity(config.store_identity)),
        ("common_identity", identity(config.common_identity)),
        ("git_identity", identity(config.git_identity)),
        ("mount_id", JsonValue::from(config.mount_id.to_string())),
    ]))
}

impl WriterHandover {
    /// Read only an inherited root-owned anonymous pipe. The trusted sender
    /// must have finished writing and closed its write end before this call.
    /// `fd` comes from the trusted broker launcher, never a client-supplied
    /// descriptor. No writer/U process may have received any write end.
    /// No filesystem or process scan can construct this authority.
    pub fn read_from_supervisor_pipe(
        fd: u32,
        config: &LinkedConfig,
    ) -> Result<Self, CheckpointError> {
        let bytes = checkpoint_fs::broker::read_supervisor_handover_pipe(fd)?;
        let value = checkpoint_format::parse_json_bytes(&bytes)?;
        let evidence = value.into_object().ok_or_else(failure)?;
        let expected = enrollment(config)?;
        if evidence.get("version") != Some(&JsonValue::Int(1))
            || evidence.get("kind") != Some(&JsonValue::from("managed-writer-handover"))
            || evidence.get("profile") != Some(&JsonValue::from("linux-bwrap-pid1-v1"))
            || evidence.get("all_children_reaped") != Some(&JsonValue::Bool(true))
            || evidence.get("kernel_async_io_denied") != Some(&JsonValue::Bool(true))
            || evidence.get("external_fd_transfer_denied") != Some(&JsonValue::Bool(true))
            || evidence.get("enrollment") != Some(&JsonValue::Object(expected.clone()))
        {
            return Err(failure());
        }
        Ok(Self {
            enrollment: expected,
            evidence,
        })
    }

    /// Diagnostic evidence is not a transferable admission token.
    pub fn evidence(&self) -> &JsonObject {
        &self.evidence
    }

    /// Only the joined coordinator can consume this proof immediately before
    /// admitting capture/effects. The source remains inaccessible to the
    /// writer UID outside the now-empty isolated domain.
    pub(crate) fn authorize(self, config: &LinkedConfig) -> Result<(), CheckpointError> {
        if self.enrollment != enrollment(config)? {
            return Err(failure());
        }
        Ok(())
    }
}

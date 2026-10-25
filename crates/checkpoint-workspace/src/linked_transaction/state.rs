//! Stamped complete plans and monotone outcome journals, beneath B authority.
use std::collections::BTreeSet;
use std::path::Component;

use checkpoint_format::canonical::{hash_canonical, omit};
use checkpoint_format::{
    canonical_bytes, parse_json_bytes, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, HandleIdentity, PlatformRootedDir, PublishOptions};
use checkpoint_store::broker_pins::linked_plan_digest;

use super::{failure, InventoryRow, LinkedConfig, MAX_ENTRIES};

const BUDGET: ByteBudget = ByteBudget::custom("linked-operation", 1024 * 1024);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub key: String,
    pub source_role: String,
    pub path: String,
    pub slot_id: Option<String>,
    pub identity: HandleIdentity,
    pub kind: String,
    pub checkpoint_id: String,
    pub record_path: String,
    pub hash: String,
    pub size: u64,
    pub mode: u32,
    pub disposition: String,
}

impl Entry {
    pub fn new(
        role: &str,
        path: &str,
        row: &InventoryRow,
        checkpoint_id: &str,
        record_path: &str,
        rescue: Option<&(String, u64, u32)>,
    ) -> Result<Self, CheckpointError> {
        let (hash, size, mode) = if row.kind == "file" {
            let rescue =
                rescue.ok_or_else(|| failure("file absent from complete immutable rescue"))?;
            if rescue.1 != row.size || rescue.2 != row.mode {
                return Err(failure("rescue does not match observed file size/mode"));
            }
            rescue.clone()
        } else {
            (String::new(), 0, row.mode)
        };
        Ok(Self {
            key: String::new(),
            source_role: role.to_string(),
            path: path.to_string(),
            slot_id: None,
            identity: row.identity,
            kind: row.kind.clone(),
            checkpoint_id: checkpoint_id.to_string(),
            record_path: record_path.to_string(),
            hash,
            size,
            mode,
            disposition: "pending".to_string(),
        })
    }

    pub fn managed(role: &str, path: &str, identity: HandleIdentity, mode: u32) -> Self {
        Self {
            key: String::new(),
            source_role: role.to_string(),
            path: path.to_string(),
            slot_id: None,
            identity,
            kind: "managed-root".to_string(),
            checkpoint_id: String::new(),
            record_path: String::new(),
            hash: String::new(),
            size: 0,
            mode,
            disposition: "pending".to_string(),
        }
    }

    pub fn slot(&self) -> Result<&str, CheckpointError> {
        self.slot_id
            .as_deref()
            .ok_or_else(|| failure("nonroot linked entry has no enrolled slot"))
    }

    fn value(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("key", JsonValue::from(self.key.clone())),
            ("source_role", JsonValue::from(self.source_role.clone())),
            ("path", JsonValue::from(self.path.clone())),
            (
                "slot_id",
                self.slot_id
                    .as_ref()
                    .map(|slot| JsonValue::from(slot.clone()))
                    .unwrap_or(JsonValue::Null),
            ),
            ("identity", id_value(self.identity)),
            ("kind", JsonValue::from(self.kind.clone())),
            ("checkpoint_id", JsonValue::from(self.checkpoint_id.clone())),
            ("record_path", JsonValue::from(self.record_path.clone())),
            ("hash", JsonValue::from(self.hash.clone())),
            ("size", JsonValue::Int(self.size as i64)),
            ("mode", JsonValue::Int(self.mode.into())),
            ("disposition", JsonValue::from(self.disposition.clone())),
        ]))
    }

    fn read(value: &JsonValue) -> Result<Self, CheckpointError> {
        let o = value
            .as_object()
            .ok_or_else(|| failure("invalid linked journal entry"))?;
        let mode = number(o, "mode")?;
        if mode > u64::from(checkpoint_fs::MODE_MASK) {
            return Err(failure("linked journal mode exceeds permission mask"));
        }
        let disposition = text(o, "disposition")?.to_string();
        if ![
            "pending",
            "prepared",
            "moved",
            "delete-intent",
            "root-intent",
            "removed",
        ]
        .contains(&disposition.as_str())
        {
            return Err(failure("unknown linked journal disposition"));
        }
        Ok(Self {
            key: text(o, "key")?.to_string(),
            source_role: text(o, "source_role")?.to_string(),
            path: text(o, "path")?.to_string(),
            slot_id: match o.get("slot_id") {
                Some(JsonValue::Null) => None,
                Some(JsonValue::Str(value)) => Some(value.clone()),
                _ => return Err(failure("invalid linked journal slot")),
            },
            identity: read_identity(
                o.get("identity")
                    .ok_or_else(|| failure("missing linked journal identity"))?,
            )?,
            kind: text(o, "kind")?.to_string(),
            checkpoint_id: text(o, "checkpoint_id")?.to_string(),
            record_path: text(o, "record_path")?.to_string(),
            hash: text(o, "hash")?.to_string(),
            size: number(o, "size")?,
            mode: mode as u32,
            disposition,
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct Journal {
    pub entries: Vec<Entry>,
    pub checkpoint_ids: Vec<String>,
    pub worktree_checkpoint: String,
    pub common_checkpoint: String,
    pub generation: u64,
    pub state: String,
}

pub(super) fn text<'a>(object: &'a JsonObject, key: &str) -> Result<&'a str, CheckpointError> {
    object
        .get(key)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| failure("missing linked journal string"))
}
pub(super) fn number(object: &JsonObject, key: &str) -> Result<u64, CheckpointError> {
    object
        .get(key)
        .and_then(JsonValue::as_int)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| failure("missing linked journal unsigned integer"))
}

fn read_identity(value: &JsonValue) -> Result<HandleIdentity, CheckpointError> {
    let o = value
        .as_object()
        .ok_or_else(|| failure("invalid linked identity"))?;
    Ok(HandleIdentity {
        device: text(o, "device")?
            .parse()
            .map_err(|_| failure("invalid device"))?,
        inode: text(o, "inode")?
            .parse()
            .map_err(|_| failure("invalid inode"))?,
    })
}

pub(super) fn id_value(identity: HandleIdentity) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("device", JsonValue::from(identity.device.to_string())),
        ("inode", JsonValue::from(identity.inode.to_string())),
    ]))
}

fn projection(config: &LinkedConfig) -> Result<JsonObject, CheckpointError> {
    Ok(JsonObject::from([
        ("version", JsonValue::Int(2)),
        ("instance_id", JsonValue::from(config.instance_id.clone())),
        ("operation_id", JsonValue::from(config.operation_id.clone())),
        ("project_id", JsonValue::from(config.project_id.clone())),
        ("workspace_id", JsonValue::from(config.workspace_id.clone())),
        (
            "workspace_path",
            JsonValue::from(super::path_text(&config.workspace)?),
        ),
        ("worktree_id", JsonValue::from(config.worktree_id.clone())),
        ("marker_nonce", JsonValue::from(config.marker_nonce.clone())),
        ("git_path", JsonValue::from(super::path_text(&config.git)?)),
        (
            "common_path",
            JsonValue::from(super::path_text(&config.common)?),
        ),
        ("project_uid", JsonValue::Int(config.project_uid.into())),
        ("mount_id", JsonValue::from(config.mount_id.to_string())),
        ("source_identity", id_value(config.source_identity)),
        (
            "source_parent_identity",
            id_value(config.source_parent_identity),
        ),
        ("git_identity", id_value(config.git_identity)),
        ("git_parent_identity", id_value(config.git_parent_identity)),
        ("common_identity", id_value(config.common_identity)),
        ("store_identity", id_value(config.store_identity)),
        ("protected_identity", id_value(config.protected_identity)),
    ]))
}

pub(super) fn journal_path(config: &LinkedConfig) -> String {
    format!("linked-ops/{}.json", config.operation_id)
}
pub(super) fn plan_path(config: &LinkedConfig) -> String {
    format!("linked-ops/{}.plan.json", config.operation_id)
}

fn stamped(object: &JsonObject) -> Result<Vec<u8>, CheckpointError> {
    let mut value = omit(object, &["integrity"]);
    value.set(
        "integrity",
        JsonValue::from(hash_canonical(&JsonValue::Object(value.clone()))?),
    );
    let bytes = canonical_bytes(&JsonValue::Object(value))?;
    if bytes.len() as u64 > BUDGET.bytes {
        return Err(failure("linked operation exceeds 1MiB journal budget"));
    }
    Ok(bytes)
}

fn read_stamped(authority: &PlatformRootedDir, path: &str) -> Result<JsonObject, CheckpointError> {
    let bytes = authority
        .read_file_bounded(path, BUDGET)?
        .ok_or_else(|| failure("missing linked operation authority"))?;
    let value = parse_json_bytes(&bytes)?;
    let object = value
        .as_object()
        .ok_or_else(|| failure("linked operation is not an object"))?;
    if text(object, "integrity")?
        != hash_canonical(&JsonValue::Object(omit(object, &["integrity"])))?
    {
        return Err(failure("linked operation integrity differs"));
    }
    Ok(object.clone())
}

pub(super) fn write_plan(
    authority: &PlatformRootedDir,
    config: &LinkedConfig,
    journal: &Journal,
) -> Result<(), CheckpointError> {
    if authority
        .create_file_exclusive_durable(&plan_path(config), &stamped(&journal.value(config)?)?)?
        .is_none()
    {
        return Err(failure("immutable linked plan already exists"));
    }
    Ok(())
}

impl Journal {
    pub fn value(&self, config: &LinkedConfig) -> Result<JsonObject, CheckpointError> {
        let mut value = projection(config)?;
        value.set(
            "entries",
            JsonValue::Array(self.entries.iter().map(Entry::value).collect()),
        );
        value.set(
            "checkpoint_ids",
            JsonValue::Array(
                self.checkpoint_ids
                    .iter()
                    .cloned()
                    .map(JsonValue::from)
                    .collect(),
            ),
        );
        value.set(
            "worktree_checkpoint",
            JsonValue::from(self.worktree_checkpoint.clone()),
        );
        value.set(
            "common_checkpoint",
            JsonValue::from(self.common_checkpoint.clone()),
        );
        value.set("pin_generation", JsonValue::Int(self.generation as i64));
        value.set("state", JsonValue::from(self.state.clone()));
        value.set("plan_digest", JsonValue::from(linked_plan_digest(&value)?));
        Ok(value)
    }

    pub fn write(
        &self,
        authority: &PlatformRootedDir,
        config: &LinkedConfig,
    ) -> Result<(), CheckpointError> {
        authority.durable_write(
            &journal_path(config),
            &stamped(&self.value(config)?)?,
            PublishOptions::DURABLE,
        )?;
        Ok(())
    }

    pub fn read(
        authority: &PlatformRootedDir,
        config: &LinkedConfig,
    ) -> Result<Self, CheckpointError> {
        let current = read_stamped(authority, &journal_path(config))?;
        let plan = read_stamped(authority, &plan_path(config))?;
        Self::decode(&current, &plan, config)
    }

    /// The trusted store has an immutable plan but no outcome journal. In
    /// this process-kill protocol effects require that journal first. Never
    /// use this path to repair a missing journal after external store damage.
    pub fn read_initial_plan(
        authority: &PlatformRootedDir,
        config: &LinkedConfig,
    ) -> Result<Self, CheckpointError> {
        if authority.metadata(&journal_path(config))?.is_some() {
            return Err(failure("outcome journal exists; use preserve instead"));
        }
        let plan = read_stamped(authority, &plan_path(config))?;
        let journal = Self::decode(&plan, &plan, config)?;
        if journal.state != "active"
            || journal.generation != 1
            || journal
                .entries
                .iter()
                .any(|entry| entry.disposition != "pending")
        {
            return Err(failure("immutable initial plan is not before effects"));
        }
        Ok(journal)
    }

    fn decode(
        current: &JsonObject,
        plan: &JsonObject,
        config: &LinkedConfig,
    ) -> Result<Self, CheckpointError> {
        for (key, value) in projection(config)?.iter() {
            if plan.get(key) != Some(value) || current.get(key) != Some(value) {
                return Err(failure("linked journal enrollment differs from supervisor"));
            }
        }
        let digest = linked_plan_digest(plan)?;
        if text(plan, "plan_digest")? != digest
            || text(current, "plan_digest")? != digest
            || linked_plan_digest(current)? != digest
        {
            return Err(failure(
                "linked journal differs from immutable plan membership",
            ));
        }
        let entries = current
            .get("entries")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| failure("missing linked entry set"))?
            .iter()
            .map(Entry::read)
            .collect::<Result<Vec<_>, _>>()?;
        let plan_entries = plan
            .get("entries")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| failure("missing immutable linked entries"))?
            .iter()
            .map(Entry::read)
            .collect::<Result<Vec<_>, _>>()?;
        if entries.len() > MAX_ENTRIES || entries.len() != plan_entries.len() {
            return Err(failure("linked immutable entry count differs"));
        }
        for (entry, expected) in entries.iter().zip(&plan_entries) {
            let mut normalized = entry.clone();
            normalized.disposition = expected.disposition.clone();
            if normalized != *expected || expected.disposition != "pending" {
                return Err(failure(
                    "linked entry expectations differ from immutable rescue plan",
                ));
            }
        }
        for key in ["worktree_checkpoint", "common_checkpoint"] {
            if current.get(key) != plan.get(key) {
                return Err(failure("linked immutable rescue ID changed"));
            }
        }
        let ids = current
            .get("checkpoint_ids")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| failure("missing linked checkpoint union"))?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| failure("invalid linked checkpoint ID"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut unique = BTreeSet::new();
        for id in &ids {
            checkpoint_format::RecordId::new(id)?;
            if !unique.insert(id) {
                return Err(failure("duplicate linked checkpoint ID"));
            }
        }
        let worktree_checkpoint = text(current, "worktree_checkpoint")?.to_string();
        let common_checkpoint = text(current, "common_checkpoint")?.to_string();
        if !ids.contains(&worktree_checkpoint) || !ids.contains(&common_checkpoint) {
            return Err(failure("full linked rescue IDs absent from parent union"));
        }
        let state = text(current, "state")?.to_string();
        if !["active", "complete", "preserved"].contains(&state.as_str())
            || (state == "complete" && entries.iter().any(|entry| entry.disposition != "removed"))
        {
            return Err(failure("invalid linked terminal state"));
        }
        let generation = number(current, "pin_generation")?;
        if generation == 0 || generation > 256 {
            return Err(failure("invalid linked pin generation"));
        }
        Ok(Self {
            entries,
            checkpoint_ids: ids,
            worktree_checkpoint,
            common_checkpoint,
            generation,
            state,
        })
    }
}

pub(super) fn validate_config(config: &LinkedConfig) -> Result<(), CheckpointError> {
    for token in [
        &config.instance_id,
        &config.operation_id,
        &config.workspace_id,
        &config.worktree_id,
        &config.marker_nonce,
    ] {
        if token.is_empty()
            || token.len() > 64
            || !token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(failure("invalid linked enrollment identifier"));
        }
    }
    if !config
        .workspace_id
        .strip_prefix("ws-")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(failure(
            "workspace ID must name canonical schema1 registry file",
        ));
    }
    for path in [
        &config.store,
        &config.workspace,
        &config.git,
        &config.common,
        &config.protected,
    ] {
        if !path.is_absolute()
            || super::path_text(path)?.len() > 4096
            || !path
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
        {
            return Err(failure("linked paths must be absolute and normalized"));
        }
    }
    for (a, b) in [
        (&config.workspace, &config.store),
        (&config.workspace, &config.protected),
        (&config.workspace, &config.common),
        (&config.store, &config.common),
        (&config.store, &config.protected),
        (&config.protected, &config.common),
    ] {
        if a.starts_with(b) || b.starts_with(a) {
            return Err(failure(
                "linked workspace/common/store/protected roots must be disjoint",
            ));
        }
    }
    if config.git.parent() != Some(config.common.join("worktrees").as_path())
        || super::parent(&config.git)?.1 != config.worktree_id
    {
        return Err(failure(
            "linked administrative root must be exact enrolled common/worktrees/id",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture() -> (LinkedConfig, Journal) {
        let identity = HandleIdentity {
            device: 1,
            inode: 2,
        };
        let config = LinkedConfig {
            store: PathBuf::from("/fixture/store"),
            workspace: PathBuf::from("/fixture/lane"),
            git: PathBuf::from("/fixture/common/worktrees/lane"),
            common: PathBuf::from("/fixture/common"),
            protected: PathBuf::from("/fixture/protected"),
            store_identity: identity,
            source_identity: identity,
            source_parent_identity: identity,
            git_identity: identity,
            git_parent_identity: identity,
            common_identity: identity,
            protected_identity: identity,
            instance_id: "instance".into(),
            operation_id: "operation".into(),
            project_id: "project".into(),
            workspace_id: "ws-0123".into(),
            worktree_id: "lane".into(),
            marker_nonce: "nonce".into(),
            project_uid: 1001,
            trusted_admin_uid: 1000,
            mount_id: 1,
            keep_branch: true,
        };
        let mut file = Entry::managed("worktree", "file.txt", identity, 0o640);
        file.kind = "file".into();
        file.key = "file".into();
        file.slot_id = Some("slot".into());
        file.checkpoint_id = "a".repeat(64);
        file.record_path = "file.txt".into();
        file.hash = "c".repeat(64);
        file.size = 7;
        let mut source = Entry::managed("worktree-parent", "lane", identity, 0o700);
        source.key = "source".into();
        let mut admin = Entry::managed("admin-parent", "lane", identity, 0o700);
        admin.key = "admin".into();
        let journal = Journal {
            entries: vec![file, source, admin],
            checkpoint_ids: vec!["a".repeat(64), "b".repeat(64)],
            worktree_checkpoint: "a".repeat(64),
            common_checkpoint: "b".repeat(64),
            generation: 1,
            state: "active".into(),
        };
        (config, journal)
    }

    #[test]
    fn preserved_terminal_keeps_uncertain_and_acknowledged_outcomes_distinct() {
        let (config, mut journal) = fixture();
        let plan = journal.value(&config).unwrap();
        journal.entries[0].disposition = "prepared".into();
        journal.entries[1].disposition = "root-intent".into();
        journal.entries[2].disposition = "removed".into();
        journal.state = "preserved".into();
        let decoded = Journal::decode(&journal.value(&config).unwrap(), &plan, &config).unwrap();
        assert_eq!(decoded.state, "preserved");
        assert_eq!(decoded.entries, journal.entries);
        assert_eq!(decoded.checkpoint_ids, journal.checkpoint_ids);
        journal.state = "complete".into();
        assert!(Journal::decode(&journal.value(&config).unwrap(), &plan, &config).is_err());
    }

    #[test]
    fn before_effects_resolution_requires_absent_journal_and_unchanged_initial_plan() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "linked-plan-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        let authority = PlatformRootedDir::open(&path).unwrap();
        authority.ensure_dir_all("linked-ops").unwrap();
        let (config, journal) = fixture();
        write_plan(&authority, &config, &journal).unwrap();
        let initial = Journal::read_initial_plan(&authority, &config).unwrap();
        assert_eq!(initial.entries, journal.entries);
        assert_eq!(initial.state, "active");
        // Even unreadable/invalid current authority must never be replaced
        // from a plan merely because it cannot be decoded.
        authority
            .create_file_exclusive_durable(&journal_path(&config), b"invalid")
            .unwrap();
        assert!(Journal::read_initial_plan(&authority, &config).is_err());
        assert!(Journal::read(&authority, &config).is_err());
        std::fs::remove_dir_all(path).unwrap();
    }
}

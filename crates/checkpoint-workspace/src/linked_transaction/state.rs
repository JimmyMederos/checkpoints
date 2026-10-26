//! Stamped complete plans and monotone outcome journals, beneath B authority.
use std::collections::BTreeSet;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Component;

use checkpoint_format::canonical::{hash_canonical, omit};
use checkpoint_format::{
    canonical_bytes, parse_json_bytes, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{
    ByteBudget, ContentExpectation, HandleIdentity, PlatformDir, PlatformRootedDir, PublishOptions,
    StagedPublication,
};
use checkpoint_store::broker_pins::linked_plan_digest;

use super::{failure, identity, progress::SyncPool, InventoryRow, LinkedConfig, MAX_ENTRIES};

const BUDGET: ByteBudget = ByteBudget::custom("linked-operation", 4 * 1024 * 1024);
const LEGACY_BUDGET: ByteBudget = ByteBudget::custom("linked-v2-operation", 1024 * 1024);
const PROGRESS_BUDGET: ByteBudget = ByteBudget::custom("linked-entry-progress", 4096);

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
    pub format: i64,
    // Cached once from the immutable plan, never rebuilt per effect.
    pub plan_integrity: String,
    pub plan_digest: String,
}

/// Only the current entry's bounded private forecasts. No reader consults these
/// names; a selected record still needs its ordinary atomic durable promotion.
pub(super) struct StagedProgress<'a> {
    records: Vec<Forecast<'a>>,
}
struct Forecast<'a> {
    disposition: &'static str,
    bytes: Vec<u8>,
    staged: StagedPublication<'a, PlatformDir>,
}

impl StagedProgress<'_> {
    pub fn publish(
        &mut self,
        authority: &PlatformRootedDir,
        config: &LinkedConfig,
        journal: &Journal,
        index: usize,
    ) -> Result<(), CheckpointError> {
        let _profile =
            checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::JournalProgressPublish);
        let expected = stamped_bounded(&journal.progress_value(config, index), PROGRESS_BUDGET)?;
        let Some(forecast) = self.records.first() else {
            return Err(failure("missing staged linked progress transition"));
        };
        if journal.format != 3
            || journal.state != "active"
            || journal.entries[index].disposition != forecast.disposition
            || expected != forecast.bytes
        {
            return Err(failure(
                "staged linked progress differs from current transition",
            ));
        }
        // Before replacing the previous valid acknowledgement, compare the
        // held inode AND its private staging name with the exact forecast.
        // No worker or caller receives a writable clone of this file.
        authority.revalidate_binding()?;
        let file = forecast.staged.file();
        let metadata = file
            .metadata()
            .map_err(|_| failure("cannot inspect staged linked progress"))?;
        if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() != expected.len() as u64 {
            return Err(failure("staged linked progress inode changed"));
        }
        let named = authority
            .open_regular_file(&format!("linked-ops/{}", forecast.staged.staging_name()))?
            .ok_or_else(|| failure("staged linked progress name vanished"))?;
        if identity(&named)? != identity(file)? {
            return Err(failure("staged linked progress name changed identity"));
        }
        let mut observed = vec![0; expected.len()];
        // The original staging handle is write-only by backend contract.
        // Read through the independently opened no-follow name only AFTER
        // proving it is the same held inode; retain both until comparison ends.
        named
            .read_exact_at(&mut observed, 0)
            .map_err(|_| failure("cannot read staged linked progress"))?;
        let after = named
            .metadata()
            .map_err(|_| failure("cannot reinspect staged linked progress"))?;
        if observed != expected
            || after.len() != metadata.len()
            || after.nlink() != metadata.nlink()
            || after.mode() != metadata.mode()
            || after.mtime() != metadata.mtime()
            || after.mtime_nsec() != metadata.mtime_nsec()
            || after.ctime() != metadata.ctime()
            || after.ctime_nsec() != metadata.ctime_nsec()
        {
            return Err(failure("staged linked progress bytes or metadata changed"));
        }
        drop(named);
        let forecast = self.records.remove(0);
        let path = journal.progress_path(config, index);
        let (parent, name) = path
            .rsplit_once('/')
            .ok_or_else(|| failure("invalid linked progress path"))?;
        let hash = checkpoint_format::sha256_hex(&expected);
        // Overwrite is required: one v3 sidecar advances through four states.
        // Promote independently repeats root/parent/inode/content verification,
        // and its own directory sync completes before the existing boundary.
        forecast.staged.promote(
            parent,
            name,
            PublishOptions {
                expected_content: Some(ContentExpectation {
                    sha256_hex: &hash,
                    budget: PROGRESS_BUDGET,
                }),
                ..PublishOptions::DURABLE
            },
        )?;
        Ok(())
    }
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
        ("version", JsonValue::Int(3)),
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
    stamped_bounded(
        object,
        if object.get("version") == Some(&JsonValue::Int(2)) {
            LEGACY_BUDGET
        } else {
            BUDGET
        },
    )
}

fn stamped_bounded(object: &JsonObject, budget: ByteBudget) -> Result<Vec<u8>, CheckpointError> {
    let mut value = omit(object, &["integrity"]);
    value.set(
        "integrity",
        JsonValue::from(hash_canonical(&JsonValue::Object(value.clone()))?),
    );
    let bytes = canonical_bytes(&JsonValue::Object(value))?;
    if bytes.len() as u64 > budget.bytes {
        return Err(failure("linked operation exceeds its journal byte budget"));
    }
    Ok(bytes)
}

fn read_stamped(authority: &PlatformRootedDir, path: &str) -> Result<JsonObject, CheckpointError> {
    read_stamped_optional(authority, path, BUDGET)?
        .ok_or_else(|| failure("missing linked operation authority"))
}

fn read_stamped_optional(
    authority: &PlatformRootedDir,
    path: &str,
    budget: ByteBudget,
) -> Result<Option<JsonObject>, CheckpointError> {
    let Some(bytes) = authority.read_file_bounded(path, budget)? else {
        return Ok(None);
    };
    let value = parse_json_bytes(&bytes)?;
    let object = value
        .as_object()
        .ok_or_else(|| failure("linked operation is not an object"))?;
    if object.get("version") == Some(&JsonValue::Int(2)) && bytes.len() as u64 > LEGACY_BUDGET.bytes
    {
        return Err(failure(
            "legacy linked operation exceeds 1MiB journal budget",
        ));
    }
    if text(object, "integrity")?
        != hash_canonical(&JsonValue::Object(omit(object, &["integrity"])))?
    {
        return Err(failure("linked operation integrity differs"));
    }
    Ok(Some(object.clone()))
}

pub(super) fn write_plan(
    authority: &PlatformRootedDir,
    config: &LinkedConfig,
    journal: &Journal,
) -> Result<(), CheckpointError> {
    let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PlanPublish);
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
        value.set("version", JsonValue::Int(self.format));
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
        let _profile =
            checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::JournalFullPublish);
        authority.durable_write(
            &journal_path(config),
            &stamped(&self.value(config)?)?,
            PublishOptions::DURABLE,
        )?;
        Ok(())
    }

    pub fn stage_progress<'a>(
        &self,
        authority: &'a PlatformRootedDir,
        config: &LinkedConfig,
        index: usize,
        pool: &SyncPool<'a>,
    ) -> Result<StagedProgress<'a>, CheckpointError> {
        let _profile =
            checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::JournalProgressPublish);
        if self.format != 3
            || self.state != "active"
            || self.plan_integrity.is_empty()
            || self.plan_digest.is_empty()
            || self.entries[index].disposition != "pending"
        {
            return Err(failure(
                "cannot forecast linked progress without fresh v3 admission",
            ));
        }
        let transitions: &[&'static str] = match self.entries[index].kind.as_str() {
            "file" | "directory" => &["prepared", "moved", "delete-intent", "removed"],
            "managed-root" => &["root-intent", "removed"],
            _ => return Err(failure("cannot forecast unknown linked entry kind")),
        };
        let mut bytes = Vec::with_capacity(transitions.len());
        let mut staged = Vec::with_capacity(transitions.len());
        for disposition in transitions {
            let mut value = self.progress_value(config, index);
            value.set("disposition", JsonValue::from(*disposition));
            let record = stamped_bounded(&value, PROGRESS_BUDGET)?;
            // Same parent as ordinary durable_write, and no future canonical
            // sidecar yet. All <=4 file barriers finish before any promotion.
            staged.push(authority.stage_publication(
                "linked-ops",
                "linked-progress",
                &record,
                PublishOptions::ATOMIC_ONLY,
            )?);
            bytes.push(record);
        }
        let synced = pool.sync(staged)?;
        Ok(StagedProgress {
            records: transitions
                .iter()
                .copied()
                .zip(bytes)
                .zip(synced)
                .map(|((disposition, bytes), staged)| Forecast {
                    disposition,
                    bytes,
                    staged,
                })
                .collect(),
        })
    }

    fn progress_path(&self, config: &LinkedConfig, index: usize) -> String {
        format!(
            "linked-ops/{}.{}.progress.json",
            config.operation_id, self.entries[index].key
        )
    }

    fn progress_value(&self, config: &LinkedConfig, index: usize) -> JsonObject {
        JsonObject::from([
            ("version", JsonValue::Int(1)),
            ("instance_id", JsonValue::from(config.instance_id.clone())),
            ("operation_id", JsonValue::from(config.operation_id.clone())),
            (
                "plan_integrity",
                JsonValue::from(self.plan_integrity.clone()),
            ),
            ("plan_digest", JsonValue::from(self.plan_digest.clone())),
            ("pin_generation", JsonValue::Int(self.generation as i64)),
            (
                "entry_key",
                JsonValue::from(self.entries[index].key.clone()),
            ),
            (
                "disposition",
                JsonValue::from(self.entries[index].disposition.clone()),
            ),
        ])
    }

    pub fn advance(&mut self, index: usize, disposition: &str) -> Result<(), CheckpointError> {
        let entry = &mut self.entries[index];
        let allowed = if entry.kind == "managed-root" {
            matches!(
                (entry.disposition.as_str(), disposition),
                ("pending", "root-intent") | ("root-intent", "removed")
            )
        } else {
            matches!(
                (entry.disposition.as_str(), disposition),
                ("pending", "prepared")
                    | ("prepared", "moved")
                    | ("moved", "delete-intent")
                    | ("delete-intent", "delete-intent" | "removed")
            )
        };
        if self.state != "active" || !allowed {
            return Err(failure("invalid linked entry progress transition"));
        }
        entry.disposition = disposition.to_string();
        Ok(())
    }

    pub fn write_progress(
        &self,
        authority: &PlatformRootedDir,
        config: &LinkedConfig,
        index: usize,
    ) -> Result<(), CheckpointError> {
        // A v2 operation remains a full-journal operation for its lifetime.
        // Old readers cannot see sidecars, so never create them under v2.
        if self.format == 2 {
            return self.write(authority, config);
        }
        let _profile =
            checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::JournalProgressPublish);
        if self.format != 3
            || self.state != "active"
            || self.plan_integrity.is_empty()
            || self.plan_digest.is_empty()
        {
            return Err(failure("linked progress has no immutable plan binding"));
        }
        authority.durable_write(
            &self.progress_path(config, index),
            &stamped_bounded(&self.progress_value(config, index), PROGRESS_BUDGET)?,
            PublishOptions::DURABLE,
        )?;
        Ok(())
    }

    fn overlay_progress(
        &mut self,
        config: &LinkedConfig,
        index: usize,
        progress: &JsonObject,
    ) -> Result<(), CheckpointError> {
        let expected = self.progress_value(config, index);
        for key in [
            "version",
            "instance_id",
            "operation_id",
            "plan_integrity",
            "plan_digest",
            "pin_generation",
            "entry_key",
        ] {
            if progress.get(key) != expected.get(key) {
                return Err(failure(
                    "linked entry progress differs from immutable operation",
                ));
            }
        }
        let disposition = text(progress, "disposition")?;
        let entry = &mut self.entries[index];
        let sequence: &[&str] = if entry.kind == "managed-root" {
            &["pending", "root-intent", "removed"]
        } else {
            &["pending", "prepared", "moved", "delete-intent", "removed"]
        };
        let rank = |value: &str| sequence.iter().position(|candidate| *candidate == value);
        let prior = rank(&entry.disposition)
            .ok_or_else(|| failure("linked aggregate outcome is invalid for entry kind"))?;
        let next = rank(disposition)
            .ok_or_else(|| failure("linked progress outcome is invalid for entry kind"))?;
        if next < prior || (self.state != "active" && next != prior) {
            return Err(failure(
                "linked progress regresses or changes terminal outcome",
            ));
        }
        entry.disposition = disposition.to_string();
        Ok(())
    }

    pub fn read(
        authority: &PlatformRootedDir,
        config: &LinkedConfig,
    ) -> Result<Self, CheckpointError> {
        let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::JournalRead);
        let current = read_stamped(authority, &journal_path(config))?;
        let plan = read_stamped(authority, &plan_path(config))?;
        let mut journal = Self::decode(&current, &plan, config)?;
        // Only acknowledged, individually bound progress is overlaid. Missing
        // files retain the aggregate outcome; absence never means removed.
        for index in 0..if journal.format == 3 {
            journal.entries.len()
        } else {
            0
        } {
            if let Some(progress) = read_stamped_optional(
                authority,
                &journal.progress_path(config, index),
                PROGRESS_BUDGET,
            )? {
                journal.overlay_progress(config, index, &progress)?;
            }
        }
        Ok(journal)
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
        let format = number(plan, "version")?;
        if !matches!(format, 2 | 3) || current.get("version") != plan.get("version") {
            return Err(failure("unsupported or changed linked journal format"));
        }
        let mut expected = projection(config)?;
        expected.set("version", JsonValue::Int(format as i64));
        for (key, value) in expected.iter() {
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
        let entry_limit = if format == 2 { 256 } else { MAX_ENTRIES };
        if entries.len() > entry_limit || entries.len() != plan_entries.len() {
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
            format: format as i64,
            plan_integrity: hash_canonical(&JsonValue::Object(omit(plan, &["integrity"])))?,
            plan_digest: digest,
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
            format: 3,
            plan_integrity: String::new(),
            plan_digest: String::new(),
        };
        (config, journal)
    }

    struct DiskFixture {
        path: PathBuf,
        authority: PlatformRootedDir,
        config: LinkedConfig,
    }

    impl DiskFixture {
        fn new() -> Self {
            Self::with_format(3)
        }

        fn with_format(format: i64) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SERIAL: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "linked-progress-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::create_dir(&path).unwrap();
            let authority = PlatformRootedDir::open(&path).unwrap();
            authority.ensure_dir_all("linked-ops").unwrap();
            let (config, mut journal) = fixture();
            journal.format = format;
            write_plan(&authority, &config, &journal).unwrap();
            journal.write(&authority, &config).unwrap();
            Self {
                path,
                authority,
                config,
            }
        }

        fn read(&self) -> Result<Journal, CheckpointError> {
            Journal::read(&self.authority, &self.config)
        }

        fn put_progress(&self, journal: &Journal, index: usize, object: &JsonObject) {
            self.authority
                .durable_write(
                    &journal.progress_path(&self.config, index),
                    &stamped_bounded(object, PROGRESS_BUDGET).unwrap(),
                    PublishOptions::DURABLE,
                )
                .unwrap();
        }
    }

    impl Drop for DiskFixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.path).unwrap();
        }
    }

    fn no_forecasts(disk: &DiskFixture) -> bool {
        std::fs::read_dir(disk.path.join("linked-ops"))
            .unwrap()
            .all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("linked-progress-")
            })
    }

    #[test]
    fn staged_descriptor_bound_in_fresh_test_child() {
        const CHILD: &str = "CHECKPOINT_PROGRESS_DESCRIPTOR_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "linked_transaction::state::tests::staged_descriptor_bound_in_fresh_test_child",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
            return;
        }
        let disk = DiskFixture::new();
        let journal = disk.read().unwrap();
        super::super::progress::with_pool(true, &disk.authority, |pool| {
            let before = checkpoint_fs::broker::check_linked_descriptor_budget(0)?.observed_open;
            let staged = journal.stage_progress(&disk.authority, &disk.config, 0, pool.unwrap())?;
            let after = checkpoint_fs::broker::check_linked_descriptor_budget(0)?.observed_open;
            assert_eq!(after - before, 8);
            drop(staged);
            assert_eq!(
                checkpoint_fs::broker::check_linked_descriptor_budget(0)?.observed_open,
                before
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn staged_future_is_invisible_and_each_exact_transition_still_publishes() {
        let disk = DiskFixture::new();
        let mut journal = disk.read().unwrap();
        super::super::progress::with_pool(true, &disk.authority, |pool| {
            let mut staged =
                journal.stage_progress(&disk.authority, &disk.config, 0, pool.unwrap())?;
            assert_eq!(staged.records.len(), 4);
            assert!(staged.records.iter().map(|r| r.bytes.len()).sum::<usize>() <= 16 * 1024);
            assert_eq!(disk.read()?.entries[0].disposition, "pending");
            assert!(disk
                .authority
                .metadata(&journal.progress_path(&disk.config, 0))?
                .is_none());
            for disposition in ["prepared", "moved", "delete-intent", "removed"] {
                journal.advance(0, disposition)?;
                staged.publish(&disk.authority, &disk.config, &journal, 0)?;
                assert_eq!(disk.read()?.entries[0].disposition, disposition);
                let actual = disk
                    .authority
                    .read_file_bounded(&journal.progress_path(&disk.config, 0), PROGRESS_BUDGET)?
                    .unwrap();
                assert_eq!(
                    actual,
                    stamped_bounded(&journal.progress_value(&disk.config, 0), PROGRESS_BUDGET)?
                );
            }
            assert!(staged.records.is_empty());
            Ok(())
        })
        .unwrap();
        assert!(no_forecasts(&disk));
        // Root entries forecast only their two actual transitions.
        super::super::progress::with_pool(true, &disk.authority, |pool| {
            let staged = journal.stage_progress(&disk.authority, &disk.config, 1, pool.unwrap())?;
            assert_eq!(staged.records.len(), 2);
            Ok(())
        })
        .unwrap();
        assert!(no_forecasts(&disk));
    }

    #[test]
    fn corrupt_or_swapped_future_refuses_before_replacing_previous_progress() {
        for swap in [false, true] {
            let disk = DiskFixture::new();
            let mut journal = disk.read().unwrap();
            super::super::progress::with_pool(true, &disk.authority, |pool| {
                let mut staged =
                    journal.stage_progress(&disk.authority, &disk.config, 0, pool.unwrap())?;
                journal.advance(0, "prepared")?;
                staged.publish(&disk.authority, &disk.config, &journal, 0)?;
                let path = journal.progress_path(&disk.config, 0);
                let before = disk
                    .authority
                    .read_file_bounded(&path, PROGRESS_BUDGET)?
                    .unwrap();
                let future = &staged.records[0];
                if swap {
                    let staging = disk
                        .path
                        .join("linked-ops")
                        .join(future.staged.staging_name());
                    std::fs::rename(&staging, disk.path.join("held-future")).unwrap();
                    std::fs::write(&staging, &future.bytes).unwrap();
                } else {
                    future.staged.file().write_at(b"!", 0).unwrap();
                }
                journal.advance(0, "moved")?;
                assert!(staged
                    .publish(&disk.authority, &disk.config, &journal, 0)
                    .is_err());
                assert_eq!(
                    disk.authority
                        .read_file_bounded(&path, PROGRESS_BUDGET)?
                        .unwrap(),
                    before
                );
                assert_eq!(disk.read()?.entries[0].disposition, "prepared");
                Ok(())
            })
            .unwrap();
            assert!(no_forecasts(&disk));
        }
    }

    #[test]
    fn forecast_binding_mismatch_never_publishes_a_sidecar() {
        let disk = DiskFixture::new();
        let mut journal = disk.read().unwrap();
        super::super::progress::with_pool(true, &disk.authority, |pool| {
            let mut staged =
                journal.stage_progress(&disk.authority, &disk.config, 0, pool.unwrap())?;
            journal.advance(0, "prepared")?;
            journal.generation += 1;
            assert!(staged
                .publish(&disk.authority, &disk.config, &journal, 0)
                .is_err());
            assert_eq!(disk.read()?.entries[0].disposition, "pending");
            assert!(disk
                .authority
                .metadata(&journal.progress_path(&disk.config, 0))?
                .is_none());
            Ok(())
        })
        .unwrap();
        assert!(no_forecasts(&disk));
    }

    #[test]
    fn changed_staging_parent_and_store_binding_refuse() {
        for rename_root in [false, true] {
            let disk = DiskFixture::new();
            let mut journal = disk.read().unwrap();
            let result = super::super::progress::with_pool(true, &disk.authority, |pool| {
                let mut staged =
                    journal.stage_progress(&disk.authority, &disk.config, 0, pool.unwrap())?;
                if rename_root {
                    let detached = disk.path.with_extension("detached");
                    std::fs::rename(&disk.path, &detached).unwrap();
                    std::fs::create_dir(&disk.path).unwrap();
                    journal.advance(0, "prepared")?;
                    let result = staged.publish(&disk.authority, &disk.config, &journal, 0);
                    std::fs::remove_dir(&disk.path).unwrap();
                    std::fs::rename(detached, &disk.path).unwrap();
                    assert!(result.is_err());
                } else {
                    std::fs::rename(
                        disk.path.join("linked-ops"),
                        disk.path.join("old-linked-ops"),
                    )
                    .unwrap();
                    std::fs::create_dir(disk.path.join("linked-ops")).unwrap();
                    journal.advance(0, "prepared")?;
                    let result = staged.publish(&disk.authority, &disk.config, &journal, 0);
                    std::fs::remove_dir(disk.path.join("linked-ops")).unwrap();
                    std::fs::rename(
                        disk.path.join("old-linked-ops"),
                        disk.path.join("linked-ops"),
                    )
                    .unwrap();
                    assert!(result.is_err());
                }
                Ok(())
            });
            result.unwrap();
            assert_eq!(disk.read().unwrap().entries[0].disposition, "pending");
            assert!(no_forecasts(&disk));
        }
    }

    #[test]
    fn stage_path_error_and_worker_error_or_panic_publish_nothing() {
        let disk = DiskFixture::new();
        let journal = disk.read().unwrap();
        for panic in [false, true] {
            let sync: fn(&StagedPublication<'_, PlatformDir>) -> Result<(), CheckpointError> =
                if panic {
                    |_| panic!("injected progress sync panic")
                } else {
                    |_| Err(failure("injected progress sync error"))
                };
            let result =
                super::super::progress::with_pool_for_test(&disk.authority, sync, |pool| {
                    journal
                        .stage_progress(&disk.authority, &disk.config, 0, pool.unwrap())
                        .map(|_| ())
                });
            assert!(result.is_err());
            assert_eq!(disk.read().unwrap().entries[0].disposition, "pending");
            assert!(no_forecasts(&disk));
        }
        // No permission-dependent control: a regular file at the required
        // staging parent fails on root and ordinary test users alike.
        std::fs::rename(disk.path.join("linked-ops"), disk.path.join("saved")).unwrap();
        std::fs::write(disk.path.join("linked-ops"), b"not a directory").unwrap();
        let result = super::super::progress::with_pool(true, &disk.authority, |pool| {
            journal
                .stage_progress(&disk.authority, &disk.config, 0, pool.unwrap())
                .map(|_| ())
        });
        assert!(result.is_err());
        std::fs::remove_file(disk.path.join("linked-ops")).unwrap();
        std::fs::rename(disk.path.join("saved"), disk.path.join("linked-ops")).unwrap();
        assert_eq!(disk.read().unwrap().entries[0].disposition, "pending");
        assert!(no_forecasts(&disk));
    }

    #[test]
    fn legacy_v2_progress_stays_full_journal_and_preserves_exact_outcomes() {
        let disk = DiskFixture::with_format(2);
        let mut journal = disk.read().unwrap();
        assert_eq!(journal.format, 2);
        for disposition in ["prepared", "moved", "delete-intent"] {
            journal.advance(0, disposition).unwrap();
            journal
                .write_progress(&disk.authority, &disk.config, 0)
                .unwrap();
            assert!(!disk
                .path
                .join(journal.progress_path(&disk.config, 0))
                .exists());
            let aggregate = read_stamped(&disk.authority, &journal_path(&disk.config)).unwrap();
            assert_eq!(aggregate.get("version"), Some(&JsonValue::Int(2)));
            assert_eq!(disk.read().unwrap().entries[0].disposition, disposition);
        }
        // v2 authority never consumes sidecars, even ones a newer writer would
        // reject. Its full aggregate remains the complete source of outcomes.
        disk.authority
            .durable_write(
                &journal.progress_path(&disk.config, 0),
                b"not v2 authority",
                PublishOptions::DURABLE,
            )
            .unwrap();
        journal.state = "preserved".into();
        for _ in 0..2 {
            journal.write(&disk.authority, &disk.config).unwrap();
            let preserved = disk.read().unwrap();
            assert_eq!(preserved.format, 2);
            assert_eq!(preserved.state, "preserved");
            assert_eq!(preserved.entries[0].disposition, "delete-intent");
            assert_eq!(preserved.entries[1].disposition, "pending");
        }
    }

    #[test]
    fn journal_format_is_bound_to_plan_and_v3_has_distinct_membership_digest() {
        let (config, mut journal) = fixture();
        let v3 = journal.value(&config).unwrap();
        journal.format = 2;
        let v2 = journal.value(&config).unwrap();
        assert_ne!(v3.get("plan_digest"), v2.get("plan_digest"));
        assert!(Journal::decode(&v2, &v3, &config).is_err());
        assert!(Journal::decode(&v3, &v2, &config).is_err());
        let mut unknown = v3;
        unknown.set("version", JsonValue::Int(4));
        assert!(Journal::decode(&unknown, &unknown, &config).is_err());
    }

    #[test]
    fn entry_progress_preserves_uncertainty_without_rewriting_full_inventory() {
        let disk = DiskFixture::new();
        let aggregate = std::fs::read(disk.path.join(journal_path(&disk.config))).unwrap();
        let mut journal = disk.read().unwrap();
        assert!(!journal.plan_integrity.is_empty());
        for disposition in ["prepared", "moved", "delete-intent", "removed"] {
            journal.entries[0].disposition = disposition.into();
            journal
                .write_progress(&disk.authority, &disk.config, 0)
                .unwrap();
            let replayed = disk.read().unwrap();
            assert_eq!(replayed.entries[0].disposition, disposition);
            assert_eq!(replayed.entries[1].disposition, "pending");
            assert_eq!(replayed.state, "active");
            assert_eq!(
                std::fs::read(disk.path.join(journal_path(&disk.config))).unwrap(),
                aggregate
            );
            assert!(
                std::fs::metadata(disk.path.join(journal.progress_path(&disk.config, 0)))
                    .unwrap()
                    .len()
                    < 1024
            );
        }
        // Losing a progress file loses acknowledgement. A source/slot being
        // absent is never consulted, and therefore can never promote removal.
        std::fs::remove_file(disk.path.join(journal.progress_path(&disk.config, 0))).unwrap();
        assert_eq!(disk.read().unwrap().entries[0].disposition, "pending");
    }

    #[test]
    fn corrupt_stale_cross_operation_and_wrong_kind_progress_refuse() {
        let disk = DiskFixture::new();
        let mut journal = disk.read().unwrap();
        journal.entries[0].disposition = "moved".into();
        let valid = journal.progress_value(&disk.config, 0);
        for key in [
            "version",
            "instance_id",
            "operation_id",
            "plan_integrity",
            "plan_digest",
            "pin_generation",
            "entry_key",
            "disposition",
        ] {
            let mut wrong = valid.clone();
            wrong.set(key, JsonValue::from("wrong"));
            disk.put_progress(&journal, 0, &wrong);
            assert!(
                disk.read().is_err(),
                "wrong {key} must refuse even with valid integrity"
            );
        }
        let mut wrong_kind = valid.clone();
        wrong_kind.set("disposition", JsonValue::from("root-intent"));
        disk.put_progress(&journal, 0, &wrong_kind);
        assert!(disk.read().is_err());
        disk.authority
            .durable_write(
                &journal.progress_path(&disk.config, 0),
                b"corrupt",
                PublishOptions::DURABLE,
            )
            .unwrap();
        assert!(disk.read().is_err());
        disk.put_progress(&journal, 0, &valid);
        assert_eq!(disk.read().unwrap().entries[0].disposition, "moved");
        // A full aggregate can also come from an older executor version.
        journal.entries[0].disposition = "delete-intent".into();
        journal.write(&disk.authority, &disk.config).unwrap();
        assert!(
            disk.read().is_err(),
            "stale progress must not regress full aggregate"
        );
    }

    #[test]
    fn full_terminal_materialization_and_preserve_retry_keep_exact_outcomes() {
        let disk = DiskFixture::new();
        let mut journal = disk.read().unwrap();
        journal.entries[0].disposition = "prepared".into();
        journal
            .write_progress(&disk.authority, &disk.config, 0)
            .unwrap();
        let stale = journal.progress_value(&disk.config, 0);
        journal = disk.read().unwrap();
        journal.state = "preserved".into();
        for _ in 0..2 {
            journal.write(&disk.authority, &disk.config).unwrap();
            journal = disk.read().unwrap();
            assert_eq!(journal.state, "preserved");
            assert_eq!(journal.entries[0].disposition, "prepared");
            assert_eq!(journal.entries[1].disposition, "pending");
        }
        let disk = DiskFixture::new();
        let mut journal = disk.read().unwrap();
        // A completed aggregate is still the full independent pin-release
        // verifier input. Sidecars cannot change that terminal evidence.
        for index in 0..journal.entries.len() {
            journal.entries[index].disposition = "removed".into();
            journal
                .write_progress(&disk.authority, &disk.config, index)
                .unwrap();
        }
        journal.state = "complete".into();
        journal.write(&disk.authority, &disk.config).unwrap();
        let aggregate = read_stamped(&disk.authority, &journal_path(&disk.config)).unwrap();
        let plan = read_stamped(&disk.authority, &plan_path(&disk.config)).unwrap();
        assert!(Journal::decode(&aggregate, &plan, &disk.config)
            .unwrap()
            .entries
            .iter()
            .all(|entry| entry.disposition == "removed"));
        assert_eq!(disk.read().unwrap().state, "complete");
        disk.put_progress(&journal, 0, &stale);
        assert!(
            disk.read().is_err(),
            "stale sidecars cannot roll back terminal evidence"
        );
        std::fs::remove_file(disk.path.join(journal.progress_path(&disk.config, 0))).unwrap();
        assert_eq!(disk.read().unwrap().entries[0].disposition, "removed");
    }

    #[test]
    fn linked_plan_byte_budgets_are_independent_of_count_and_progress_budgets() {
        let (config, journal) = fixture();
        let mut object = journal.value(&config).unwrap();
        object.set(
            "bounded_fixture_padding",
            JsonValue::from("x".repeat(1024 * 1024)),
        );
        assert!(
            stamped(&object).is_ok(),
            "v3 permits a bounded plan over 1MiB"
        );
        object.set("version", JsonValue::Int(2));
        assert!(
            stamped(&object).is_err(),
            "v2 keeps its original 1MiB budget"
        );
        object.set("version", JsonValue::Int(3));
        object.set(
            "bounded_fixture_padding",
            JsonValue::from("x".repeat(4 * 1024 * 1024)),
        );
        assert!(
            stamped(&object).is_err(),
            "v3 refuses above 4MiB even at three entries"
        );
        assert!(stamped_bounded(&object, PROGRESS_BUDGET).is_err());
    }

    #[test]
    fn fresh_progress_writer_rejects_regression_skips_and_terminal_effects() {
        let (_, mut journal) = fixture();
        assert!(journal.advance(0, "removed").is_err());
        assert!(journal.advance(0, "root-intent").is_err());
        for disposition in [
            "prepared",
            "moved",
            "delete-intent",
            "delete-intent",
            "removed",
        ] {
            journal.advance(0, disposition).unwrap();
        }
        assert!(journal.advance(0, "prepared").is_err());
        assert!(journal.advance(1, "prepared").is_err());
        journal.advance(1, "root-intent").unwrap();
        journal.advance(1, "removed").unwrap();
        journal.state = "preserved".into();
        assert!(journal.advance(2, "root-intent").is_err());
    }

    #[test]
    fn progress_record_cost_is_independent_of_full_inventory_length() {
        let (config, mut small) = fixture();
        small.plan_integrity = "a".repeat(64);
        small.plan_digest = "b".repeat(64);
        let mut large = small.clone();
        let mut entries = Vec::new();
        for index in 0..MAX_ENTRIES - 2 {
            let mut entry = small.entries[0].clone();
            entry.key = format!("entry-{index:04}");
            entry.path = format!("file-{index:04}.txt");
            entry.record_path = entry.path.clone();
            entry.slot_id = Some(format!("slot-{index:04}"));
            entries.push(entry);
        }
        entries.extend_from_slice(&small.entries[1..]);
        large.entries = entries;
        let small_progress =
            stamped_bounded(&small.progress_value(&config, 0), PROGRESS_BUDGET).unwrap();
        let large_progress =
            stamped_bounded(&large.progress_value(&config, 0), PROGRESS_BUDGET).unwrap();
        assert!(large_progress.len().abs_diff(small_progress.len()) < 16);
        let full = stamped(&large.value(&config).unwrap()).unwrap();
        assert!(full.len() > large_progress.len() * 100);
        assert_eq!(large.entries.len(), MAX_ENTRIES);
        // The larger format's count bound is checked independently of bytes;
        // no caller may use a larger journal allowance to widen legacy v2.
        let mut legacy = large.clone();
        legacy.format = 2;
        assert!(legacy.value(&config).is_err());
        large.entries.push(large.entries[0].clone());
        assert!(large.value(&config).is_err());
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

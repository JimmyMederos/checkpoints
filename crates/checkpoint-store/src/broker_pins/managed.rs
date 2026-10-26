//! Durable immutable-id pin generations. BrokerPins entry points acquire
//! the existing store lock themselves. Never call them while holding it;
//! a scoped RetainedMembership check uses the lock already held by its caller.

use std::collections::BTreeSet;

use checkpoint_format::config::{decode_config, stamp_config, STORE_FILE};
use checkpoint_format::{
    canonical_bytes, parse_json, CheckpointError, ContentHash, JsonObject, JsonValue, RecordId,
    StoreConfig,
};
use checkpoint_fs::{ByteBudget, PlatformRootedDir};
use checkpoint_history::{ObjectKind, Root, RootKind, StoreReader, WalkOutcome};

use super::{pin_error, requires_registry, PinSnapshot, CONFIG_KEY, REGISTRY_FILE};
use crate::lock::{lock_wait, with_lock_on_authority, StoreLock};
use crate::publish::Publisher;
use crate::record::durable_write_via_tmp_verified;

const VERSION: i64 = 1;
const LINKED_VERSION: i64 = 2;
const MAX_OPERATIONS: usize = 256;
const MAX_GENERATIONS: usize = 256;
const MAX_IDS: usize = 4096;
const REGISTRY_BUDGET: ByteBudget = ByteBudget::custom("broker-pin-registry", 1024 * 1024);
const TERMINAL_BUDGET: ByteBudget = ByteBudget::custom("broker-terminal", 1024 * 1024);

mod linked;
pub use linked::linked_plan_digest;

/// A committed generation, suitable for binding a coordinator's durable intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinGeneration {
    pub operation_id: String,
    pub generation: u64,
    /// Sorted immutable checkpoint IDs; this is the union of all prior passes.
    pub checkpoint_ids: Vec<String>,
}

/// An enrolled instance bound to one already-opened store authority.
///
/// Save first, then call `begin`, then persist actionable leaf intents. The
/// save-to-begin interval permits GC: `begin` freshly verifies the entire
/// closure under the store lock and refuses if anything was lost. No source
/// effect is permitted before its successful durable receipt. Locks are not
/// retained between requests. `with_retained_membership` can explicitly
/// retain one across a caller-bounded cohort of leaf effects.
pub struct BrokerPins<'a> {
    publisher: &'a Publisher,
    instance_id: String,
}

/// A callback-scoped retention check under an already held mutation lock.
/// It cannot be constructed, cloned or carried into a later execution.
pub struct RetainedMembership<'a> {
    publisher: &'a Publisher,
    instance_id: &'a str,
    verified: &'a PinGeneration,
}

impl RetainedMembership<'_> {
    /// Fresh authority and exact active-generation checks before each effect.
    /// The caller must still verify the affected rescue bytes and held source.
    pub fn check(&self) -> Result<(), CheckpointError> {
        let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PinMembership);
        let _locked = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PinLocked);
        let authority = self.publisher.rooted();
        authority.revalidate_binding()?;
        let config = read_config(&self.publisher.paths().root, authority)?;
        let registry = load(authority, &config, Some(self.instance_id))?;
        require_membership(&registry, self.verified)
    }
}

fn require_membership(
    registry: &Registry,
    verified: &PinGeneration,
) -> Result<(), CheckpointError> {
    let operation = registry
        .operations
        .iter()
        .find(|operation| operation.id == verified.operation_id)
        .ok_or_else(|| pin_error("unknown broker operation"))?;
    if operation.released || operation.receipt() != *verified {
        return Err(pin_error(
            "verified broker retention changed or was released",
        ));
    }
    Ok(())
}

#[derive(Clone)]
struct Operation {
    id: String,
    released: bool,
    generations: Vec<BTreeSet<String>>,
    linked_plan_digest: Option<String>,
}

struct Registry {
    version: i64,
    instance: String,
    project: String,
    root: String,
    operations: Vec<Operation>,
    integrity: String,
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn field<'a>(object: &'a JsonObject, key: &str) -> Result<&'a str, CheckpointError> {
    object
        .get(key)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| pin_error(format!("broker metadata has no string {key:?}")))
}

fn identity(value: &JsonValue) -> Result<(u64, u64), CheckpointError> {
    let object = value
        .as_object()
        .ok_or_else(|| pin_error("invalid broker plan identity"))?;
    let parse = |key| {
        field(object, key)?
            .parse::<u64>()
            .map_err(|_| pin_error("invalid broker plan identity number"))
    };
    Ok((parse("device")?, parse("inode")?))
}

/// The shared immutable plan projection. Mutable rescue bindings, outcome
/// fields and pin generations are deliberately excluded; original leaf
/// membership and enrolled roots/UID/mount are fixed across all passes.
pub(crate) fn plan_digest(object: &JsonObject) -> Result<String, CheckpointError> {
    if !token(field(object, "instance_id")?) || !token(field(object, "operation_id")?) {
        return Err(pin_error("invalid broker plan instance or operation"));
    }
    for key in ["source_identity", "store_identity", "protected_identity"] {
        identity(
            object
                .get(key)
                .ok_or_else(|| pin_error("missing broker plan identity"))?,
        )?;
    }
    if object
        .get("project_uid")
        .and_then(JsonValue::as_int)
        .and_then(|uid| u32::try_from(uid).ok())
        .is_none()
        || field(object, "mount_id")?.parse::<u64>().is_err()
    {
        return Err(pin_error("invalid broker plan owner or mount"));
    }
    let leaves = object
        .get("leaves")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| pin_error("broker plan has no leaves"))?;
    if leaves.is_empty() || leaves.len() > 256 {
        return Err(pin_error("broker plan leaf bound exceeded"));
    }
    let mut paths = BTreeSet::new();
    let mut slots = BTreeSet::new();
    let mut projected = Vec::new();
    for leaf in leaves {
        let leaf = leaf
            .as_object()
            .ok_or_else(|| pin_error("invalid broker plan leaf"))?;
        let path = field(leaf, "path")?;
        if checkpoint_fs::validate_rel_path(path)?.is_empty() || !paths.insert(path.to_string()) {
            return Err(pin_error("invalid or repeated broker plan leaf path"));
        }
        let slot = field(leaf, "slot_id")?;
        if !token(slot) || !slots.insert(slot.to_string()) {
            return Err(pin_error("invalid or repeated broker plan slot"));
        }
        let observed = leaf
            .get("identity")
            .ok_or_else(|| pin_error("missing broker leaf identity"))?;
        identity(observed)?;
        projected.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(path)),
            ("slot_id", JsonValue::from(slot)),
            ("identity", observed.clone()),
        ])));
    }
    let mut projection = JsonObject::new();
    for key in [
        "instance_id",
        "operation_id",
        "source_identity",
        "store_identity",
        "protected_identity",
        "project_uid",
        "mount_id",
    ] {
        projection.set(
            key,
            object.get(key).expect("validated plan binding").clone(),
        );
    }
    projection.set("leaves", JsonValue::Array(projected));
    checkpoint_format::hash_canonical(&JsonValue::Object(projection))
}

fn read_config(
    root: &std::path::Path,
    authority: &PlatformRootedDir,
) -> Result<StoreConfig, CheckpointError> {
    let bytes = authority
        .read_file_bounded(STORE_FILE, ByteBudget::STORE_CONFIG)?
        .ok_or_else(|| pin_error("managed store configuration is missing"))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| pin_error("managed store configuration is not UTF-8"))?;
    decode_config(text, &root.display().to_string())
}

fn marker(config: &StoreConfig) -> Result<(i64, &str), CheckpointError> {
    let object = config
        .value()
        .get(CONFIG_KEY)
        .and_then(JsonValue::as_object)
        .ok_or_else(|| pin_error("required broker marker is absent or malformed"))?;
    let version = object
        .get("version")
        .and_then(JsonValue::as_int)
        .filter(|version| matches!(*version, VERSION | LINKED_VERSION))
        .ok_or_else(|| pin_error("unsupported broker marker version"))?;
    if field(object, "registry")? != REGISTRY_FILE || !token(field(object, "instance_id")?) {
        return Err(pin_error("unsupported or malformed broker marker"));
    }
    Ok((version, field(object, "instance_id")?))
}

fn read_stamped(
    authority: &PlatformRootedDir,
    rel: &str,
    budget: ByteBudget,
) -> Result<JsonObject, CheckpointError> {
    let bytes = authority
        .read_file_bounded(rel, budget)?
        .ok_or_else(|| pin_error(format!("required broker metadata {rel:?} is missing")))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| pin_error(format!("broker metadata {rel:?} is not UTF-8")))?;
    let object = parse_json(text)?
        .into_object()
        .ok_or_else(|| pin_error("broker metadata is not an object"))?;
    let stamped = stamp_config(&object)?;
    if !matches!(object.get("integrity"), Some(JsonValue::Str(_)))
        || object.get("integrity") != stamped.get("integrity")
    {
        return Err(pin_error(format!(
            "broker metadata {rel:?} failed integrity"
        )));
    }
    Ok(object)
}

fn ids(values: &[JsonValue]) -> Result<BTreeSet<String>, CheckpointError> {
    if values.is_empty() || values.len() > MAX_IDS {
        return Err(pin_error(
            "pin generation has an empty or excessive checkpoint set",
        ));
    }
    let mut result = BTreeSet::new();
    for value in values {
        let id = RecordId::from_json_field(Some(value))?.into_string();
        if !result.insert(id) {
            return Err(pin_error("duplicate checkpoint ID in pin generation"));
        }
    }
    Ok(result)
}

fn supplied_ids(values: &[String]) -> Result<BTreeSet<String>, CheckpointError> {
    ids(&values
        .iter()
        .cloned()
        .map(JsonValue::from)
        .collect::<Vec<_>>())
}

fn load(
    authority: &PlatformRootedDir,
    config: &StoreConfig,
    expected_instance: Option<&str>,
) -> Result<Registry, CheckpointError> {
    if !requires_registry(authority, config)? {
        return Err(pin_error(
            "the enrolled broker marker and registry are missing",
        ));
    }
    let (version, instance) = marker(config)?;
    if expected_instance.is_some_and(|expected| expected != instance) {
        return Err(pin_error("broker instance differs from enrolled identity"));
    }
    let object = read_stamped(authority, REGISTRY_FILE, REGISTRY_BUDGET)?;
    if object.get("version") != Some(&JsonValue::Int(version))
        || field(&object, "instance_id")? != instance
        || Some(field(&object, "project_id")?) != config.project_id()
        || Some(field(&object, "root_id")?) != config.root_id()
    {
        return Err(pin_error(
            "broker registry version or store identity mismatch",
        ));
    }
    let rows = object
        .get("operations")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| pin_error("broker registry operations are malformed"))?;
    if rows.len() > MAX_OPERATIONS {
        return Err(pin_error("broker registry operation bound exceeded"));
    }
    let mut operations = Vec::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        let row = row
            .as_object()
            .ok_or_else(|| pin_error("malformed broker operation"))?;
        let id = field(row, "operation_id")?;
        if !token(id) || !seen.insert(id.to_string()) {
            return Err(pin_error("invalid or repeated broker operation ID"));
        }
        let released = row
            .get("released")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| pin_error("broker operation has no release state"))?;
        let linked_plan_digest = if version == LINKED_VERSION {
            let digest = field(row, "linked_plan_digest")?;
            ContentHash::new(digest.to_string())?;
            Some(digest.to_string())
        } else {
            if row.contains_key("linked_plan_digest") {
                return Err(pin_error(
                    "regular operation contains linked plan authority",
                ));
            }
            None
        };
        let rows = row
            .get("generations")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| pin_error("broker pin generations are malformed"))?;
        if rows.is_empty() || rows.len() > MAX_GENERATIONS {
            return Err(pin_error("broker pin generation bound exceeded"));
        }
        let mut generations: Vec<BTreeSet<String>> = Vec::new();
        for row in rows {
            let set = ids(row
                .as_array()
                .ok_or_else(|| pin_error("invalid pin generation"))?)?;
            if generations
                .last()
                .is_some_and(|prior| !prior.is_subset(&set) || *prior == set)
            {
                return Err(pin_error(
                    "pin extension removed or failed to extend immutable IDs",
                ));
            }
            generations.push(set);
        }
        operations.push(Operation {
            id: id.to_string(),
            released,
            generations,
            linked_plan_digest,
        });
    }
    Ok(Registry {
        version,
        instance: instance.to_string(),
        project: field(&object, "project_id")?.to_string(),
        root: field(&object, "root_id")?.to_string(),
        operations,
        integrity: field(&object, "integrity")?.to_string(),
    })
}

impl Registry {
    fn snapshot(&self) -> PinSnapshot {
        let mut snapshot = PinSnapshot {
            registry_integrity: Some(self.integrity.clone()),
            ..PinSnapshot::default()
        };
        for operation in &self.operations {
            if operation.released {
                continue;
            }
            // Every generation is a validated strict superset of its predecessor.
            for id in operation.generations.last().expect("validated generation") {
                snapshot.checkpoint_ids.insert(id.clone());
                snapshot.roots.push(Root {
                    kind: RootKind::BrokerPin,
                    name: format!(
                        "{}:{}:{}",
                        self.instance,
                        operation.id,
                        operation.generations.len()
                    ),
                    checkpoint_id: id.clone(),
                });
            }
        }
        snapshot
    }

    fn write(&self, publisher: &Publisher) -> Result<(), CheckpointError> {
        let operations = self
            .operations
            .iter()
            .map(|operation| {
                let mut row = JsonObject::from([
                    ("operation_id", JsonValue::from(operation.id.as_str())),
                    ("released", JsonValue::Bool(operation.released)),
                    (
                        "generations",
                        JsonValue::Array(
                            operation
                                .generations
                                .iter()
                                .map(|ids| {
                                    JsonValue::Array(
                                        ids.iter().map(|id| JsonValue::from(id.as_str())).collect(),
                                    )
                                })
                                .collect(),
                        ),
                    ),
                ]);
                if let Some(digest) = &operation.linked_plan_digest {
                    row.set("linked_plan_digest", JsonValue::from(digest.as_str()));
                }
                JsonValue::Object(row)
            })
            .collect();
        let object = JsonObject::from([
            ("version", JsonValue::Int(self.version)),
            ("instance_id", JsonValue::from(self.instance.as_str())),
            ("project_id", JsonValue::from(self.project.as_str())),
            ("root_id", JsonValue::from(self.root.as_str())),
            ("operations", JsonValue::Array(operations)),
        ]);
        let bytes = canonical_bytes(&JsonValue::Object(stamp_config(&object)?))?;
        if bytes.len() as u64 > REGISTRY_BUDGET.bytes {
            return Err(pin_error("broker pin registry byte bound exceeded"));
        }
        durable_write_via_tmp_verified(publisher, REGISTRY_FILE, &bytes, REGISTRY_BUDGET)
    }
}

fn verify_closure(
    root: &std::path::Path,
    authority: &PlatformRootedDir,
    roots: &[Root],
) -> Result<(), CheckpointError> {
    let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PinClosure);
    let store = StoreReader::from_authority(root, authority)?;
    let config = read_config(root, authority)?;
    for root in roots {
        let record = store
            .records
            .read(&RecordId::new(root.checkpoint_id.clone())?)
            .map_err(crate::record::flatten)?;
        if record.project_id() != config.project_id() || record.root_id() != config.root_id() {
            return Err(pin_error(
                "pinned checkpoint belongs to a different project or root",
            ));
        }
    }
    let reachable = match store.reachable(roots).map_err(crate::record::flatten)? {
        WalkOutcome::Complete(reachable) => reachable,
        WalkOutcome::CannotTell { reason, .. } => {
            return Err(pin_error(format!(
                "cannot verify pinned rescue closure: {reason}"
            )));
        }
    };
    // Reachability verifies records/manifests but only sizes ordinary blobs.
    // Verify every content address too; do not mistake existence for rescue.
    for object in &reachable.objects {
        if object.kind == ObjectKind::Blob {
            store
                .blobs
                .read_bytes(&ContentHash::new(object.id.clone())?)?;
        }
    }
    authority.revalidate_binding()
}

pub(super) fn gc_snapshot(
    root: &std::path::Path,
    authority: &PlatformRootedDir,
    config: &StoreConfig,
) -> Result<PinSnapshot, CheckpointError> {
    let snapshot = load(authority, config, None)?.snapshot();
    verify_closure(root, authority, &snapshot.roots)?;
    Ok(snapshot)
}

impl Operation {
    fn receipt(&self) -> PinGeneration {
        PinGeneration {
            operation_id: self.id.clone(),
            generation: self.generations.len() as u64,
            checkpoint_ids: self
                .generations
                .last()
                .expect("validated generation")
                .iter()
                .cloned()
                .collect(),
        }
    }
}

impl<'a> BrokerPins<'a> {
    /// Opt in an initialized, still-empty fresh fixture store. There is no
    /// overwrite/reset path. Provision B-private access before this call.
    pub fn enable_fresh(
        publisher: &'a Publisher,
        instance_id: &str,
    ) -> Result<Self, CheckpointError> {
        Self::enable_version(publisher, instance_id, VERSION)
    }

    fn enable_version(
        publisher: &'a Publisher,
        instance_id: &str,
        version: i64,
    ) -> Result<Self, CheckpointError> {
        if !token(instance_id) {
            return Err(pin_error("invalid broker instance ID"));
        }
        let root = &publisher.paths().root;
        let authority = publisher.rooted();
        with_lock_on_authority(root, authority, "broker-pin-enable", |_| {
            let config = read_config(root, authority)?;
            if config.value().contains_key(CONFIG_KEY)
                || authority.metadata(REGISTRY_FILE)?.is_some()
            {
                return Err(pin_error(
                    "broker enrollment already exists or is incomplete; refusing reset",
                ));
            }
            let store = StoreReader::from_authority(root, authority)?;
            if !store
                .records
                .list_ids()
                .map_err(crate::record::flatten)?
                .is_empty()
                || !authority
                    .read_dir("records")?
                    .unwrap_or_default()
                    .is_empty()
                || !store
                    .heads
                    .list()
                    .map_err(crate::record::flatten)?
                    .is_empty()
                || !authority.read_dir("heads")?.unwrap_or_default().is_empty()
                || !authority
                    .read_dir("objects")?
                    .unwrap_or_default()
                    .is_empty()
                || !authority.read_dir("gc")?.unwrap_or_default().is_empty()
                || authority.metadata("journal.jsonl")?.is_some()
                || authority.metadata("current-head.json")?.is_some()
                || authority.metadata("broker-ops")?.is_some()
                || authority.metadata("linked-ops")?.is_some()
                || (version == LINKED_VERSION && authority.metadata("workspaces")?.is_some())
                || authority.metadata("restore")?.is_some()
            {
                return Err(pin_error("broker enrollment requires a fresh empty store"));
            }
            let registry = Registry {
                version,
                instance: instance_id.to_string(),
                project: config
                    .project_id()
                    .ok_or_else(|| pin_error("store has no project ID"))?
                    .to_string(),
                root: config
                    .root_id()
                    .ok_or_else(|| pin_error("store has no root ID"))?
                    .to_string(),
                operations: Vec::new(),
                integrity: String::new(),
            };
            registry.write(publisher)?;
            checkpoint_format::seam::broker_pin_crash_point("broker-pins:registry-before-marker");
            let mut object = config.value().clone();
            object.set(
                CONFIG_KEY,
                JsonValue::Object(JsonObject::from([
                    ("version", JsonValue::Int(version)),
                    ("instance_id", JsonValue::from(instance_id)),
                    ("registry", JsonValue::from(REGISTRY_FILE)),
                ])),
            );
            let bytes = canonical_bytes(&JsonValue::Object(stamp_config(&object)?))?;
            durable_write_via_tmp_verified(publisher, STORE_FILE, &bytes, ByteBudget::STORE_CONFIG)
        })?;
        Self::open(publisher, instance_id)
    }

    /// Restart binds the independently enrolled instance, never initializes.
    pub fn open(publisher: &'a Publisher, instance_id: &str) -> Result<Self, CheckpointError> {
        let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PinOpen);
        let pins = Self {
            publisher,
            instance_id: instance_id.to_string(),
        };
        pins.locked("broker-pin-open", |registry, authority| {
            verify_closure(
                &publisher.paths().root,
                authority,
                &registry.snapshot().roots,
            )
        })?;
        Ok(pins)
    }

    fn locked<T>(
        &self,
        command: &str,
        f: impl FnOnce(&mut Registry, &PlatformRootedDir) -> Result<T, CheckpointError>,
    ) -> Result<T, CheckpointError> {
        let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PinLocked);
        let root = &self.publisher.paths().root;
        let authority = self.publisher.rooted();
        with_lock_on_authority(root, authority, command, |_| {
            authority.revalidate_binding()?;
            let config = read_config(root, authority)?;
            let mut registry = load(authority, &config, Some(&self.instance_id))?;
            f(&mut registry, authority)
        })
    }

    /// Register before any leaf effect. Identical retries return generation 1;
    /// a conflicting or released operation ID cannot be reused.
    pub fn begin(
        &self,
        operation_id: &str,
        checkpoint_ids: &[String],
    ) -> Result<PinGeneration, CheckpointError> {
        self.begin_protocol(operation_id, checkpoint_ids, false)
    }

    fn begin_protocol(
        &self,
        operation_id: &str,
        checkpoint_ids: &[String],
        linked: bool,
    ) -> Result<PinGeneration, CheckpointError> {
        if !token(operation_id) {
            return Err(pin_error("invalid broker operation ID"));
        }
        let set = supplied_ids(checkpoint_ids)?;
        self.locked("broker-pin-begin", |registry, authority| {
            let expected_version = if linked { LINKED_VERSION } else { VERSION };
            if registry.version != expected_version {
                return Err(pin_error(
                    "pin begin uses the wrong regular/linked protocol",
                ));
            }
            let linked_plan_digest = if linked {
                let (plan, digest) = linked::load_plan(registry, authority, operation_id)?;
                let planned_ids = plan
                    .get("checkpoint_ids")
                    .and_then(JsonValue::as_array)
                    .ok_or_else(|| pin_error("linked plan has no initial checkpoint union"))?;
                if ids(planned_ids)? != set {
                    return Err(pin_error(
                        "linked begin differs from the immutable initial checkpoint union",
                    ));
                }
                Some(digest)
            } else {
                None
            };
            if let Some(operation) = registry
                .operations
                .iter()
                .find(|operation| operation.id == operation_id)
            {
                if operation.released
                    || operation.generations.len() != 1
                    || operation.generations[0] != set
                    || operation.linked_plan_digest != linked_plan_digest
                {
                    return Err(pin_error("conflicting or released broker operation ID"));
                }
                verify_closure(
                    &self.publisher.paths().root,
                    authority,
                    &registry.snapshot().roots,
                )?;
                return Ok(operation.receipt());
            }
            if registry.operations.len() >= MAX_OPERATIONS {
                return Err(pin_error("broker operation bound exceeded"));
            }
            registry.operations.push(Operation {
                id: operation_id.to_string(),
                released: false,
                generations: vec![set],
                linked_plan_digest,
            });
            verify_closure(
                &self.publisher.paths().root,
                authority,
                &registry.snapshot().roots,
            )?;
            registry.write(self.publisher)?;
            checkpoint_format::seam::broker_pin_crash_point(
                "broker-pins:begin-durable-before-return",
            );
            Ok(registry
                .operations
                .last()
                .expect("inserted operation")
                .receipt())
        })
    }

    /// Extend the immutable-ID union before a later pass becomes actionable.
    /// A retry against the preceding generation is accepted only if its exact
    /// union is the already committed next generation.
    pub fn extend(
        &self,
        operation_id: &str,
        expected_generation: u64,
        added_ids: &[String],
    ) -> Result<PinGeneration, CheckpointError> {
        let added = supplied_ids(added_ids)?;
        self.locked("broker-pin-extend", |registry, authority| {
            let index = registry
                .operations
                .iter()
                .position(|operation| operation.id == operation_id)
                .ok_or_else(|| pin_error("unknown broker operation"))?;
            let operation = &mut registry.operations[index];
            if operation.released || expected_generation == 0 {
                return Err(pin_error("released or invalid pin generation"));
            }
            let prior_index = usize::try_from(expected_generation - 1)
                .map_err(|_| pin_error("invalid pin generation"))?;
            let prior = operation
                .generations
                .get(prior_index)
                .ok_or_else(|| pin_error("pin generation mismatch"))?;
            let union: BTreeSet<String> = prior.union(&added).cloned().collect();
            if union.len() > MAX_IDS {
                return Err(pin_error("broker checkpoint bound exceeded"));
            }
            if operation.generations.len() as u64 == expected_generation + 1
                && operation.generations.last() == Some(&union)
            {
                let receipt = operation.receipt();
                verify_closure(
                    &self.publisher.paths().root,
                    authority,
                    &registry.snapshot().roots,
                )?;
                return Ok(receipt);
            }
            if operation.generations.len() as u64 != expected_generation
                || union == *prior
                || operation.generations.len() >= MAX_GENERATIONS
            {
                return Err(pin_error("pin extension generation or membership mismatch"));
            }
            operation.generations.push(union);
            verify_closure(
                &self.publisher.paths().root,
                authority,
                &registry.snapshot().roots,
            )?;
            registry.write(self.publisher)?;
            checkpoint_format::seam::broker_pin_crash_point(
                "broker-pins:extend-durable-before-return",
            );
            Ok(registry.operations[index].receipt())
        })
    }

    /// Return active membership only after freshly verifying its complete
    /// rescue closure under the mutation lock. This is not a content freeze:
    /// the coordinator must still do the final held-source comparison.
    pub fn snapshot(&self, operation_id: &str) -> Result<PinGeneration, CheckpointError> {
        self.locked("broker-pin-snapshot", |registry, authority| {
            let operation = registry
                .operations
                .iter()
                .find(|operation| operation.id == operation_id)
                .ok_or_else(|| pin_error("unknown broker operation"))?;
            if operation.released {
                return Err(pin_error("broker operation is released"));
            }
            verify_closure(
                &self.publisher.paths().root,
                authority,
                &registry.snapshot().roots,
            )?;
            Ok(operation.receipt())
        })
    }

    /// Recheck active retention under the mutation lock without rereading the
    /// archive closure. This is NOT a rescue verification or new admission.
    /// A coordinator may use it between effects only after `snapshot` has
    /// verified the exact same generation in this execution, while immutable
    /// B-private CAS and pin-aware GC remain the only store mutation paths.
    /// The affected leaf's rescue bytes still need verification before removal.
    pub fn retained_membership(&self, verified: &PinGeneration) -> Result<(), CheckpointError> {
        let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PinMembership);
        self.locked("broker-pin-retained", |registry, _| {
            require_membership(registry, verified)
        })
    }

    /// Exclude GC, extension and release during a caller-bounded effect cohort.
    /// Admission requires a closure-verified generation from this execution;
    /// call `check` again before every effect. Do not call locking store APIs
    /// inside the callback. Normal/refusal release semantics match `locked`.
    /// Panic or process death promises no cleanup: pins and conservative
    /// journals remain authoritative and the existing stale-lock rules apply.
    pub fn with_retained_membership<T>(
        &self,
        verified: &PinGeneration,
        f: impl FnOnce(&RetainedMembership<'_>) -> Result<T, CheckpointError>,
    ) -> Result<T, CheckpointError> {
        let root = &self.publisher.paths().root;
        let authority = self.publisher.rooted();
        let mut lock = {
            // Time acquisition separately from callback journal/source work.
            let _profile =
                checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PinMembership);
            let _locked = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PinLocked);
            let mut lock = StoreLock::new_on_authority(root, authority)?;
            lock.acquire_waiting("broker-pin-retained-cohort", lock_wait())?;
            lock
        };
        let retained = RetainedMembership {
            publisher: self.publisher,
            instance_id: &self.instance_id,
            verified,
        };
        let outcome = retained.check().and_then(|()| f(&retained));
        let release = {
            let _profile =
                checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PinMembership);
            let _locked = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::PinLocked);
            lock.release()
        };
        match (outcome, release) {
            (work, Ok(_)) => work,
            (Ok(_), Err(release)) => Err(release),
            (Err(work), Err(_)) => Err(work),
        }
    }

    /// Release only after the coordinator's fixed, integrity-stamped terminal
    /// receipt is durable. Retained/unknown/prepared leaves never release a pin.
    /// Tombstones remain permanently within the bounded registry.
    pub fn finish(&self, operation_id: &str) -> Result<PinGeneration, CheckpointError> {
        if !token(operation_id) {
            return Err(pin_error("invalid broker operation ID"));
        }
        self.locked("broker-pin-finish", |registry, authority| {
            if registry.version != VERSION {
                return Err(pin_error(
                    "regular finish cannot discharge linked parent pins",
                ));
            }
            let index = registry
                .operations
                .iter()
                .position(|operation| operation.id == operation_id)
                .ok_or_else(|| pin_error("unknown broker operation"))?;
            let receipt = registry.operations[index].receipt();
            let terminal = read_stamped(
                authority,
                &format!("broker-ops/{operation_id}.json"),
                TERMINAL_BUDGET,
            )?;
            let plan = read_stamped(
                authority,
                &format!("broker-ops/{operation_id}.plan.json"),
                TERMINAL_BUDGET,
            )?;
            let digest = plan_digest(&plan)?;
            let store_identity = authority.identity();
            if plan.get("version") != Some(&JsonValue::Int(VERSION))
                || field(&plan, "instance_id")? != self.instance_id
                || field(&plan, "operation_id")? != operation_id
                || field(&plan, "project_id")? != registry.project
                || field(&plan, "plan_digest")? != digest
                || identity(
                    plan.get("store_identity")
                        .ok_or_else(|| pin_error("missing enrolled store identity"))?,
                )? != (store_identity.device, store_identity.inode)
                || field(&terminal, "plan_digest")? != digest
                || plan_digest(&terminal)? != digest
            {
                return Err(pin_error(
                    "terminal outcomes do not cover the exact immutable enrolled plan",
                ));
            }
            if terminal.get("version") != Some(&JsonValue::Int(VERSION))
                || field(&terminal, "instance_id")? != self.instance_id
                || field(&terminal, "operation_id")? != operation_id
                || field(&terminal, "project_id")? != registry.project
                || terminal.get("pin_generation")
                    != Some(&JsonValue::Int(receipt.generation as i64))
                || field(&terminal, "state")? != "complete"
            {
                return Err(pin_error(
                    "coordinator receipt is not terminal for this pin generation",
                ));
            }
            let terminal_ids = terminal
                .get("checkpoint_ids")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| pin_error("terminal receipt has no immutable checkpoint IDs"))?;
            if ids(terminal_ids)?.into_iter().collect::<Vec<_>>() != receipt.checkpoint_ids {
                return Err(pin_error(
                    "terminal receipt names a different immutable checkpoint union",
                ));
            }
            let leaves = terminal
                .get("leaves")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| pin_error("terminal receipt has no leaf outcomes"))?;
            if leaves.is_empty() || leaves.len() > 256 {
                return Err(pin_error("terminal leaf bound exceeded"));
            }
            let mut slots = BTreeSet::new();
            for leaf in leaves {
                let leaf = leaf
                    .as_object()
                    .ok_or_else(|| pin_error("invalid terminal leaf"))?;
                let slot = field(leaf, "slot_id")?;
                if !token(slot)
                    || !slots.insert(slot.to_string())
                    || !matches!(field(leaf, "disposition")?, "removed" | "returned")
                {
                    return Err(pin_error(
                        "coordinator receipt contains a nonterminal or repeated leaf",
                    ));
                }
            }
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

#[cfg(test)]
mod tests;

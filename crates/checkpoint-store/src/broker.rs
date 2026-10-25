//! Explicit, unshipped Linux transaction prototype.
//!
//! The embedding B process supplies enrollment identities from a trusted
//! supervisor. This is not an IPC service or an ordinary `ws reclaim` route.
//! No source pathname is replayed on restart. Ambiguous moves retain data and
//! pins; only durable MOVED authority permits a fresh protected-slot removal.

mod journal;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use checkpoint_capture::{CaptureRequest, IgnoreSet};
use checkpoint_format::{CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_fs::broker::{ProtectedRoot, Registration};
use checkpoint_fs::{EntryKind, HandleIdentity, PlatformRootedDir};
use checkpoint_history::StoreReader;

use crate::broker_pins::{BrokerPins, PinGeneration};
use crate::{checkpoint, CheckpointArgs, Publisher};
use journal::{Journal, Leaf};

pub const MAX_LEAVES: usize = 256;
const MAX_ENTRIES: usize = 1024;

/// Frozen enrollment, supplied by the trusted embedding process on every
/// restart. Current path observations are never substituted for these IDs.
#[derive(Clone, Debug)]
pub struct BrokerConfig {
    pub store: PathBuf,
    pub source: PathBuf,
    pub protected: PathBuf,
    pub store_identity: HandleIdentity,
    pub source_identity: HandleIdentity,
    pub protected_identity: HandleIdentity,
    pub instance_id: String,
    pub operation_id: String,
    pub project_id: String,
    pub project_uid: u32,
    pub trusted_admin_uid: u32,
    pub mount_id: u64,
}

/// An operation's exclusive executor. GC uses its independent store lock and
/// can run while this guard is held. Dropping a session never deletes data.
pub struct BrokerSession {
    config: BrokerConfig,
    publisher: Publisher,
    source: PlatformRootedDir,
    protected: ProtectedRoot,
    _store_boundary: ProtectedRoot,
    _executor: File,
    admission: RefCell<Option<Vec<File>>>,
    applied: Cell<bool>,
}

pub(super) fn failure(code: &'static str, message: &str) -> CheckpointError {
    checkpoint_format::error::refusal(code, message, JsonObject::new())
}

fn flatten(e: checkpoint_history::error::Error) -> CheckpointError {
    e.into_checkpoint("broker recovery authority")
}

impl BrokerSession {
    /// Open an already initialized, explicitly pin-enrolled, B-private store.
    /// Enrollment itself is separate; this method cannot initialize lost pins.
    pub fn open(config: BrokerConfig) -> Result<Self, CheckpointError> {
        journal::valid_operation(&config.operation_id)?;
        for p in [&config.store, &config.source, &config.protected] {
            if !p.is_absolute() {
                return Err(failure(
                    "broker/enrollment",
                    "enrolled paths must be absolute",
                ));
            }
        }
        if config.store.starts_with(&config.source)
            || config.source.starts_with(&config.store)
            || config.protected.starts_with(&config.source)
            || config.source.starts_with(&config.protected)
            || config.protected.starts_with(&config.store)
            || config.store.starts_with(&config.protected)
        {
            return Err(failure(
                "broker/enrollment",
                "source, store and protected roots must be disjoint",
            ));
        }
        let registration = |protected_identity| Registration {
            project_uid: config.project_uid,
            trusted_admin_uid: config.trusted_admin_uid,
            mount_id: config.mount_id,
            protected_identity,
            source_identity: config.source_identity,
        };
        let store_boundary =
            ProtectedRoot::open(&config.store, registration(config.store_identity))?;
        let protected =
            ProtectedRoot::open(&config.protected, registration(config.protected_identity))?;
        let mut source = PlatformRootedDir::open(&config.source)?;
        source.refuse_mount_crossing();
        if source.identity() != config.source_identity {
            return Err(failure(
                "broker/enrollment",
                "source root differs from enrollment",
            ));
        }
        let publisher = Publisher::open(&config.store)?;
        if publisher.rooted().identity() != config.store_identity {
            return Err(failure(
                "broker/enrollment",
                "publisher root differs from enrollment",
            ));
        }
        let config_bytes = publisher
            .rooted()
            .read_file_bounded("store.json", checkpoint_fs::ByteBudget::STORE_CONFIG)?
            .ok_or_else(|| failure("broker/enrollment", "missing store configuration"))?;
        let store_config = checkpoint_format::config::decode_config(
            std::str::from_utf8(&config_bytes)
                .map_err(|_| failure("broker/enrollment", "invalid configuration UTF-8"))?,
            &config.store.display().to_string(),
        )?;
        if store_config.project_id() != Some(config.project_id.as_str()) {
            return Err(failure(
                "broker/enrollment",
                "project differs from enrolled store",
            ));
        }
        BrokerPins::open(&publisher, &config.instance_id)?;
        publisher.rooted().ensure_dir_all("broker-ops")?;
        publisher
            .rooted()
            .create_file_exclusive_durable("broker-ops/executor.guard", b"")?;
        let executor = publisher
            .rooted()
            .open_regular_file("broker-ops/executor.guard")?
            .ok_or_else(|| failure("broker/executor", "executor guard vanished"))?;
        executor.try_lock().map_err(|_| {
            failure(
                "broker/executor-held",
                "another broker executor owns this store",
            )
        })?;
        Ok(Self {
            config,
            publisher,
            source,
            protected,
            _store_boundary: store_boundary,
            _executor: executor,
            admission: RefCell::new(None),
            applied: Cell::new(false),
        })
    }

    fn pins(&self) -> Result<BrokerPins<'_>, CheckpointError> {
        BrokerPins::open(&self.publisher, &self.config.instance_id)
    }

    fn journal(&self) -> Result<Journal, CheckpointError> {
        Journal::read(&self.publisher, &self.config)?.ok_or_else(|| {
            failure(
                "broker/operation-missing",
                "no durable transaction; inspect pins for an interrupted admission",
            )
        })
    }

    fn validate_pin(&self, journal: &Journal) -> Result<PinGeneration, CheckpointError> {
        let pin = self.pins()?.snapshot(&self.config.operation_id)?;
        let mut actual = pin.checkpoint_ids.clone();
        actual.sort();
        let mut expected = journal.checkpoint_ids.clone();
        expected.sort();
        if pin.generation != journal.generation || actual != expected {
            return Err(failure(
                "broker/pin-generation",
                "pin and operation generations differ; retain all data",
            ));
        }
        Ok(pin)
    }

    // A pin extension commits before the journal can acknowledge it. A fresh
    // validated superset is safe to adopt; it never changes any leaf's rescue
    // expectation or promotes uncertain move authority. Rollback/subtraction
    // still refuses, and released operations cannot be revived.
    fn reconcile_pin(&self, journal: &mut Journal) -> Result<(), CheckpointError> {
        if journal.state == "complete" {
            return Ok(());
        }
        let pin = self.pins()?.snapshot(&self.config.operation_id)?;
        if pin.generation > journal.generation
            && journal
                .checkpoint_ids
                .iter()
                .all(|id| pin.checkpoint_ids.contains(id))
        {
            journal.generation = pin.generation;
            journal.checkpoint_ids = pin.checkpoint_ids;
            journal.write(&self.publisher, &self.config)?;
        }
        self.validate_pin(journal)?;
        Ok(())
    }

    /// Capture/publication/pin precede every actionable source move intent.
    /// `boundary` is only called outside final comparison→unlink.
    pub fn begin(
        &self,
        now_ms: u64,
        boundary: &dyn Fn(&str),
    ) -> Result<JsonObject, CheckpointError> {
        if Journal::read(&self.publisher, &self.config)?.is_some() {
            return Err(failure(
                "broker/operation-exists",
                "operation already exists; inspect or resume it",
            ));
        }
        self.source.revalidate_binding()?;
        let before = inventory(&self.source)?;
        if before.is_empty() || before.len() > MAX_LEAVES {
            return Err(failure(
                "broker/profile-refused",
                "prototype requires 1–256 ordinary regular files",
            ));
        }
        // Keep the originally observed source inodes live through this
        // process's sole apply. Persisted dev/inode pairs alone do not prevent
        // reuse after process death and cannot authorize a new source move.
        let mut held = Vec::new();
        for (path, expected) in &before {
            let file = self.source.open_regular_file(path)?.ok_or_else(|| {
                failure("broker/source-changed", "source vanished before admission")
            })?;
            let m = file
                .metadata()
                .map_err(|_| failure("broker/source-changed", "cannot inspect held source"))?;
            if (HandleIdentity {
                device: m.dev(),
                inode: m.ino(),
            }) != *expected
            {
                return Err(failure(
                    "broker/source-changed",
                    "source changed before admission",
                ));
            }
            held.push(file);
        }
        let (id, payload) =
            self.capture_checkpoint(&self.config.source, None, now_ms, "initial")?;
        if before != inventory(&self.source)? {
            return Err(failure(
                "broker/source-changed",
                "source membership or identity changed during capture",
            ));
        }
        let rows = capture_rows(&payload)?;
        if rows.len() != before.len() || rows.keys().ne(before.keys()) {
            return Err(failure(
                "broker/capture-incomplete",
                "capture does not cover every admitted source file",
            ));
        }
        boundary("rescue-published");
        let pin = self
            .pins()?
            .begin(&self.config.operation_id, std::slice::from_ref(&id))?;
        boundary("pin-committed");
        let leaves = rows
            .into_iter()
            .enumerate()
            .map(|(i, (path, (hash, size, mode)))| Leaf {
                identity: before[&path],
                record_path: path.clone(),
                path,
                slot_id: format!("{}-{i:04}", self.config.operation_id),
                checkpoint_id: id.clone(),
                hash,
                size,
                mode,
                disposition: "pending".into(),
                error: None,
            })
            .collect();
        let journal = Journal {
            generation: pin.generation,
            checkpoint_ids: pin.checkpoint_ids,
            state: "active".into(),
            leaves,
        };
        journal.write_plan(&self.publisher, &self.config)?;
        journal.write(&self.publisher, &self.config)?;
        self.admission.replace(Some(held));
        boundary("operation-admitted");
        Ok(journal.value(&self.config))
    }

    fn capture_checkpoint(
        &self,
        root: &Path,
        scope: Option<Vec<String>>,
        now_ms: u64,
        suffix: &str,
    ) -> Result<(String, JsonValue), CheckpointError> {
        let ts = crate::iso_ms_utc(
            i64::try_from(now_ms).map_err(|_| failure("broker/clock", "clock is out of range"))?,
        );
        let root_id = checkpoint_capture::root_identity(root);
        let request = CaptureRequest {
            store_root: Some(self.config.store.clone()),
            ignore: Some(IgnoreSet::none()),
            scope_selectors: scope,
            root_id: Some(root_id),
            captured_at: Some(ts.clone()),
            ..CaptureRequest::default()
        };
        let payload = crate::save::captured_files_lane(&self.publisher, root, &request)?;
        capture_rows(&payload)?;
        let head = format!("broker-{}-{suffix}", self.config.operation_id);
        let config_bytes = self
            .publisher
            .rooted()
            .read_file_bounded("store.json", checkpoint_fs::ByteBudget::STORE_CONFIG)?
            .ok_or_else(|| failure("broker/enrollment", "missing store config"))?;
        let config = checkpoint_format::config::decode_config(
            std::str::from_utf8(&config_bytes)
                .map_err(|_| failure("broker/enrollment", "invalid config UTF-8"))?,
            "broker store",
        )?;
        let mut args = CheckpointArgs::new(vec![("files".into(), payload.clone())], &ts);
        args.head = Some(&head);
        args.source_tree = Some(root);
        args.message = Some("Protected transaction rescue (unshipped prototype)");
        let receipt = checkpoint(
            &self.publisher,
            &self.config.project_id,
            config
                .root_id()
                .ok_or_else(|| failure("broker/enrollment", "missing root ID"))?,
            move || now_ms,
            &args,
        )?;
        Ok((receipt.record.id().into_string(), payload))
    }

    fn check_rescue(&self, leaf: &Leaf) -> Result<(), CheckpointError> {
        let reader = StoreReader::from_authority(&self.config.store, self.publisher.rooted())?;
        let record = reader
            .records
            .read(&RecordId::new(&leaf.checkpoint_id)?)
            .map_err(flatten)?;
        let payload = checkpoint_history::lanes::read_manifest(
            &reader.blobs,
            &reader.registry,
            &record,
            "files",
        )
        .map_err(flatten)?;
        let rows = capture_rows(&payload)?;
        if rows.get(&leaf.record_path) != Some(&(leaf.hash.clone(), leaf.size, leaf.mode)) {
            return Err(failure(
                "broker/rescue-mismatch",
                "leaf expectation differs from its immutable rescue",
            ));
        }
        let bytes = reader
            .blobs
            .read_bytes(&checkpoint_format::ContentHash::new(leaf.hash.clone())?)?;
        if bytes.len() as u64 != leaf.size {
            return Err(failure(
                "broker/rescue-mismatch",
                "rescued blob length differs",
            ));
        }
        Ok(())
    }

    /// First explicit execution. Pending paths are freshly rebound to their
    /// originally admitted inode. Restart callers use `resume`, never this
    /// method, so a stored pathname alone never triggers a resumed move.
    pub fn apply(&self, boundary: &dyn Fn(&str)) -> Result<JsonObject, CheckpointError> {
        if self.admission.borrow().is_none() || self.applied.replace(true) {
            return Err(failure("broker/live-admission-required", "source moves require this process's fresh admission; use resume for recorded slots"));
        }
        let mut journal = self.journal()?;
        self.reconcile_pin(&mut journal)?;
        if journal.state != "active" {
            return Err(failure(
                "broker/operation-terminal",
                "operation is complete",
            ));
        }
        self.validate_pin(&journal)?;
        for i in 0..journal.leaves.len() {
            if journal.leaves[i].disposition != "pending" {
                continue;
            }
            self.check_rescue(&journal.leaves[i])?;
            let leaf = journal.leaves[i].clone();
            let prepared =
                self.protected
                    .prepare_regular(&self.source, &leaf.path, &leaf.slot_id)?;
            if prepared.identity() != leaf.identity {
                return Err(failure(
                    "broker/source-changed",
                    "source inode differs from the admitted leaf; no move performed",
                ));
            }
            journal.leaves[i].disposition = "prepared".into();
            journal.write(&self.publisher, &self.config)?;
            boundary("move-intent-durable");
            match prepared.move_into_slot_observed(boundary) {
                Ok(_) => {
                    boundary("moved-before-journal");
                    journal.leaves[i].disposition = "moved".into();
                    journal.write(&self.publisher, &self.config)?;
                    boundary("moved-durable");
                    self.remove_moved(&mut journal, i, boundary)?;
                }
                Err(error) => {
                    journal.leaves[i].disposition = "unknown".into();
                    journal.leaves[i].error = Some(error.code.to_string());
                    journal.write(&self.publisher, &self.config)?;
                    return Err(error);
                }
            }
        }
        Ok(journal.value(&self.config))
    }

    fn remove_moved(
        &self,
        journal: &mut Journal,
        index: usize,
        boundary: &dyn Fn(&str),
    ) -> Result<(), CheckpointError> {
        self.validate_pin(journal)?;
        let leaf = journal.leaves[index].clone();
        self.check_rescue(&leaf)?;
        let Some(mut moved) = self.protected.reopen_slot(&leaf.slot_id, leaf.identity)? else {
            journal.leaves[index].disposition = "unknown".into();
            journal.leaves[index].error = Some("broker/slot-absent".into());
            journal.write(&self.publisher, &self.config)?;
            return Ok(());
        };
        journal.leaves[index].disposition = "deleting".into();
        journal.write(&self.publisher, &self.config)?;
        boundary("before-final-comparison");
        match moved.compare_and_unlink_observed(
            leaf.size,
            &leaf.hash,
            leaf.mode,
            checkpoint_capture::MAX_CAPTURE_FILE_BYTES,
            boundary,
        ) {
            Ok(()) => {
                boundary("unlinked-before-journal");
                journal.leaves[index].disposition = "removed".into();
                journal.leaves[index].error = None;
                journal.write(&self.publisher, &self.config)?;
                boundary("leaf-terminal");
            }
            Err(error) => {
                journal.leaves[index].disposition = if moved.is_removed() {
                    "unknown"
                } else {
                    "retained"
                }
                .into();
                journal.leaves[index].error = Some(error.code.to_string());
                journal.write(&self.publisher, &self.config)?;
                boundary("leaf-retained");
            }
        }
        Ok(())
    }

    /// Fresh process recovery. Only durable MOVED/previously retained MOVED
    /// leaves can be compared and removed. Lost move/return acknowledgment is
    /// preserved as unknown, including when a slot happens to be present.
    pub fn resume(&self, boundary: &dyn Fn(&str)) -> Result<JsonObject, CheckpointError> {
        let mut journal = self.journal()?;
        self.reconcile_pin(&mut journal)?;
        if journal.state == "complete" {
            return Ok(journal.value(&self.config));
        }
        self.validate_pin(&journal)?;
        for i in 0..journal.leaves.len() {
            match journal.leaves[i].disposition.as_str() {
                "moved" | "deleting" | "retained" => {
                    self.remove_moved(&mut journal, i, boundary)?
                }
                "prepared" | "returning" => {
                    journal.leaves[i].disposition = "unknown".into();
                    journal.leaves[i].error = Some("broker/lost-effect-acknowledgment".into());
                    journal.write(&self.publisher, &self.config)?;
                }
                _ => {}
            }
        }
        Ok(journal.value(&self.config))
    }

    /// Preserve later source and retained-slot versions in a new union pin
    /// generation. This never turns UNKNOWN move authority into MOVED.
    pub fn rescue_later(
        &self,
        now_ms: u64,
        boundary: &dyn Fn(&str),
    ) -> Result<JsonObject, CheckpointError> {
        let mut journal = self.journal()?;
        self.reconcile_pin(&mut journal)?;
        if journal.state != "active" {
            return Err(failure(
                "broker/operation-terminal",
                "operation is complete",
            ));
        }
        self.validate_pin(&journal)?;
        let mut ids = Vec::new();
        let source_rows = inventory(&self.source)?;
        if !source_rows.is_empty() {
            let (id, _) = self.capture_checkpoint(
                &self.config.source,
                None,
                now_ms,
                &format!("later-live-{}", journal.generation),
            )?;
            ids.push(id);
        }
        let mut scope = Vec::new();
        for leaf in &journal.leaves {
            if ["retained", "moved", "deleting", "unknown", "prepared"]
                .contains(&leaf.disposition.as_str())
                && self
                    .protected
                    .reopen_slot(&leaf.slot_id, leaf.identity)?
                    .is_some()
            {
                scope.push(format!(
                    "{}/{}",
                    leaf.slot_id,
                    checkpoint_fs::broker::SLOT_FILE_NAME
                ));
            }
        }
        let mut retained_record = None;
        if !scope.is_empty() {
            let (id, payload) = self.capture_checkpoint(
                &self.config.protected,
                Some(scope),
                now_ms,
                &format!("later-slot-{}", journal.generation),
            )?;
            ids.push(id.clone());
            retained_record = Some((id, capture_rows(&payload)?));
        }
        if ids.is_empty() {
            return Err(failure(
                "broker/nothing-to-rescue",
                "no later source or retained-slot version",
            ));
        }
        let pin = self
            .pins()?
            .extend(&self.config.operation_id, journal.generation, &ids)?;
        boundary("later-pin-committed");
        journal.generation = pin.generation;
        journal.checkpoint_ids = pin.checkpoint_ids;
        if let Some((id, rows)) = retained_record {
            for leaf in &mut journal.leaves {
                let path = format!("{}/{}", leaf.slot_id, checkpoint_fs::broker::SLOT_FILE_NAME);
                if let Some((hash, size, mode)) = rows.get(&path) {
                    leaf.checkpoint_id = id.clone();
                    leaf.record_path = path;
                    leaf.hash = hash.clone();
                    leaf.size = *size;
                    leaf.mode = *mode;
                    // Preserve the distinction: a later rescue cannot repair
                    // the missing live binding of a PREPARED/UNKNOWN move.
                }
            }
        }
        journal.write(&self.publisher, &self.config)?;
        boundary("later-pass-durable");
        Ok(journal.value(&self.config))
    }

    /// Fresh explicit no-replace return, including an inspectable UNKNOWN
    /// slot. A return destination is newly authorized within the enrolled root.
    pub fn return_leaf(
        &self,
        index: usize,
        destination: &str,
        boundary: &dyn Fn(&str),
    ) -> Result<JsonObject, CheckpointError> {
        journal::relative(destination)?;
        let mut journal = self.journal()?;
        self.reconcile_pin(&mut journal)?;
        if journal.state != "active" {
            return Err(failure(
                "broker/operation-terminal",
                "operation is complete",
            ));
        }
        self.validate_pin(&journal)?;
        let leaf = journal
            .leaves
            .get(index)
            .cloned()
            .ok_or_else(|| failure("broker/leaf-invalid", "leaf index out of range"))?;
        if !["prepared", "moved", "deleting", "retained", "unknown"]
            .contains(&leaf.disposition.as_str())
        {
            return Err(failure(
                "broker/return-refused",
                "leaf is not a retained slot",
            ));
        }
        let mut moved = self
            .protected
            .reopen_slot(&leaf.slot_id, leaf.identity)?
            .ok_or_else(|| {
                failure(
                    "broker/return-refused",
                    "slot absent; retained recovery pins cannot be released",
                )
            })?;
        journal.leaves[index].disposition = "returning".into();
        journal.write(&self.publisher, &self.config)?;
        boundary("return-intent-durable");
        if let Err(error) = moved.return_to_observed(&self.source, destination, boundary) {
            journal.leaves[index].disposition = "unknown".into();
            journal.leaves[index].error = Some(error.code.to_string());
            journal.write(&self.publisher, &self.config)?;
            return Err(error);
        }
        boundary("returned-before-journal");
        journal.leaves[index].disposition = "returned".into();
        journal.leaves[index].error = None;
        journal.write(&self.publisher, &self.config)?;
        Ok(journal.value(&self.config))
    }

    /// Release only after a durable terminal receipt. Interrupted finish is
    /// idempotent; retained/unknown/pending leaves cannot be declared complete.
    pub fn finish(&self, boundary: &dyn Fn(&str)) -> Result<JsonObject, CheckpointError> {
        let mut journal = self.journal()?;
        self.reconcile_pin(&mut journal)?;
        if !journal
            .leaves
            .iter()
            .all(|leaf| ["removed", "returned"].contains(&leaf.disposition.as_str()))
        {
            return Err(failure(
                "broker/operation-incomplete",
                "pending, retained or unknown leaves keep every rescue pinned",
            ));
        }
        if journal.state != "complete" {
            self.validate_pin(&journal)?;
            journal.state = "complete".into();
            journal.write(&self.publisher, &self.config)?;
        }
        boundary("complete-before-pin-release");
        self.pins()?.finish(&self.config.operation_id)?;
        boundary("pins-released");
        Ok(journal.value(&self.config))
    }

    pub fn status(&self) -> Result<JsonObject, CheckpointError> {
        Ok(self.journal()?.value(&self.config))
    }
}

fn capture_rows(
    payload: &JsonValue,
) -> Result<BTreeMap<String, (String, u64, u32)>, CheckpointError> {
    let object = payload
        .as_object()
        .ok_or_else(|| failure("broker/capture-incomplete", "invalid files payload"))?;
    let skipped = object
        .get("skipped")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| failure("broker/capture-incomplete", "missing skipped inventory"))?;
    if !skipped.is_empty() {
        return Err(failure(
            "broker/capture-incomplete",
            "capture skipped source entries",
        ));
    }
    let entries = object
        .get("entries")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| failure("broker/capture-incomplete", "missing file entries"))?;
    if entries.len() > MAX_LEAVES {
        return Err(failure(
            "broker/profile-refused",
            "capture exceeds leaf limit",
        ));
    }
    let mut rows = BTreeMap::new();
    for value in entries {
        let row = value
            .as_object()
            .ok_or_else(|| failure("broker/capture-incomplete", "invalid file entry"))?;
        if journal::text(row, "kind")? != "file" {
            return Err(failure(
                "broker/profile-refused",
                "only regular files are admitted",
            ));
        }
        let path = journal::text(row, "path")?.to_string();
        journal::relative(&path)?;
        let hash = journal::text(row, "hash")?.to_string();
        checkpoint_format::ContentHash::new(hash.clone())?;
        let size = journal::number(row, "size")?;
        let mode = journal::mode(row)?;
        if rows.insert(path, (hash, size, mode)).is_some() {
            return Err(failure("broker/capture-incomplete", "duplicate file path"));
        }
    }
    Ok(rows)
}

/// Bounded strict preflight. Capture's protected-path pruning is insufficient
/// to claim a Git-free prototype, so encounter of any Git metadata refuses.
fn inventory(
    root: &PlatformRootedDir,
) -> Result<BTreeMap<String, HandleIdentity>, CheckpointError> {
    let mut pending = vec![String::new()];
    let mut seen = 0usize;
    let mut rows = BTreeMap::new();
    while let Some(dir) = pending.pop() {
        if dir.split('/').count() > 32 {
            return Err(failure(
                "broker/profile-refused",
                "source depth exceeds prototype budget",
            ));
        }
        // Charge enumeration incrementally, before materializing entries.
        // A count checked after an unbounded read would not bound admission.
        let budget = checkpoint_fs::ByteBudget::custom(
            "broker-inventory-entries",
            (MAX_ENTRIES - seen) as u64,
        );
        let entries = if dir.is_empty() {
            root.walk_list(&root.walk_root()?, "<source>", budget)?
        } else {
            root.read_dir_bounded(&dir, budget)?
                .ok_or_else(|| failure("broker/source-changed", "directory vanished"))?
        };
        for entry in entries {
            seen += 1;
            if seen > MAX_ENTRIES {
                return Err(failure(
                    "broker/profile-refused",
                    "source enumeration exceeds prototype budget",
                ));
            }
            let name = entry
                .name
                .to_str()
                .ok_or_else(|| failure("broker/profile-refused", "non-UTF8 source path"))?;
            let rel = if dir.is_empty() {
                name.to_string()
            } else {
                format!("{dir}/{name}")
            };
            journal::relative(&rel)?;
            let metadata = root
                .metadata(&rel)?
                .ok_or_else(|| failure("broker/source-changed", "source entry vanished"))?;
            match metadata.kind {
                EntryKind::Dir => pending.push(rel),
                EntryKind::File => {
                    let facts = metadata
                        .facts
                        .ok_or_else(|| failure("broker/source-changed", "missing file identity"))?;
                    let identity = HandleIdentity {
                        device: facts.device.ok_or_else(|| {
                            failure("broker/source-changed", "missing file device")
                        })?,
                        inode: facts.inode.ok_or_else(|| {
                            failure("broker/source-changed", "missing file inode")
                        })?,
                    };
                    rows.insert(rel, identity);
                }
                _ => {
                    return Err(failure(
                        "broker/profile-refused",
                        "links and special files are outside the prototype",
                    ))
                }
            }
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn preflight_enumerates_root_and_nested_files_and_refuses_metadata() {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-broker-inventory-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());
        std::fs::create_dir(path.join("nested")).unwrap();
        std::fs::write(path.join("top"), b"one").unwrap();
        std::fs::write(path.join("nested/file.txt"), b"two").unwrap();
        let root = PlatformRootedDir::open(&path).unwrap();
        let observed = inventory(&root).unwrap();
        assert_eq!(
            observed.keys().map(String::as_str).collect::<Vec<_>>(),
            ["nested/file.txt", "top"]
        );
        for (relative, identity) in observed {
            let metadata = std::fs::metadata(path.join(relative)).unwrap();
            assert_eq!(
                identity,
                HandleIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino()
                }
            );
        }
        std::fs::write(path.join(".git"), b"gitdir: somewhere").unwrap();
        assert_eq!(inventory(&root).unwrap_err().code, "broker/profile-refused");
        assert_eq!(std::fs::read(path.join("top")).unwrap(), b"one");
        assert_eq!(std::fs::read(path.join("nested/file.txt")).unwrap(), b"two");
        std::fs::remove_file(path.join(".git")).unwrap();
        for i in 0..MAX_ENTRIES {
            std::fs::write(path.join(format!("wide-{i}")), []).unwrap();
        }
        let error = inventory(&root).unwrap_err();
        assert_eq!(error.code, "fs/budget-exceeded");
        assert_eq!(
            error.detail.get("role"),
            Some(&JsonValue::from("broker-inventory-entries"))
        );
    }
}

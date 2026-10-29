//! Explicit unshipped linked-worktree transaction for fresh managed fixtures.
//!
//! The trusted supervisor enrolls a fresh B-private store/common Git root and
//! protected slots, B-stable root parents and a U-owned worktree. Common Git
//! operations must be quiescent for the transaction. This is not adoption of
//! an arbitrary live repository and is never called by ordinary `ws reclaim`.
//! Full opaque worktree/common FILES rescues include every regular metadata
//! file; the native assessment still gates the actual consumer before effects.
//! An assessment/recheck does not qualify the reader's parked admission gates.
//! Missing entries after an interrupted physical effect stay unknown. Only
//! this process's fresh admission can move source names; restart acts solely
//! on durable MOVED protected slots. Retained FDs/mappings/hardlinks remain H76.

mod release;
mod state;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use checkpoint_format::{CheckpointError, ContentHash, JsonObject, JsonValue, RecordId};
use checkpoint_fs::broker::{
    EmptyDirectoryScope, LinkedMetadataLeaf, ManagedRootBoundary, ManagedRootOwner,
    ManagedRootRegistration, ProtectedRoot, Registration,
};
use checkpoint_fs::{ByteBudget, EntryKind, HandleIdentity, PlatformRootedDir};
use checkpoint_gitread::Limits;
use checkpoint_history::StoreReader;
use checkpoint_store::broker_pins::{BrokerPins, PinGeneration};
use checkpoint_store::{checkpoint, CheckpointArgs, Publisher};

use crate::linked_eligibility::{
    assess_linked, recheck_linked, LinkedAssessment, LinkedDecision, LinkedEnrollment,
};
use crate::registry::{ReclaimInfo, Record, Registry, VcsCleanup};
use state::{Entry, Journal};

const MAX_ENTRIES: usize = 2048;
// Bound store exclusion by entry count; no wall-time guarantee is implied.
const RETENTION_COHORT_ENTRIES: usize = 16;
const MAX_ARCHIVE_ENTRIES: usize = 2048;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

/// Supervisor-persisted authority. Current observations never replace these
/// identities on restart. All paths are absolute, normalized UTF-8 labels.
#[derive(Clone, Debug)]
pub struct LinkedConfig {
    pub store: PathBuf,
    pub workspace: PathBuf,
    pub git: PathBuf,
    pub common: PathBuf,
    pub protected: PathBuf,
    pub store_identity: HandleIdentity,
    pub source_identity: HandleIdentity,
    pub source_parent_identity: HandleIdentity,
    pub git_identity: HandleIdentity,
    pub git_parent_identity: HandleIdentity,
    pub common_identity: HandleIdentity,
    pub protected_identity: HandleIdentity,
    pub instance_id: String,
    pub operation_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub worktree_id: String,
    pub marker_nonce: String,
    pub project_uid: u32,
    pub trusted_admin_uid: u32,
    pub mount_id: u64,
    pub keep_branch: bool,
}

struct Admission {
    source: PlatformRootedDir,
    git: PlatformRootedDir,
    common: PlatformRootedDir,
    assessment: LinkedAssessment,
    files: Vec<File>,
    directories: Vec<PlatformRootedDir>,
    source_root: ManagedRootBoundary,
    git_root: ManagedRootBoundary,
    worktree_inventory: Inventory,
    common_inventory: Inventory,
}

/// One exclusive linked executor. Drop never cleans up source data or pins.
pub struct LinkedSession {
    config: LinkedConfig,
    publisher: Publisher,
    authority: PlatformRootedDir,
    protected: ProtectedRoot,
    admin_protected: ProtectedRoot,
    _store_boundary: ProtectedRoot,
    _common_boundary: ProtectedRoot,
    _executor: File,
    admission: RefCell<Option<Admission>>,
    applied: Cell<bool>,
    executing: Cell<bool>,
}

struct ExecutionHold<'a>(&'a Cell<bool>);

impl Drop for ExecutionHold<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

pub(super) fn failure(message: &str) -> CheckpointError {
    checkpoint_format::error::refusal("ws/vcs-unsupported", message, JsonObject::new())
}

fn identity(file: &File) -> Result<HandleIdentity, CheckpointError> {
    let m = file
        .metadata()
        .map_err(|_| failure("cannot inspect held linked file"))?;
    Ok(HandleIdentity {
        device: m.dev(),
        inode: m.ino(),
    })
}

fn path_text(path: &Path) -> Result<&str, CheckpointError> {
    path.to_str()
        .ok_or_else(|| failure("non-UTF8 enrollment path"))
}

fn open_root(path: &Path, expected: HandleIdentity) -> Result<PlatformRootedDir, CheckpointError> {
    let mut root = PlatformRootedDir::open(path)?;
    root.refuse_mount_crossing();
    if root.identity() != expected {
        return Err(failure("enrolled linked root identity changed"));
    }
    Ok(root)
}

fn parent(path: &Path) -> Result<(&Path, &str), CheckpointError> {
    Ok((
        path.parent()
            .ok_or_else(|| failure("managed root has no parent"))?,
        path.file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| failure("managed root has no child name"))?,
    ))
}

impl LinkedSession {
    /// Fresh managed admission after the trusted supervisor has closed its
    /// writer domain and transferred a one-use, enrollment-bound handover.
    /// Capture begins only after consuming that authority. Ordinary `begin`
    /// remains the separately labelled adversarial protocol experiment.
    pub fn begin_managed(
        &self,
        handover: crate::managed_writer::WriterHandover,
        now_ms: u64,
        boundary: &dyn Fn(&str),
    ) -> Result<JsonObject, CheckpointError> {
        handover.authorize(&self.config)?;
        self.begin(now_ms, boundary)
    }

    pub fn open(config: LinkedConfig) -> Result<Self, CheckpointError> {
        let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::SessionOpen);
        state::validate_config(&config)?;
        let registration = |protected_identity, source_identity| Registration {
            project_uid: config.project_uid,
            trusted_admin_uid: config.trusted_admin_uid,
            mount_id: config.mount_id,
            protected_identity,
            source_identity,
        };
        let store_boundary = ProtectedRoot::open(
            &config.store,
            registration(config.store_identity, config.source_identity),
        )?;
        let common_boundary = ProtectedRoot::open(
            &config.common,
            registration(config.common_identity, config.git_identity),
        )?;
        let protected = ProtectedRoot::open(
            &config.protected,
            registration(config.protected_identity, config.source_identity),
        )?;
        let admin_protected = ProtectedRoot::open(
            &config.protected,
            registration(config.protected_identity, config.git_identity),
        )?;
        let authority = open_root(&config.store, config.store_identity)?;
        let publisher = Publisher::open(&config.store)?;
        let bytes = authority
            .read_file_bounded("store.json", ByteBudget::STORE_CONFIG)?
            .ok_or_else(|| failure("missing linked store configuration"))?;
        let store_config = checkpoint_format::config::decode_config(
            std::str::from_utf8(&bytes).map_err(|_| failure("invalid store UTF8"))?,
            "linked store",
        )?;
        if store_config.project_id() != Some(config.project_id.as_str()) {
            return Err(failure("enrolled linked project differs"));
        }
        BrokerPins::open(&publisher, &config.instance_id)?;
        authority.ensure_dir_all("linked-ops")?;
        authority.create_file_exclusive_durable("linked-ops/executor.guard", b"")?;
        let executor = authority
            .open_regular_file("linked-ops/executor.guard")?
            .ok_or_else(|| failure("missing linked executor guard"))?;
        executor
            .try_lock()
            .map_err(|_| failure("another linked executor owns this store"))?;
        Ok(Self {
            config,
            publisher,
            authority,
            protected,
            admin_protected,
            _store_boundary: store_boundary,
            _common_boundary: common_boundary,
            _executor: executor,
            admission: RefCell::new(None),
            applied: Cell::new(false),
            executing: Cell::new(false),
        })
    }

    fn pins(&self) -> Result<BrokerPins<'_>, CheckpointError> {
        BrokerPins::open(&self.publisher, &self.config.instance_id)
    }

    fn enter_execution(&self) -> Result<ExecutionHold<'_>, CheckpointError> {
        if self.executing.replace(true) {
            return Err(failure("linked effects are already executing"));
        }
        Ok(ExecutionHold(&self.executing))
    }

    fn managed(
        &self,
        path: &Path,
        parent_identity: HandleIdentity,
        child_identity: HandleIdentity,
        owner: ManagedRootOwner,
    ) -> Result<ManagedRootBoundary, CheckpointError> {
        let (parent, name) = parent(path)?;
        ManagedRootBoundary::open(
            parent,
            ManagedRootRegistration {
                project_uid: self.config.project_uid,
                trusted_admin_uid: self.config.trusted_admin_uid,
                mount_id: self.config.mount_id,
                parent_identity,
                child_name: name.to_string(),
                child_identity,
                owner,
            },
        )
    }

    /// Fully archive before pin admission, persist the complete immutable plan,
    /// then commit its parent pin and actual reclaiming workspace record.
    pub fn begin(
        &self,
        now_ms: u64,
        boundary: &dyn Fn(&str),
    ) -> Result<JsonObject, CheckpointError> {
        let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::Admission);
        if self
            .authority
            .metadata(&state::journal_path(&self.config))?
            .is_some()
            || self
                .authority
                .metadata(&state::plan_path(&self.config))?
                .is_some()
        {
            return Err(failure(
                "linked operation already exists; inspect or resume",
            ));
        }
        let source = open_root(&self.config.workspace, self.config.source_identity)?;
        let git = open_root(&self.config.git, self.config.git_identity)?;
        let common = open_root(&self.config.common, self.config.common_identity)?;
        let source_root = self.managed(
            &self.config.workspace,
            self.config.source_parent_identity,
            self.config.source_identity,
            ManagedRootOwner::Project,
        )?;
        let git_root = self.managed(
            &self.config.git,
            self.config.git_parent_identity,
            self.config.git_identity,
            ManagedRootOwner::LinkedAdmin,
        )?;
        let enrollment = LinkedEnrollment {
            work_tree_path: self.config.workspace.clone(),
            work_tree: self.config.source_identity,
            git_dir: self.config.git_identity,
            common_dir: self.config.common_identity,
        };
        let assessment = assess_linked(
            &source,
            &enrollment,
            Limits::default(),
            self.config.keep_branch,
        );
        self.require_eligible(&assessment)?;
        let facts = assessment
            .raw()
            .ok_or_else(|| failure("missing actual native linked facts"))?;
        if facts.location.git_dir != self.config.git_identity
            || facts.location.common_dir != self.config.common_identity
            || facts.location.worktree_id.as_deref() != Some(self.config.worktree_id.as_str())
            || parent(&self.config.git)?.1 != self.config.worktree_id
        {
            return Err(failure(
                "native linked paths differ from supervisor enrollment",
            ));
        }
        self.validate_marker(&source)?;
        let worktree_inventory = inventory(
            &source,
            &self.config.workspace,
            self.config.project_uid,
            false,
        )?;
        let common_inventory = inventory(
            &common,
            &self.config.common,
            broker_uid(&self.config.common)?,
            true,
        )?;
        let admin_inventory = inventory(
            &git,
            &self.config.git,
            broker_uid(&self.config.common)?,
            true,
        )?;
        // Archive capture retains every file and directory witness across both
        // inventories. Refuse before publication rather than dropping handles
        // or reaching the first source effect with insufficient headroom.
        let held_demand = worktree_inventory
            .0
            .len()
            .checked_add(common_inventory.0.len())
            .ok_or_else(|| failure("linked descriptor inventory overflow"))?;
        checkpoint_fs::broker::check_linked_descriptor_budget(held_demand as u64)?;
        if worktree_inventory
            .0
            .len()
            .checked_add(admin_inventory.0.len())
            .and_then(|entries| entries.checked_add(2))
            .is_none_or(|entries| entries > MAX_ENTRIES)
        {
            return Err(failure("linked removal plan exceeds 2048 entries"));
        }
        // Observe effective mutation permission for each distinct parent in
        // the full removal scope before publishing rescue archives. This is
        // not a reservation: later kernel effects retain all existing checks.
        preflight_mutation_parents(&self.protected, &source, &worktree_inventory, "worktree")?;
        preflight_mutation_parents(&self.admin_protected, &git, &admin_inventory, "admin")?;
        source_root.preflight_parent_access()?;
        git_root.preflight_parent_access()?;
        let mut files = Vec::new();
        let mut directories = Vec::new();
        let (worktree_checkpoint, worktree_rows) = self.archive(
            &source,
            &self.config.workspace,
            &worktree_inventory,
            now_ms,
            "worktree",
            &mut files,
            &mut directories,
        )?;
        let (common_checkpoint, _) = self.archive(
            &common,
            &self.config.common,
            &common_inventory,
            now_ms,
            "common",
            &mut files,
            &mut directories,
        )?;
        if worktree_inventory
            != inventory(
                &source,
                &self.config.workspace,
                self.config.project_uid,
                false,
            )?
            || common_inventory
                != inventory(
                    &common,
                    &self.config.common,
                    broker_uid(&self.config.common)?,
                    true,
                )?
        {
            return Err(failure(
                "linked inventory changed while capturing complete rescue",
            ));
        }
        let common_reader = StoreReader::from_authority(&self.config.store, &self.authority)?;
        let common_rows = rescue_rows(&common_reader, &common_checkpoint)?;
        let git_prefix = self
            .config
            .git
            .strip_prefix(&self.config.common)
            .map_err(|_| failure("admin root is not inside common root"))?;
        let git_prefix = path_text(git_prefix)?.replace('\\', "/");
        let mut entries = Vec::new();
        for (path, row) in &worktree_inventory.0 {
            if row.kind == "file" {
                let role = metadata_role("worktree", path);
                if role.is_none() {
                    ordinary_path(path)?;
                }
                entries.push(Entry::new(
                    "worktree",
                    path,
                    row,
                    &worktree_checkpoint,
                    path,
                    worktree_rows.get(path),
                )?);
            }
        }
        for (path, row) in &admin_inventory.0 {
            if row.kind == "file" {
                metadata_role("admin", path)
                    .ok_or_else(|| failure("unsupported per-worktree metadata file"))?;
                let record_path = format!("{git_prefix}/{path}");
                entries.push(Entry::new(
                    "admin",
                    path,
                    row,
                    &common_checkpoint,
                    &record_path,
                    common_rows.get(&record_path),
                )?);
            }
        }
        for (role, inv) in [
            ("worktree", &worktree_inventory),
            ("admin", &admin_inventory),
        ] {
            let mut dirs: Vec<_> = inv
                .0
                .iter()
                .filter(|(_, row)| row.kind == "directory")
                .collect();
            dirs.sort_by(|a, b| {
                b.0.split('/')
                    .count()
                    .cmp(&a.0.split('/').count())
                    .then(a.0.cmp(b.0))
            });
            for (path, row) in dirs {
                directory_scope(role, path)?;
                entries.push(Entry::new(role, path, row, "", "", None)?);
            }
        }
        entries.push(Entry::managed(
            "worktree-parent",
            parent(&self.config.workspace)?.1,
            self.config.source_identity,
            rescue_root_mode(&common_reader, &worktree_checkpoint)?,
        ));
        entries.push(Entry::managed(
            "admin-parent",
            parent(&self.config.git)?.1,
            self.config.git_identity,
            admin_inventory_root_mode(&common_reader, &common_checkpoint, &git_prefix)?,
        ));
        if entries.len() > MAX_ENTRIES {
            return Err(failure("linked removal plan exceeds 2048 entries"));
        }
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.key = format!("entry-{index:04}");
            if entry.kind != "managed-root" {
                entry.slot_id = Some(format!("{}-{index:04}", self.config.operation_id));
            }
        }
        let mut journal = Journal {
            entries,
            checkpoint_ids: vec![worktree_checkpoint.clone(), common_checkpoint.clone()],
            worktree_checkpoint,
            common_checkpoint,
            generation: 1,
            state: "active".to_string(),
            format: 3,
            plan_integrity: String::new(),
            plan_digest: String::new(),
        };
        journal.checkpoint_ids.sort();
        journal.checkpoint_ids.dedup();
        state::write_plan(&self.authority, &self.config, &journal)?;
        boundary("linked-plan-durable");
        let pin = self
            .pins()?
            .begin_linked(&self.config.operation_id, &journal.checkpoint_ids)?;
        journal.generation = pin.generation;
        boundary("linked-pin-durable-before-journal");
        journal.write(&self.authority, &self.config)?;
        boundary("linked-pin-admitted");
        self.write_registry(&journal, now_ms, "reclaiming")?;
        self.admission.replace(Some(Admission {
            source,
            git,
            common,
            assessment,
            files,
            directories,
            source_root,
            git_root,
            worktree_inventory,
            common_inventory,
        }));
        boundary("linked-operation-admitted");
        journal.value(&self.config)
    }

    fn require_eligible(&self, assessment: &LinkedAssessment) -> Result<(), CheckpointError> {
        if assessment.decision() != LinkedDecision::Eligible {
            return Err(failure(
                "native linked consumer requires preserving this workspace",
            ));
        }
        Ok(())
    }

    fn validate_marker(&self, source: &PlatformRootedDir) -> Result<(), CheckpointError> {
        let bytes = source
            .read_file_bounded(
                crate::registry::MARKER_FILE,
                ByteBudget::custom("linked-marker", 16 * 1024),
            )?
            .ok_or_else(|| failure("missing enrolled workspace marker"))?;
        let value = checkpoint_format::parse_json_bytes(&bytes)?;
        let o = value
            .as_object()
            .ok_or_else(|| failure("invalid workspace marker"))?;
        if o.get("schema") != Some(&JsonValue::Int(1))
            || state::text(o, "workspace_id")? != self.config.workspace_id
            || state::text(o, "marker_nonce")? != self.config.marker_nonce
            || state::text(o, "store")? != path_text(&self.config.store)?
        {
            return Err(failure("workspace marker differs from frozen enrollment"));
        }
        Ok(())
    }

    fn validate_pin(&self, journal: &Journal) -> Result<PinGeneration, CheckpointError> {
        self.validate_pin_with(journal, &self.pins()?)
    }

    fn validate_pin_with(
        &self,
        journal: &Journal,
        pins: &BrokerPins<'_>,
    ) -> Result<PinGeneration, CheckpointError> {
        let pin = pins.snapshot(&self.config.operation_id)?;
        if pin.generation != journal.generation || pin.checkpoint_ids != journal.checkpoint_ids {
            return Err(failure(
                "linked parent pin generation or immutable union differs",
            ));
        }
        // Both complete rescues are read through actual local blob authority;
        // snapshot additionally verifies their complete closure under lock.
        let reader = StoreReader::from_authority(&self.config.store, &self.authority)?;
        rescue_rows(&reader, &journal.worktree_checkpoint)?;
        rescue_rows(&reader, &journal.common_checkpoint)?;
        Ok(pin)
    }

    fn verified_rescues(
        &self,
        journal: &Journal,
        pins: &BrokerPins<'_>,
    ) -> Result<VerifiedRescues, CheckpointError> {
        let generation = self.validate_pin_with(journal, pins)?;
        let reader = StoreReader::from_authority(&self.config.store, &self.authority)?;
        let mut archives = BTreeMap::new();
        for id in [&journal.worktree_checkpoint, &journal.common_checkpoint] {
            let payload = rescue_payload(&reader, id)?;
            let extension = archive_extension(&payload)?;
            let root_mode = state::number(extension, "root_mode")?;
            if root_mode > u64::from(checkpoint_fs::MODE_MASK) {
                return Err(failure("invalid archived root mode"));
            }
            let values = extension
                .get("directories")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| failure("missing archived directory inventory"))?;
            if values.len() > MAX_ARCHIVE_ENTRIES {
                return Err(failure("archived directory inventory exceeds bound"));
            }
            let mut directories = BTreeMap::new();
            for value in values {
                let row = value
                    .as_object()
                    .ok_or_else(|| failure("invalid archived directory"))?;
                let path = state::text(row, "path")?;
                checkpoint_fs::validate_rel_path(path)?;
                let mode = state::number(row, "mode")?;
                if mode > u64::from(checkpoint_fs::MODE_MASK)
                    || directories.insert(path.to_string(), mode as u32).is_some()
                {
                    return Err(failure("duplicate or invalid archived directory mode"));
                }
            }
            archives.insert(
                id.clone(),
                VerifiedArchive {
                    files: rescue_rows(&reader, id)?,
                    directories,
                    root_mode: root_mode as u32,
                },
            );
        }
        Ok(VerifiedRescues {
            generation,
            archives,
        })
    }

    fn check_rescue(
        &self,
        journal: &Journal,
        entry: &Entry,
        verified: &VerifiedRescues,
        retained_check: &dyn Fn() -> Result<(), CheckpointError>,
    ) -> Result<(), CheckpointError> {
        let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::RescueCheck);
        // Fresh registry authority is checked for every effect, even though the
        // immutable manifest was decoded once for this execution. Never carry
        // this proof into a restarted executor or across a generation change.
        retained_check()?;
        let (id, path) = match entry.source_role.as_str() {
            "worktree" => (&journal.worktree_checkpoint, entry.path.clone()),
            "admin" => (
                &journal.common_checkpoint,
                format!("worktrees/{}/{}", self.config.worktree_id, entry.path),
            ),
            "worktree-parent" => (&journal.worktree_checkpoint, String::new()),
            "admin-parent" => (
                &journal.common_checkpoint,
                format!("worktrees/{}", self.config.worktree_id),
            ),
            _ => return Err(failure("unsupported rescue role")),
        };
        let archive = verified
            .archives
            .get(id)
            .ok_or_else(|| failure("missing verified archive"))?;
        if entry.kind != "file" {
            let mode = if path.is_empty() {
                Some(archive.root_mode)
            } else {
                archive.directories.get(&path).copied()
            };
            if mode != Some(entry.mode) {
                return Err(failure(
                    "directory mode differs from immutable complete rescue",
                ));
            }
            return Ok(());
        }
        if entry.checkpoint_id != *id
            || entry.record_path != path
            || archive.files.get(&path) != Some(&(entry.hash.clone(), entry.size, entry.mode))
        {
            return Err(failure(
                "linked immutable file rescue differs from removal expectation",
            ));
        }
        let reader = StoreReader::from_authority(&self.config.store, &self.authority)?;
        let bytes = reader
            .blobs
            .read_bytes(&ContentHash::new(entry.hash.clone())?)?;
        if bytes.len() as u64 != entry.size {
            return Err(failure("linked rescued bytes have wrong length"));
        }
        Ok(())
    }

    /// Sole fresh execution, requiring all original live handles. No pin
    /// release occurs here: callers can verify recovery/GC before `finish`.
    pub fn apply(&self, boundary: &dyn Fn(&str)) -> Result<JsonObject, CheckpointError> {
        let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::Apply);
        let _verification =
            checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::Verification);
        let mut journal = Journal::read(&self.authority, &self.config)?;
        if journal.state != "active" {
            return Err(failure(
                "terminal linked operation cannot apply source effects",
            ));
        }
        let _execution = self.enter_execution()?;
        if self.applied.replace(true) {
            return Err(failure(
                "linked source moves require one fresh in-process admission",
            ));
        }
        let mut admission_ref = self.admission.borrow_mut();
        let admission = admission_ref
            .as_mut()
            .ok_or_else(|| failure("restart cannot replay linked source paths"))?;
        // Opening pin authority verifies closure too: hold this handle for
        // the execution rather than reopening it before every leaf.
        let pins = self.pins()?;
        let verified = self.verified_rescues(&journal, &pins)?;
        let enrollment = LinkedEnrollment {
            work_tree_path: self.config.workspace.clone(),
            work_tree: self.config.source_identity,
            git_dir: self.config.git_identity,
            common_dir: self.config.common_identity,
        };
        let fresh = recheck_linked(&admission.assessment, &admission.source, &enrollment);
        self.require_eligible(&fresh)?;
        self.validate_marker(&admission.source)?;
        if admission.worktree_inventory
            != inventory(
                &admission.source,
                &self.config.workspace,
                self.config.project_uid,
                false,
            )?
            || admission.common_inventory
                != inventory(
                    &admission.common,
                    &self.config.common,
                    broker_uid(&self.config.common)?,
                    true,
                )?
        {
            return Err(failure(
                "linked source or common archive changed before effects",
            ));
        }
        self.verify_archive(
            &admission.source,
            &admission.worktree_inventory,
            &journal.worktree_checkpoint,
        )?;
        self.verify_archive(
            &admission.common,
            &admission.common_inventory,
            &journal.common_checkpoint,
        )?;
        // These handles remain live until every admitted source move ends.
        let _held = (&admission.files, &admission.directories);
        drop(_verification);
        boundary("linked-before-first-effect");
        let mut next = 0;
        while next < journal.entries.len() {
            let start = next;
            let root_step = journal.entries[start].kind == "managed-root";
            let end = if root_step {
                start + 1
            } else {
                (start..journal.entries.len().min(start + RETENTION_COHORT_ENTRIES))
                    .find(|index| journal.entries[*index].kind == "managed-root")
                    .unwrap_or(journal.entries.len().min(start + RETENTION_COHORT_ENTRIES))
            };
            let mut run = |retained_check: &dyn Fn() -> Result<(), CheckpointError>| {
                for index in start..end {
                    self.check_rescue(
                        &journal,
                        &journal.entries[index],
                        &verified,
                        retained_check,
                    )?;
                    if journal.entries[index].disposition != "pending" {
                        return Err(failure("fresh linked apply encountered nonpending entry"));
                    }
                    let entry = journal.entries[index].clone();
                    match entry.kind.as_str() {
                        "file" => {
                            let (protected, source) = if entry.source_role == "worktree" {
                                (&self.protected, &admission.source)
                            } else {
                                (&self.admin_protected, &admission.git)
                            };
                            let slot = entry.slot()?;
                            let prepared = match metadata_role(&entry.source_role, &entry.path) {
                                Some(role) => {
                                    protected.prepare_linked_metadata(source, role, slot)?
                                }
                                None => protected.prepare_regular(source, &entry.path, slot)?,
                            };
                            if prepared.identity() != entry.identity {
                                return Err(failure("admitted linked file identity changed"));
                            }
                            self.set(
                                &mut journal,
                                index,
                                "prepared",
                                boundary,
                                "linked-move-intent-durable",
                            )?;
                            let mut moved = prepared.move_into_slot_observed(boundary)?;
                            self.set(
                                &mut journal,
                                index,
                                "moved",
                                boundary,
                                "linked-moved-durable",
                            )?;
                            self.check_rescue(&journal, &entry, &verified, retained_check)?;
                            self.set(
                                &mut journal,
                                index,
                                "delete-intent",
                                boundary,
                                "linked-delete-intent-durable",
                            )?;
                            moved.compare_and_unlink_observed(
                                entry.size,
                                &entry.hash,
                                entry.mode,
                                MAX_FILE_BYTES,
                                boundary,
                            )?;
                            self.set(
                                &mut journal,
                                index,
                                "removed",
                                boundary,
                                "linked-removed-durable",
                            )?;
                        }
                        "directory" => {
                            let (protected, source) = if entry.source_role == "worktree" {
                                (&self.protected, &admission.source)
                            } else {
                                (&self.admin_protected, &admission.git)
                            };
                            let scope = directory_scope(&entry.source_role, &entry.path)?;
                            let prepared = protected.prepare_empty_directory(
                                source,
                                &entry.path,
                                scope,
                                entry.slot()?,
                            )?;
                            if prepared.identity() != entry.identity {
                                return Err(failure("admitted linked directory identity changed"));
                            }
                            self.set(
                                &mut journal,
                                index,
                                "prepared",
                                boundary,
                                "linked-directory-intent-durable",
                            )?;
                            let mut moved = prepared.move_into_slot_observed(boundary)?;
                            self.set(
                                &mut journal,
                                index,
                                "moved",
                                boundary,
                                "linked-directory-moved-durable",
                            )?;
                            self.check_rescue(&journal, &entry, &verified, retained_check)?;
                            self.set(
                                &mut journal,
                                index,
                                "delete-intent",
                                boundary,
                                "linked-directory-delete-intent-durable",
                            )?;
                            moved.remove_if_empty_matching_mode_observed(entry.mode, boundary)?;
                            self.set(
                                &mut journal,
                                index,
                                "removed",
                                boundary,
                                "linked-directory-removed-durable",
                            )?;
                        }
                        "managed-root" => {
                            self.set(
                                &mut journal,
                                index,
                                "root-intent",
                                boundary,
                                "linked-root-intent-durable",
                            )?;
                            if entry.source_role == "worktree-parent" {
                                admission
                                    .source_root
                                    .remove_if_empty_matching_mode_observed(entry.mode, boundary)?;
                            } else {
                                admission
                                    .git_root
                                    .remove_if_empty_matching_mode_observed(entry.mode, boundary)?;
                            }
                            self.set(
                                &mut journal,
                                index,
                                "removed",
                                boundary,
                                "linked-root-removed-durable",
                            )?;
                        }
                        _ => return Err(failure("unknown linked effect kind")),
                    }
                }
                Ok(())
            };
            if root_step {
                // Root boundaries keep their existing individual lifecycle.
                run(&|| pins.retained_membership(&verified.generation))?;
            } else {
                pins.with_retained_membership(&verified.generation, |retained| {
                    run(&|| retained.check())
                })?;
            }
            next = end;
        }
        journal.value(&self.config)
    }

    fn set(
        &self,
        journal: &mut Journal,
        index: usize,
        disposition: &str,
        boundary: &dyn Fn(&str),
        label: &str,
    ) -> Result<(), CheckpointError> {
        journal.advance(index, disposition)?;
        journal.write_progress(&self.authority, &self.config, index)?;
        boundary(label);
        Ok(())
    }

    /// Restart never moves a source pathname or reconstructs an irreversible
    /// effect from absence. An interrupted unacknowledged unlink/root removal
    /// remains incomplete and pinned, even when it physically succeeded.
    pub fn resume(&self, boundary: &dyn Fn(&str)) -> Result<JsonObject, CheckpointError> {
        let mut journal = Journal::read(&self.authority, &self.config)?;
        if journal.state == "preserved" {
            return Err(failure(
                "preserved linked operation cannot resume deletion; recover its archives",
            ));
        }
        if journal.state == "complete" {
            return journal.value(&self.config);
        }
        let _execution = self.enter_execution()?;
        // Opening pin authority verifies closure too: hold this handle for
        // the execution rather than reopening it before every leaf.
        let pins = self.pins()?;
        let verified = self.verified_rescues(&journal, &pins)?;
        for index in 0..journal.entries.len() {
            let entry = journal.entries[index].clone();
            if entry.disposition == "removed" {
                continue;
            }
            if !matches!(entry.disposition.as_str(), "moved" | "delete-intent")
                || entry.kind == "managed-root"
            {
                return Err(failure(
                    "linked entry is ambiguous or not moved; retain all data and parent pin",
                ));
            }
            self.check_rescue(&journal, &entry, &verified, &|| {
                pins.retained_membership(&verified.generation)
            })?;
            let protected = if entry.source_role == "worktree" {
                &self.protected
            } else {
                &self.admin_protected
            };
            if entry.kind == "file" {
                let moved = match metadata_role(&entry.source_role, &entry.path) {
                    Some(role) => protected.reopen_linked_metadata_slot(
                        entry.slot()?,
                        entry.identity,
                        role,
                    )?,
                    None => protected.reopen_slot(entry.slot()?, entry.identity)?,
                };
                let mut moved = moved.ok_or_else(|| {
                    failure("missing moved linked file is unknown, not removal success")
                })?;
                self.set(
                    &mut journal,
                    index,
                    "delete-intent",
                    boundary,
                    "linked-delete-intent-durable",
                )?;
                moved.compare_and_unlink_observed(
                    entry.size,
                    &entry.hash,
                    entry.mode,
                    MAX_FILE_BYTES,
                    boundary,
                )?;
            } else {
                let mut moved = protected
                    .reopen_empty_directory(
                        entry.slot()?,
                        entry.identity,
                        directory_scope(&entry.source_role, &entry.path)?,
                    )?
                    .ok_or_else(|| {
                        failure("missing moved linked directory is unknown, not removal success")
                    })?;
                self.set(
                    &mut journal,
                    index,
                    "delete-intent",
                    boundary,
                    "linked-directory-delete-intent-durable",
                )?;
                moved.remove_if_empty_matching_mode_observed(entry.mode, boundary)?;
            }
            self.set(
                &mut journal,
                index,
                "removed",
                boundary,
                "linked-removed-durable",
            )?;
        }
        journal.value(&self.config)
    }

    pub fn inspect(&self) -> Result<JsonObject, CheckpointError> {
        if self
            .authority
            .metadata(&state::journal_path(&self.config))?
            .is_none()
        {
            let journal = Journal::read_initial_plan(&self.authority, &self.config)?;
            let mut value = journal.value(&self.config)?;
            value.set("state", JsonValue::from("before-effects"));
            value.set("next_action", JsonValue::from("abandon-before-effects"));
            return Ok(value);
        }
        let journal = Journal::read(&self.authority, &self.config)?;
        if journal.state == "preserved" {
            self.preserved_value(&journal)
        } else {
            journal.value(&self.config)
        }
    }

    /// Stop this operation permanently without guessing physical outcomes.
    /// The original immutable union remains pinned as a retained archive.
    /// Source names and protected slots are never changed or returned. This
    /// does not certify that retained writers stopped or capture later edits.
    pub fn preserve(
        &self,
        now_ms: u64,
        boundary: &dyn Fn(&str),
    ) -> Result<JsonObject, CheckpointError> {
        let journal = Journal::read(&self.authority, &self.config)?;
        self.preserve_journal(journal, now_ms, boundary)
    }

    /// Resolve an interruption between immutable plan creation and first
    /// outcome-journal publication. Only the trusted, process-kill protocol
    /// qualifies: no external journal removal or store repair is supported.
    /// Register/verify retention before publishing the preserved outcome;
    /// source execution is never admitted by this method.
    pub fn abandon_before_effects(
        &self,
        now_ms: u64,
        boundary: &dyn Fn(&str),
    ) -> Result<JsonObject, CheckpointError> {
        if self
            .authority
            .metadata(&state::journal_path(&self.config))?
            .is_some()
        {
            let journal = Journal::read(&self.authority, &self.config)?;
            if journal.state == "preserved" {
                return self.preserve_journal(journal, now_ms, boundary);
            }
            return Err(failure("outcome journal exists; use preserve instead"));
        }
        let mut journal = Journal::read_initial_plan(&self.authority, &self.config)?;
        let pin = self
            .pins()?
            .begin_linked(&self.config.operation_id, &journal.checkpoint_ids)?;
        journal.generation = pin.generation;
        boundary("linked-abandon-pin-retained");
        self.preserve_journal(journal, now_ms, boundary)
    }

    fn preserve_journal(
        &self,
        mut journal: Journal,
        now_ms: u64,
        boundary: &dyn Fn(&str),
    ) -> Result<JsonObject, CheckpointError> {
        if self.executing.get() {
            return Err(failure(
                "cannot preserve while linked effects are executing",
            ));
        }
        if journal.state == "complete" {
            return Err(failure("complete linked operation cannot become preserved"));
        }
        self.validate_pin(&journal)?;
        if journal.state != "preserved" {
            journal.state = "preserved".to_string();
            // This terminal fence precedes the registry update. A crash here
            // forbids further effects; preserve retries finish the registry.
            journal.write(&self.authority, &self.config)?;
            self.admission.borrow_mut().take();
            boundary("linked-preserved-journal-durable");
        }
        self.write_registry(&journal, now_ms, "preserved")?;
        boundary("linked-preserved-registry-durable");
        self.preserved_value(&journal)
    }

    fn preserved_value(&self, journal: &Journal) -> Result<JsonObject, CheckpointError> {
        let mut value = journal.value(&self.config)?;
        value.set("terminal", JsonValue::Bool(true));
        value.set("reclaimed", JsonValue::Bool(false));
        value.set("bytes_freed", JsonValue::Null);
        value.set(
            "archive_retention",
            JsonValue::from("parent-pin-retained-no-expiry"),
        );
        value.set("physical_cleanup", JsonValue::from("disabled"));
        value.set("preservation_scope", JsonValue::from(
            "original archives and remaining physical artifacts; later writes are not certified captured",
        ));
        value.set(
            "uncertain_entry_keys",
            JsonValue::Array(
                journal
                    .entries
                    .iter()
                    .filter(|entry| {
                        matches!(
                            entry.disposition.as_str(),
                            "prepared" | "delete-intent" | "root-intent"
                        )
                    })
                    .map(|entry| JsonValue::from(entry.key.clone()))
                    .collect(),
            ),
        );
        let mut locations = Vec::new();
        for entry in &journal.entries {
            let source = match entry.source_role.as_str() {
                "worktree" => self.config.workspace.join(&entry.path),
                "admin" => self.config.git.join(&entry.path),
                "worktree-parent" => self.config.workspace.clone(),
                "admin-parent" => self.config.git.clone(),
                _ => return Err(failure("unknown retained linked source role")),
            };
            locations.push(JsonValue::Object(JsonObject::from([
                ("key", JsonValue::from(entry.key.clone())),
                ("source_path", JsonValue::from(path_text(&source)?)),
                (
                    "protected_slot",
                    match &entry.slot_id {
                        Some(slot) => JsonValue::from(path_text(
                            &self.config.protected.join(slot).join("old"),
                        )?),
                        None => JsonValue::Null,
                    },
                ),
                ("disposition", JsonValue::from(entry.disposition.clone())),
            ])));
        }
        value.set("enrolled_locations", JsonValue::Array(locations));
        value.set(
            "location_note",
            JsonValue::from("locations may be absent or changed; absence is not removal proof"),
        );
        value.set("next_steps", JsonValue::Array([
            "Recover worktree_checkpoint and common_checkpoint with the independent linked archive reader into separate fresh private outputs.",
            "Keep original paths and protected slots: they may hold edits newer than those archives. No artifact export or cleanup has occurred.",
            "Archived Git pointers retain their original bytes; relocation is a separate operation on recovered copies.",
        ].into_iter().map(JsonValue::from).collect()));
        Ok(value)
    }

    /// Explicit operator intent for one exact archive release. This is a stale
    /// request guard, not authentication: the caller still holds trusted broker
    /// authority. It never permits a preserved/incomplete operation to finish.
    /// The executor guard keeps the journal stable until `finish`; the store
    /// independently rechecks current generation/union before pin release.
    pub fn finish_authorized(
        &self,
        authorization: &JsonObject,
        now_ms: u64,
        boundary: &dyn Fn(&str),
    ) -> Result<JsonObject, CheckpointError> {
        let journal = Journal::read(&self.authority, &self.config)?;
        release::validate_authorization(authorization, &journal.value(&self.config)?)?;
        self.finish(now_ms, boundary)
    }

    /// Commit actual workspace state before the parent's terminal receipt and
    /// release. Unknown/returned/pending entries cannot complete. Repetition
    /// after terminal receipt is idempotent; no absent source is promoted.
    pub fn finish(
        &self,
        now_ms: u64,
        boundary: &dyn Fn(&str),
    ) -> Result<JsonObject, CheckpointError> {
        let mut journal = Journal::read(&self.authority, &self.config)?;
        if journal.state == "preserved" {
            return Err(failure(
                "preserved linked operation cannot finish deletion; archives remain retained",
            ));
        }
        if journal
            .entries
            .iter()
            .any(|entry| entry.disposition != "removed")
        {
            return Err(failure("linked operation incomplete; parent pin retained"));
        }
        if journal.state != "complete" {
            self.validate_pin(&journal)?;
            self.write_registry(&journal, now_ms, "reclaimed")?;
            boundary("linked-registry-reclaimed-durable");
            journal.state = "complete".to_string();
            journal.write(&self.authority, &self.config)?;
            boundary("linked-complete-before-pin-release");
        }
        self.pins()?.finish_linked(&self.config.operation_id)?;
        boundary("linked-pins-released");
        journal.value(&self.config)
    }

    fn write_registry(
        &self,
        journal: &Journal,
        now_ms: u64,
        lifecycle: &str,
    ) -> Result<(), CheckpointError> {
        let done = lifecycle == "reclaimed";
        let preserved = lifecycle == "preserved";
        let ts = checkpoint_store::iso_ms_utc(
            i64::try_from(now_ms).map_err(|_| failure("invalid linked clock"))?,
        );
        let registry = Registry::open(&self.config.store);
        registry.locked("linked-workspace-record", || {
            self.authority
                .ensure_dir_all(crate::registry::REGISTRY_DIR)?;
            let record_path = format!("workspaces/{}.json", self.config.workspace_id);
            let existing = self.authority.read_file_bounded(
                &record_path,
                ByteBudget::custom("linked-workspace-record", 256 * 1024),
            )?;
            let previous = existing
                .as_ref()
                .map(|bytes| checkpoint_format::parse_json_bytes(bytes))
                .transpose()?
                .map(|value| {
                    Record::from_json(&value)
                        .map_err(|_| failure("invalid existing workspace record"))
                })
                .transpose()?;
            if let Some(record) = &previous {
                if record.backend != "broker-linked-prototype"
                    || record.workspace_id != self.config.workspace_id
                    || record.path != path_text(&self.config.workspace)?
                    || record.marker_nonce != self.config.marker_nonce
                    || record.project_id.as_deref() != Some(self.config.project_id.as_str())
                    || record.reclaim.as_ref().map(|info| info.op.as_str())
                        != Some(self.config.operation_id.as_str())
                {
                    return Err(failure(
                        "existing workspace record is not this linked operation",
                    ));
                }
                if preserved && record.state == "preserved" {
                    return Ok(());
                }
                if preserved && record.state != "reclaiming"
                    && !(record.state == "reclaimed"
                        && journal.entries.iter().all(|entry| entry.disposition == "removed"))
                {
                    return Err(failure("only an active linked registry record can be preserved"));
                }
            } else if done {
                return Err(failure(
                    "missing active workspace record cannot become reclaimed",
                ));
            }
            let record = Record {
                workspace_id: self.config.workspace_id.clone(),
                name: self.config.workspace_id.clone(),
                path: path_text(&self.config.workspace)?.to_string(),
                project_id: Some(self.config.project_id.clone()),
                base_checkpoint: None,
                base_vcs_rev: None,
                policy_hash: None,
                backend: "broker-linked-prototype".to_string(),
                state: lifecycle.to_string(),
                created_at: previous
                    .as_ref()
                    .map(|record| record.created_at.clone())
                    .unwrap_or_else(|| ts.clone()),
                last_seen_at: ts.clone(),
                rescue_head: Some(format!("broker-{}-worktree", self.config.operation_id)),
                released_at: None,
                session: None,
                marker_nonce: self.config.marker_nonce.clone(),
                reclaim: Some(ReclaimInfo {
                    op: self.config.operation_id.clone(),
                    phase: if done { "done" } else if preserved { "preserved" } else { "intent" }.to_string(),
                    trash_path: path_text(&self.config.protected)?.to_string(),
                    dir_identity: Some(format!(
                        "{}:{}",
                        self.config.source_identity.device, self.config.source_identity.inode
                    )),
                    ignore_digest: None,
                    delete_started: done,
                    history_snapshot: None,
                    gate_passed: done,
                    rescue_checkpoint: Some(journal.worktree_checkpoint.clone()),
                    started_at: previous
                        .as_ref()
                        .and_then(|record| record.reclaim.as_ref())
                        .map(|info| info.started_at.clone())
                        .unwrap_or_else(|| ts.clone()),
                    reclaimed_at: done.then_some(ts.clone()),
                    keep_branch: self.config.keep_branch,
                    saved_files: journal
                        .entries
                        .iter()
                        .filter(|entry| entry.kind == "file" && entry.source_role == "worktree")
                        .count() as u64,
                    saved_bytes: journal
                        .entries
                        .iter()
                        .filter(|entry| entry.kind == "file" && entry.source_role == "worktree")
                        .map(|entry| entry.size)
                        .sum(),
                    ignored_files: 0,
                    ignored_bytes: 0,
                    bytes_freed: None,
                    vcs_cleanup: Some(VcsCleanup {
                        kind: "git-worktree".to_string(),
                        admin_dir: path_text(&self.config.git)?.to_string(),
                        common_dir: path_text(&self.config.common)?.to_string(),
                        gitdir_expect: path_text(&self.config.workspace.join(".git"))?.to_string(),
                        state: if done { "done" } else if preserved { "preserved" } else { "pending" }.to_string(),
                        detail: Some(
                            "fresh B-controlled linked prototype; complete opaque common rescue"
                                .to_string(),
                        ),
                    }),
                    note: Some(if preserved {
                        "terminal preservation; original archive pins retained indefinitely; physical artifacts unchanged; no removal or freed-space claim"
                    } else {
                        "unshipped broker-linked-prototype; no physical freed-space claim"
                    }.to_string()),
                    due_at: None,
                }),
            };
            registry.write_record(&self.authority, &record)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InventoryRow {
    identity: HandleIdentity,
    kind: String,
    size: u64,
    mode: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Inventory(BTreeMap<String, InventoryRow>);

fn broker_uid(path: &Path) -> Result<u32, CheckpointError> {
    // The protected common boundary has already proved that this root is B's.
    std::fs::metadata(path)
        .map(|metadata| metadata.uid())
        .map_err(|_| failure("cannot inspect common owner"))
}

fn inventory(
    root: &PlatformRootedDir,
    root_path: &Path,
    owner: u32,
    broker_owned: bool,
) -> Result<Inventory, CheckpointError> {
    let mut rows = BTreeMap::new();
    let mut pending = vec![String::new()];
    while let Some(dir) = pending.pop() {
        if dir.split('/').count() > 32 {
            return Err(failure("linked archive depth exceeds 32"));
        }
        let budget = ByteBudget::custom(
            "linked-complete-inventory",
            (MAX_ARCHIVE_ENTRIES - rows.len()) as u64,
        );
        let entries = if dir.is_empty() {
            root.walk_list(&root.walk_root()?, "<linked-root>", budget)?
        } else {
            root.read_dir_bounded(&dir, budget)?
                .ok_or_else(|| failure("linked archive directory vanished"))?
        };
        for entry in entries {
            if rows.len() >= MAX_ARCHIVE_ENTRIES {
                return Err(failure("linked archive inventory exceeds 2048 entries"));
            }
            let name = entry
                .name
                .to_str()
                .ok_or_else(|| failure("linked archive requires UTF8 names"))?;
            let rel = if dir.is_empty() {
                name.to_string()
            } else {
                format!("{dir}/{name}")
            };
            checkpoint_fs::validate_rel_path(&rel)?;
            let meta = root
                .metadata(&rel)?
                .ok_or_else(|| failure("linked archive entry vanished"))?;
            if !matches!(meta.kind, EntryKind::File | EntryKind::Dir) {
                return Err(failure(
                    "complete linked archive refuses links and special entries",
                ));
            }
            let stat_path = root_path.join(&rel);
            let stat = std::fs::symlink_metadata(&stat_path)
                .map_err(|_| failure("cannot inspect linked archive ownership"))?;
            if stat.uid() != owner || (broker_owned && stat.mode() & 0o022 != 0) {
                return Err(failure(
                    "linked archive ownership or write permissions differ from fresh profile",
                ));
            }
            let facts = meta
                .facts
                .ok_or_else(|| failure("missing linked entry identity"))?;
            let row = InventoryRow {
                identity: HandleIdentity {
                    device: facts
                        .device
                        .ok_or_else(|| failure("missing linked entry device"))?,
                    inode: facts
                        .inode
                        .ok_or_else(|| failure("missing linked entry inode"))?,
                },
                kind: if meta.kind == EntryKind::File {
                    "file"
                } else {
                    "directory"
                }
                .to_string(),
                size: stat.len(),
                mode: stat.mode() & checkpoint_fs::MODE_MASK,
            };
            if row.identity.device != stat.dev() || row.identity.inode != stat.ino() {
                return Err(failure("linked inventory entry changed during observation"));
            }
            if row.kind == "directory" {
                pending.push(rel.clone());
            }
            rows.insert(rel, row);
        }
    }
    root.revalidate_binding()?;
    Ok(Inventory(rows))
}

fn preflight_mutation_parents(
    protected: &ProtectedRoot,
    root: &PlatformRootedDir,
    inventory: &Inventory,
    role: &str,
) -> Result<(), CheckpointError> {
    let mut checked = std::collections::BTreeSet::new();
    for (path, row) in &inventory.0 {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        if !checked.insert(parent) {
            continue;
        }
        let expected = if parent.is_empty() {
            root.identity()
        } else {
            let parent = inventory
                .0
                .get(parent)
                .ok_or_else(|| failure("mutation parent missing from complete inventory"))?;
            if parent.kind != "directory" {
                return Err(failure("mutation parent is not a directory"));
            }
            parent.identity
        };
        if row.kind == "directory" {
            protected.preflight_directory_parent_access(
                root,
                path,
                directory_scope(role, path)?,
                expected,
            )?;
        } else if let Some(metadata) = metadata_role(role, path) {
            protected.preflight_metadata_parent_access(root, metadata, expected)?;
        } else if role == "worktree" {
            ordinary_path(path)?;
            protected.preflight_regular_parent_access(root, path, expected)?;
        } else {
            return Err(failure("unsupported per-worktree metadata file"));
        }
    }
    Ok(())
}

fn ordinary_path(path: &str) -> Result<(), CheckpointError> {
    if checkpoint_fs::validate_rel_path(path)?.iter().any(|part| {
        matches!(
            part.as_str(),
            ".git"
                | ".hg"
                | ".svn"
                | ".bzr"
                | ".jj"
                | ".sl"
                | ".checkpoints"
                | ".checkpoint-workspace"
        )
    }) {
        return Err(failure("unsupported nested metadata in linked worktree"));
    }
    Ok(())
}

fn metadata_role(role: &str, path: &str) -> Option<LinkedMetadataLeaf> {
    match (role, path) {
        ("worktree", ".git") => Some(LinkedMetadataLeaf::GitFile),
        ("worktree", ".checkpoint-workspace") => Some(LinkedMetadataLeaf::WorkspaceMarker),
        ("admin", "HEAD") => Some(LinkedMetadataLeaf::AdminHead),
        ("admin", "ORIG_HEAD") => Some(LinkedMetadataLeaf::AdminOrigHead),
        ("admin", "index") => Some(LinkedMetadataLeaf::AdminIndex),
        ("admin", "commondir") => Some(LinkedMetadataLeaf::AdminCommonDir),
        ("admin", "gitdir") => Some(LinkedMetadataLeaf::AdminBacklink),
        ("admin", "logs/HEAD") => Some(LinkedMetadataLeaf::AdminHeadLog),
        _ => None,
    }
}

fn directory_scope(role: &str, path: &str) -> Result<EmptyDirectoryScope, CheckpointError> {
    match (role, path) {
        ("worktree", path) => {
            ordinary_path(path)?;
            Ok(EmptyDirectoryScope::Project)
        }
        ("admin", "logs") => Ok(EmptyDirectoryScope::AdminLogs),
        ("admin", "refs") => Ok(EmptyDirectoryScope::AdminRefs),
        _ => Err(failure("unsupported linked administrative directory")),
    }
}

type RescueRows = BTreeMap<String, (String, u64, u32)>;

struct VerifiedArchive {
    files: RescueRows,
    directories: BTreeMap<String, u32>,
    root_mode: u32,
}
struct VerifiedRescues {
    generation: PinGeneration,
    archives: BTreeMap<String, VerifiedArchive>,
}

fn rescue_payload(reader: &StoreReader, id: &str) -> Result<JsonValue, CheckpointError> {
    let record = reader
        .records
        .read(&RecordId::new(id)?)
        .map_err(|error| error.into_checkpoint("linked rescue record"))?;
    checkpoint_history::lanes::read_manifest(&reader.blobs, &reader.registry, &record, "files")
        .map_err(|error| error.into_checkpoint("linked rescue manifest"))
}

fn archive_extension(payload: &JsonValue) -> Result<&JsonObject, CheckpointError> {
    let extension = payload
        .as_object()
        .and_then(|value| value.get("linked_archive"))
        .and_then(JsonValue::as_object)
        .ok_or_else(|| failure("missing complete linked archive extension"))?;
    if extension.get("version") != Some(&JsonValue::Int(1)) {
        return Err(failure("unsupported linked archive extension version"));
    }
    Ok(extension)
}

fn rescue_root_mode(reader: &StoreReader, id: &str) -> Result<u32, CheckpointError> {
    let payload = rescue_payload(reader, id)?;
    let mode = state::number(archive_extension(&payload)?, "root_mode")?;
    if mode > u64::from(checkpoint_fs::MODE_MASK) {
        return Err(failure("invalid archived root mode"));
    }
    Ok(mode as u32)
}

fn admin_inventory_root_mode(
    reader: &StoreReader,
    id: &str,
    path: &str,
) -> Result<u32, CheckpointError> {
    let payload = rescue_payload(reader, id)?;
    let dirs = archive_extension(&payload)?
        .get("directories")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| failure("missing archived directory inventory"))?;
    let mut mode = None;
    for value in dirs {
        let row = value
            .as_object()
            .ok_or_else(|| failure("invalid archived directory"))?;
        if state::text(row, "path")? == path {
            let value = state::number(row, "mode")?;
            if mode.is_some() || value > u64::from(checkpoint_fs::MODE_MASK) {
                return Err(failure("duplicate or invalid archived admin root mode"));
            }
            mode = Some(value as u32);
        }
    }
    mode.ok_or_else(|| failure("admin root is missing from full common archive"))
}

fn rescue_rows(reader: &StoreReader, id: &str) -> Result<RescueRows, CheckpointError> {
    let payload = rescue_payload(reader, id)?;
    let object = payload
        .as_object()
        .ok_or_else(|| failure("invalid linked FILES rescue"))?;
    if object
        .get("skipped")
        .and_then(JsonValue::as_array)
        .is_none_or(|skipped| !skipped.is_empty())
    {
        return Err(failure("linked rescue contains skipped entries"));
    }
    let entries = object
        .get("entries")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| failure("missing linked rescue entries"))?;
    if entries.len() > MAX_ARCHIVE_ENTRIES {
        return Err(failure("linked rescue entries exceed bound"));
    }
    let mut rows = BTreeMap::new();
    for value in entries {
        let row = value
            .as_object()
            .ok_or_else(|| failure("invalid linked rescue entry"))?;
        if state::text(row, "kind")? != "file" {
            return Err(failure("linked rescue contains nonregular entry"));
        }
        let path = state::text(row, "path")?.to_string();
        checkpoint_fs::validate_rel_path(&path)?;
        let hash = state::text(row, "hash")?.to_string();
        ContentHash::new(hash.clone())?;
        let size = state::number(row, "size")?;
        let mode = state::number(row, "mode")?;
        if mode > u64::from(checkpoint_fs::MODE_MASK)
            || rows.insert(path, (hash, size, mode as u32)).is_some()
        {
            return Err(failure("invalid linked rescue mode or duplicate path"));
        }
    }
    Ok(rows)
}

impl LinkedSession {
    fn verify_archive(
        &self,
        root: &PlatformRootedDir,
        inventory: &Inventory,
        checkpoint: &str,
    ) -> Result<(), CheckpointError> {
        let reader = StoreReader::from_authority(&self.config.store, &self.authority)?;
        let rows = rescue_rows(&reader, checkpoint)?;
        if rows.len()
            != inventory
                .0
                .values()
                .filter(|row| row.kind == "file")
                .count()
        {
            return Err(failure(
                "complete archive and current file inventories differ",
            ));
        }
        for (path, expected) in &inventory.0 {
            if expected.kind != "file" {
                continue;
            }
            let file = root
                .open_regular_file(path)?
                .ok_or_else(|| failure("archive source vanished before effects"))?;
            if identity(&file)? != expected.identity {
                return Err(failure("archive source identity changed before effects"));
            }
            let mut bytes = Vec::new();
            (&file)
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| failure("cannot verify complete archive before effects"))?;
            let metadata = file
                .metadata()
                .map_err(|_| failure("cannot inspect verified archive source"))?;
            let actual = (
                {
                    let _profile_hash =
                        checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::SourceHash);
                    checkpoint_format::sha256_hex(&bytes)
                },
                bytes.len() as u64,
                metadata.mode() & checkpoint_fs::MODE_MASK,
            );
            if rows.get(path) != Some(&actual) {
                return Err(failure(
                    "complete archive bytes/modes changed before effects",
                ));
            }
        }
        root.revalidate_binding()?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn archive(
        &self,
        root: &PlatformRootedDir,
        source: &Path,
        inventory: &Inventory,
        now_ms: u64,
        suffix: &str,
        held: &mut Vec<File>,
        directories: &mut Vec<PlatformRootedDir>,
    ) -> Result<(String, RescueRows), CheckpointError> {
        let _profile = checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::ArchiveCapture);
        let mut entries = Vec::new();
        let mut archive_directories = Vec::new();
        let mut rows = BTreeMap::new();
        let mut total = 0u64;
        for (path, row) in &inventory.0 {
            if row.kind == "directory" {
                directories.push(open_root(&source.join(path), row.identity)?);
                archive_directories.push(JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(path.clone())),
                    ("mode", JsonValue::Int(row.mode.into())),
                ])));
                continue;
            }
            let _profile_file =
                checkpoint_fs::profile::span(checkpoint_fs::profile::Metric::ArchiveFile);
            let file = root
                .open_regular_file(path)?
                .ok_or_else(|| failure("archive source vanished"))?;
            let before = file
                .metadata()
                .map_err(|_| failure("cannot inspect archive source"))?;
            if identity(&file)? != row.identity
                || before.mode() & checkpoint_fs::MODE_MASK != row.mode
                || before.len() != row.size
                || row.size > MAX_FILE_BYTES
            {
                return Err(failure("archive source changed or exceeds file bound"));
            }
            let mut bytes = Vec::new();
            (&file)
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| failure("cannot read complete linked archive source"))?;
            let after = file
                .metadata()
                .map_err(|_| failure("cannot reinspect archive source"))?;
            if bytes.len() as u64 != row.size
                || before.len() != after.len()
                || before.mode() != after.mode()
                || before.mtime() != after.mtime()
                || before.mtime_nsec() != after.mtime_nsec()
                || before.ctime() != after.ctime()
                || before.ctime_nsec() != after.ctime_nsec()
            {
                return Err(failure("linked source changed during archive read"));
            }
            total = total
                .checked_add(row.size)
                .ok_or_else(|| failure("linked archive byte overflow"))?;
            if total > MAX_ARCHIVE_BYTES {
                return Err(failure("complete linked archive exceeds 128MiB"));
            }
            let receipt = self
                .publisher
                .publish_bytes("linked opaque rescue", &bytes)?;
            let hash = receipt.hash.as_str().to_string();
            rows.insert(path.clone(), (hash.clone(), row.size, row.mode));
            entries.push(JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(path.clone())),
                ("kind", JsonValue::from("file")),
                ("hash", JsonValue::from(hash)),
                ("size", JsonValue::Int(row.size as i64)),
                ("mode", JsonValue::Int(row.mode.into())),
            ])));
            held.push(file);
        }
        entries.sort_by(|a, b| {
            state::text(a.as_object().expect("constructed row"), "path")
                .expect("constructed path")
                .encode_utf16()
                .cmp(
                    state::text(b.as_object().expect("constructed row"), "path")
                        .expect("constructed path")
                        .encode_utf16(),
                )
        });
        let ts = checkpoint_store::iso_ms_utc(
            i64::try_from(now_ms).map_err(|_| failure("invalid linked clock"))?,
        );
        let root_id = checkpoint_capture::root_identity(source);
        let root_mode = std::fs::symlink_metadata(source)
            .map_err(|_| failure("cannot inspect archived root mode"))?
            .mode()
            & checkpoint_fs::MODE_MASK;
        root.revalidate_binding()?;
        let payload = JsonValue::Object(JsonObject::from([
            ("root_id", JsonValue::from(root_id)),
            ("captured_at", JsonValue::from(ts.clone())),
            (
                "ignore",
                JsonValue::Object(JsonObject::from([
                    ("source", JsonValue::Null),
                    ("patterns", JsonValue::Array(vec![])),
                ])),
            ),
            (
                "linked_archive",
                JsonValue::Object(JsonObject::from([
                    ("version", JsonValue::Int(1)),
                    ("root_mode", JsonValue::Int(root_mode.into())),
                    ("directories", JsonValue::Array(archive_directories)),
                ])),
            ),
            ("entries", JsonValue::Array(entries)),
            ("skipped", JsonValue::Array(vec![])),
        ]));
        let config_bytes = self
            .authority
            .read_file_bounded("store.json", ByteBudget::STORE_CONFIG)?
            .ok_or_else(|| failure("missing linked store config"))?;
        let config = checkpoint_format::config::decode_config(
            std::str::from_utf8(&config_bytes).map_err(|_| failure("invalid store UTF8"))?,
            "linked store",
        )?;
        let head = format!("broker-{}-{suffix}", self.config.operation_id);
        let mut args = CheckpointArgs::new(vec![("files".to_string(), payload)], &ts);
        args.head = Some(&head);
        args.source_tree = Some(source);
        args.message = Some("Complete opaque linked-worktree rescue (unshipped prototype)");
        let receipt = checkpoint(
            &self.publisher,
            &self.config.project_id,
            config
                .root_id()
                .ok_or_else(|| failure("missing store root ID"))?,
            move || now_ms,
            &args,
        )?;
        Ok((receipt.record.id().into_string(), rows))
    }
}

//! Opt-in Linux protected regular-leaf capability for owned-fixture work.
//!
//! The caller owns journal/pin/consent authority. Before `move_into_slot`, it
//! must durably bind the fresh slot and `identity()` to the operation and its
//! exact rescue. Before `compare_and_unlink`, it must have durable MOVED and
//! DELETE_INTENT records and a verified live rescue pin. A PREPARED operation
//! found after restart remains ambiguous even when `reopen_slot` can inspect
//! its occupant. No API here replays a source pathname or cleans up on Drop.
//!
//! U cannot mutate the protected namespace. B and the registered administrator
//! are trusted; their code must serialize all operations for each slot. This
//! protects names, not writes through retained FDs, mappings or hardlinks
//! (H76). A U owner can also change a mode after its held-metadata check;
//! there is no promise of zero late writes or late mode changes. Process
//! restart tests do not establish power-loss durability.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use sha2::{Digest, Sha256};

use crate::backend::std_impl::StdDir;
use crate::backend::{file_identity, same_file, DirHandle, HandleIdentity};
use crate::error::io as io_err;
use crate::{validate_rel_path, StdRootedDir};

/// The one regular-leaf child of a fresh protected slot.
pub const SLOT_FILE_NAME: &str = "old";
const OLD: &str = SLOT_FILE_NAME;

mod custody;
mod linked;
mod permissions;
mod resources;
pub use custody::read_supervisor_handover_pipe;
pub use linked::{
    create_linked_archive_output, set_linked_archive_root_mode, EmptyDirectoryScope,
    LinkedMetadataLeaf, ManagedRootBoundary, ManagedRootOwner, ManagedRootRegistration,
    MovedDirectory, PreparedDirectory,
};
pub use resources::{check_linked_descriptor_budget, LinkedDescriptorBudget};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceOwner {
    Project,
    Broker,
}

/// An explicit administrator-provided enrollment. The protected identity is
/// persisted at enrollment, not rediscovered from the current name at restart.
#[derive(Debug, Clone, Copy)]
pub struct Registration {
    pub project_uid: u32,
    pub trusted_admin_uid: u32,
    pub mount_id: u64,
    pub protected_identity: HandleIdentity,
    pub source_identity: HandleIdentity,
}

/// A B-owned 0700 root beneath a verified administrator-controlled chain.
/// No directory descriptor, ordinary RootedDir or Clone is exported.
pub struct ProtectedRoot {
    root: StdRootedDir,
    registration: Registration,
    broker_uid: u32,
}

/// A fresh empty slot plus a live source witness. Dropping it does nothing.
pub struct PreparedLeaf<'a> {
    protected: &'a ProtectedRoot,
    source: &'a StdRootedDir,
    source_rel: String,
    source_parent: StdDir,
    source_name: String,
    slot_id: String,
    slot: StdDir,
    file: File,
    identity: HandleIdentity,
    owner: SourceOwner,
    max_bytes: u64,
}

/// A regular inode held in one protected slot. No original path is retained.
/// Errors retain the namespace entry unless the irreversible syscall already
/// succeeded; `is_removed` distinguishes an unlink followed by sync failure.
pub struct MovedLeaf<'a> {
    protected: &'a ProtectedRoot,
    slot_id: String,
    slot: StdDir,
    file: File,
    identity: HandleIdentity,
    removed: bool,
    owner: SourceOwner,
    max_bytes: u64,
}

fn refused(code: &'static str, reason: &str) -> CheckpointError {
    checkpoint_format::error::refusal(code, reason, JsonObject::new())
}

fn slot_error(
    mut error: CheckpointError,
    slot_id: &str,
    stage: &'static str,
    effect: &'static str,
) -> CheckpointError {
    error.detail.set("slot_id", JsonValue::from(slot_id));
    error.detail.set("stage", JsonValue::from(stage));
    error.detail.set("effect", JsonValue::from(effect));
    error
}

/// Mount identity comes from the opened handle, not st_dev. A missing or
/// malformed proc witness refuses rather than substituting device equality.
fn mount_id(file: &File) -> Result<u64, CheckpointError> {
    let path = format!("/proc/self/fdinfo/{}", file.as_raw_fd());
    let text = std::fs::read_to_string(&path)
        .map_err(|error| io_err(error, "read mount identity", &path))?;
    text.lines()
        .find_map(|line| line.strip_prefix("mnt_id:").map(str::trim))
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| {
            refused(
                "fs/broker-mount-unavailable",
                "opened mount identity is unavailable",
            )
        })
}

fn require_mount(file: &File, expected: u64) -> Result<(), CheckpointError> {
    if mount_id(file)? != expected {
        return Err(refused(
            "fs/broker-mount-mismatch",
            "opened source and protected slot must be on the registered mount",
        ));
    }
    let filesystem = rustix::fs::fstatfs(file)
        .map_err(|error| io_err(error.into(), "inspect filesystem", "<broker>"))?;
    if filesystem.f_type != 0xef53 {
        return Err(refused(
            "fs/broker-filesystem-unsupported",
            "the protected-leaf prototype requires the registered ext4 mount",
        ));
    }
    Ok(())
}

fn require_ext4_mount(expected: u64) -> Result<(), CheckpointError> {
    let table = std::fs::read_to_string("/proc/self/mountinfo")
        .map_err(|error| io_err(error, "read registered mount profile", "<broker>"))?;
    for line in table.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            return Err(refused(
                "fs/broker-mount-unavailable",
                "malformed mount profile",
            ));
        };
        if before
            .split_whitespace()
            .next()
            .and_then(|id| id.parse::<u64>().ok())
            == Some(expected)
        {
            if after.split_whitespace().next() == Some("ext4") {
                return Ok(());
            }
            return Err(refused(
                "fs/broker-filesystem-unsupported",
                "the registered mount must be ext4",
            ));
        }
    }
    Err(refused(
        "fs/broker-mount-unavailable",
        "the registered mount is absent from this mount namespace",
    ))
}

fn no_acl(file: &File) -> Result<(), CheckpointError> {
    for name in ["system.posix_acl_access", "system.posix_acl_default"] {
        let mut bytes = [0_u8; 4096];
        match rustix::fs::fgetxattr(file, name, &mut bytes[..]) {
            Err(rustix::io::Errno::NODATA) => {}
            Ok(_) | Err(rustix::io::Errno::RANGE) => {
                return Err(refused(
                    "fs/broker-protected-acl",
                    "extended ACLs on the protected ancestor chain are outside this profile",
                ));
            }
            Err(error) => return Err(io_err(error.into(), "inspect protected ACL", "<broker>")),
        }
    }
    Ok(())
}

fn protected_directory(
    dir: &StdDir,
    registration: Registration,
    broker_uid: u32,
    private: bool,
) -> Result<(), CheckpointError> {
    let metadata = dir
        .broker_file()
        .metadata()
        .map_err(|error| io_err(error, "inspect protected directory", "<broker>"))?;
    let owner = metadata.uid();
    if ![0, broker_uid, registration.trusted_admin_uid].contains(&owner)
        || metadata.mode() & 0o022 != 0
        || (private && (owner != broker_uid || metadata.mode() & 0o7777 != 0o700))
    {
        return Err(refused(
            "fs/broker-protected-permissions",
            "protected directories require trusted ownership and no foreign write rights; slots require B-owned 0700",
        ));
    }
    no_acl(dir.broker_file())
}

fn open_protected_chain(
    path: &Path,
    registration: Registration,
    broker_uid: u32,
) -> Result<StdDir, CheckpointError> {
    open_controlled_chain(path, registration, broker_uid, true)
}

fn open_controlled_chain(
    path: &Path,
    registration: Registration,
    broker_uid: u32,
    private: bool,
) -> Result<StdDir, CheckpointError> {
    if !path.is_absolute() {
        return Err(refused(
            "fs/path-invalid",
            "the protected root path must be absolute",
        ));
    }
    let mut dir = StdDir::open_root(Path::new("/"))
        .map_err(|error| io_err(error, "open protected ancestor", "/"))?;
    protected_directory(&dir, registration, broker_uid, false)?;
    for component in path.components() {
        match component {
            Component::RootDir => continue,
            Component::Normal(name) => {
                dir = dir.open_subdir(name).map_err(|error| {
                    io_err(
                        error,
                        "open protected ancestor no-follow",
                        &path.display().to_string(),
                    )
                })?;
                protected_directory(&dir, registration, broker_uid, false)?;
            }
            _ => {
                return Err(refused(
                    "fs/path-invalid",
                    "invalid protected ancestor component",
                ))
            }
        }
    }
    protected_directory(&dir, registration, broker_uid, private)?;
    require_mount(dir.broker_file(), registration.mount_id)?;
    require_ext4_mount(registration.mount_id)?;
    if dir
        .identity()
        .map_err(|error| io_err(error, "witness protected root", "<broker>"))?
        != registration.protected_identity
    {
        return Err(refused(
            "fs/root-identity-changed",
            "the protected root no longer names its enrolled identity",
        ));
    }
    Ok(dir)
}

fn identity(file: &File) -> Result<HandleIdentity, CheckpointError> {
    file_identity(file)
        .map_err(|error| io_err(error, "witness regular leaf", "<broker>"))?
        .ok_or_else(|| {
            refused(
                "fs/broker-identity-unavailable",
                "regular leaf identity is unavailable",
            )
        })
}

fn owned_regular_as(
    file: &File,
    registration: Registration,
    broker_uid: u32,
    owner: SourceOwner,
    max_bytes: u64,
) -> Result<(), CheckpointError> {
    let metadata = file
        .metadata()
        .map_err(|error| io_err(error, "inspect regular leaf", "<broker>"))?;
    let expected_uid = if owner == SourceOwner::Project {
        registration.project_uid
    } else {
        broker_uid
    };
    if !metadata.is_file() || metadata.uid() != expected_uid {
        return Err(refused(
            "fs/broker-source-type-owner",
            "the admitted leaf must be a regular file owned by the registered project UID",
        ));
    }
    if owner == SourceOwner::Broker {
        if metadata.mode() & 0o022 != 0 {
            return Err(refused(
                "fs/broker-source-permissions",
                "broker metadata cannot grant foreign write access",
            ));
        }
        no_acl(file)?;
    }
    if metadata.len() > max_bytes {
        return Err(crate::error::budget_exceeded(
            "<linked-metadata>",
            "linked-metadata",
            metadata.len(),
            max_bytes,
        ));
    }
    require_mount(file, registration.mount_id)
}

fn owned_source_parent(dir: &StdDir, registration: Registration) -> Result<(), CheckpointError> {
    let metadata = dir
        .broker_file()
        .metadata()
        .map_err(|error| io_err(error, "inspect source parent", "<broker>"))?;
    if metadata.uid() != registration.project_uid || metadata.mode() & 0o1000 != 0 {
        return Err(refused(
            "fs/broker-source-owner",
            "source roots and parents must be U-owned and non-sticky",
        ));
    }
    require_mount(dir.broker_file(), registration.mount_id)
}

fn sync_directory(dir: &StdDir, operation: &'static str) -> Result<(), CheckpointError> {
    match dir
        .sync_dir()
        .map_err(|error| io_err(error, operation, "<broker>"))?
    {
        true => Ok(()),
        false => Err(refused(
            "fs/broker-sync-unavailable",
            "a required directory durability barrier is unavailable",
        )),
    }
}

fn sync_both(
    source: &StdDir,
    slot: &StdDir,
    boundary: &dyn Fn(&str),
    source_boundary: &str,
    slot_boundary: &str,
) -> Result<(), CheckpointError> {
    // Attempt both barriers even if the first fails. Neither error can turn
    // an already-completed namespace move into a no-effect report.
    let source_result = sync_directory(source, "sync source parent");
    if source_result.is_ok() {
        boundary(source_boundary);
    }
    let slot_result = sync_directory(slot, "sync protected slot");
    if slot_result.is_ok() {
        boundary(slot_boundary);
    }
    match (source_result, slot_result) {
        (Ok(()), Ok(())) => Ok(()),
        (source, slot) => {
            let mut error = refused(
                "fs/broker-move-sync-failed",
                "the move occurred but its directory durability is unconfirmed",
            );
            error
                .detail
                .set("source_synced", JsonValue::Bool(source.is_ok()));
            error
                .detail
                .set("slot_synced", JsonValue::Bool(slot.is_ok()));
            if let Err(source) = source {
                error
                    .detail
                    .set("source_error", JsonValue::from(source.message));
            }
            if let Err(slot) = slot {
                error
                    .detail
                    .set("slot_error", JsonValue::from(slot.message));
            }
            Err(error)
        }
    }
}

impl ProtectedRoot {
    pub fn open(path: &Path, registration: Registration) -> Result<Self, CheckpointError> {
        let broker_uid = rustix::process::geteuid().as_raw();
        if broker_uid == 0
            || [0, broker_uid, registration.trusted_admin_uid].contains(&registration.project_uid)
        {
            return Err(refused(
                "fs/broker-principals",
                "B must run unprivileged and U must be distinct from B, T and root",
            ));
        }
        let checked = open_protected_chain(path, registration, broker_uid)?;
        let root = StdRootedDir::open(path)?;
        if checked
            .identity()
            .map_err(|error| io_err(error, "witness protected root", "<broker>"))?
            != root.identity()
        {
            return Err(refused(
                "fs/root-identity-changed",
                "protected root changed during enrollment",
            ));
        }
        Ok(Self {
            root,
            registration,
            broker_uid,
        })
    }

    pub fn identity(&self) -> HandleIdentity {
        self.root.identity()
    }

    fn revalidate(&self) -> Result<(), CheckpointError> {
        self.root.revalidate_binding()?;
        let path = self.root.acquired_from.as_deref().ok_or_else(|| {
            refused(
                "fs/broker-root-unbound",
                "protected root has no enrollment path",
            )
        })?;
        open_protected_chain(path, self.registration, self.broker_uid)?;
        Ok(())
    }

    fn source_parent_as(
        &self,
        source: &StdRootedDir,
        rel: &str,
        owner: SourceOwner,
    ) -> Result<(StdDir, String), CheckpointError> {
        self.revalidate()?;
        source.revalidate_binding()?;
        let acquired = source.acquired_from.as_deref().ok_or_else(|| {
            refused(
                "fs/broker-source-unbound",
                "a source root needs an independent registered path binding",
            )
        })?;
        let canonical = std::fs::canonicalize(acquired)
            .map_err(|error| io_err(error, "witness source root path", rel))?;
        source.assert_path_binding(&canonical)?;
        if owner == SourceOwner::Broker {
            let mut registration = self.registration;
            registration.protected_identity = source.identity();
            open_controlled_chain(acquired, registration, self.broker_uid, false)?;
        }
        let protected_path = self
            .root
            .acquired_from
            .as_deref()
            .expect("enrolled protected path");
        if canonical.starts_with(protected_path) || protected_path.starts_with(&canonical) {
            return Err(refused(
                "fs/broker-root-overlap",
                "source and protected roots must not overlap",
            ));
        }
        let components = validate_rel_path(rel)?;
        let mut dir = source.root_handle_clone()?;
        source.check_not_forbidden(&dir, rel)?;
        self.source_directory(&dir, owner)?;
        for component in &components[..components.len() - 1] {
            dir = dir
                .open_subdir_no_xdev(OsStr::new(component))
                .map_err(|error| super::no_xdev_err(error, rel))?;
            source.check_not_forbidden(&dir, rel)?;
            if dir
                .identity()
                .map_err(|error| io_err(error, "witness source parent", rel))?
                == self.identity()
            {
                return Err(refused(
                    "fs/broker-root-overlap",
                    "source traversal entered the protected root",
                ));
            }
            self.source_directory(&dir, owner)?;
        }
        Ok((dir, components.last().expect("validated leaf").clone()))
    }

    fn source_directory(&self, dir: &StdDir, owner: SourceOwner) -> Result<(), CheckpointError> {
        if owner == SourceOwner::Project {
            return owned_source_parent(dir, self.registration);
        }
        protected_directory(dir, self.registration, self.broker_uid, false)?;
        if dir
            .broker_file()
            .metadata()
            .map_err(|e| io_err(e, "inspect broker source", "<linked-metadata>"))?
            .uid()
            != self.broker_uid
        {
            return Err(refused(
                "fs/broker-source-owner",
                "linked administrative roots and parents must be B-owned",
            ));
        }
        require_mount(dir.broker_file(), self.registration.mount_id)
    }

    fn slot(&self, slot_id: &str) -> Result<StdDir, CheckpointError> {
        let components = validate_rel_path(slot_id)?;
        if components.len() != 1 {
            return Err(refused("fs/path-invalid", "slot ID must be one component"));
        }
        self.revalidate()?;
        let slot = self
            .root
            .root
            .open_subdir_no_xdev(OsStr::new(slot_id))
            .map_err(|error| super::no_xdev_err(error, slot_id))?;
        protected_directory(&slot, self.registration, self.broker_uid, true)?;
        require_mount(slot.broker_file(), self.registration.mount_id)?;
        Ok(slot)
    }

    /// Reserve a never-reused empty slot and hold a readable regular source
    /// inode. Persist the returned identity and slot ID before movement.
    pub fn prepare_regular<'a>(
        &'a self,
        source: &'a StdRootedDir,
        rel: &str,
        slot_id: &str,
    ) -> Result<PreparedLeaf<'a>, CheckpointError> {
        if source.identity() != self.registration.source_identity {
            return Err(refused(
                "fs/broker-source-unregistered",
                "source authority is not the enrolled root",
            ));
        }
        if validate_rel_path(rel)?.iter().any(|component| {
            matches!(
                component.as_str(),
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
            return Err(refused(
                "fs/broker-protected-metadata",
                "the regular-leaf prototype cannot consume VCS, store or workspace metadata",
            ));
        }
        self.prepare_leaf_as(source, rel, slot_id, SourceOwner::Project, u64::MAX)
    }

    fn prepare_leaf_as<'a>(
        &'a self,
        source: &'a StdRootedDir,
        rel: &str,
        slot_id: &str,
        owner: SourceOwner,
        max_bytes: u64,
    ) -> Result<PreparedLeaf<'a>, CheckpointError> {
        if source.identity() != self.registration.source_identity {
            return Err(refused(
                "fs/broker-source-unregistered",
                "source authority is not the enrolled root",
            ));
        }
        let (source_parent, source_name) = self.source_parent_as(source, rel, owner)?;
        let file = source_parent
            .open_file(OsStr::new(&source_name))
            .map_err(|error| io_err(error, "open source leaf no-follow", rel))?;
        owned_regular_as(&file, self.registration, self.broker_uid, owner, max_bytes)?;
        let identity = identity(&file)?;
        let slot = self.reserve_slot(slot_id)?;
        Ok(PreparedLeaf {
            protected: self,
            source,
            source_rel: rel.to_string(),
            source_parent,
            source_name,
            slot_id: slot_id.to_string(),
            slot,
            file,
            identity,
            owner,
            max_bytes,
        })
    }

    fn reserve_slot(&self, slot_id: &str) -> Result<StdDir, CheckpointError> {
        let components = validate_rel_path(slot_id)?;
        if components.len() != 1 {
            return Err(refused("fs/path-invalid", "slot ID must be one component"));
        }
        self.root
            .root
            .create_dir(OsStr::new(slot_id))
            .map_err(|error| io_err(error, "reserve fresh protected slot", slot_id))?;
        self.root
            .root
            .chmod(OsStr::new(slot_id), 0o700)
            .map_err(|error| io_err(error, "restrict protected slot", slot_id))?;
        let slot = self.slot(slot_id)?;
        sync_directory(&slot, "sync fresh protected slot")?;
        sync_directory(&self.root.root, "sync protected slot reservation")?;
        Ok(slot)
    }

    /// Inspect only the enrolled never-reused protected slot. `None` does
    /// not prove whether movement/removal/return occurred. The coordinator
    /// must retain pins and report uncertainty from its own durable state.
    pub fn reopen_slot<'a>(
        &'a self,
        slot_id: &str,
        expected: HandleIdentity,
    ) -> Result<Option<MovedLeaf<'a>>, CheckpointError> {
        self.reopen_leaf_as(slot_id, expected, SourceOwner::Project, u64::MAX)
    }

    fn reopen_leaf_as<'a>(
        &'a self,
        slot_id: &str,
        expected: HandleIdentity,
        owner: SourceOwner,
        max_bytes: u64,
    ) -> Result<Option<MovedLeaf<'a>>, CheckpointError> {
        let slot = match self.slot(slot_id) {
            Err(error) if error.code == "ENOENT" => return Ok(None),
            result => result?,
        };
        let file = match slot.open_file(OsStr::new(OLD)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            result => {
                result.map_err(|error| io_err(error, "reopen protected leaf no-follow", slot_id))?
            }
        };
        owned_regular_as(&file, self.registration, self.broker_uid, owner, max_bytes)?;
        if identity(&file)? != expected {
            return Err(slot_error(
                refused(
                    "fs/broker-leaf-identity-changed",
                    "protected slot does not contain the journal's expected inode; it is retained",
                ),
                slot_id,
                "reopen",
                "retained",
            ));
        }
        Ok(Some(MovedLeaf {
            protected: self,
            slot_id: slot_id.to_string(),
            slot,
            file,
            identity: expected,
            removed: false,
            owner,
            max_bytes,
        }))
    }
}

impl<'a> PreparedLeaf<'a> {
    pub fn identity(&self) -> HandleIdentity {
        self.identity
    }
    pub fn slot_id(&self) -> &str {
        &self.slot_id
    }

    /// Move exactly one leaf with no replacement/fallback. Every error
    /// leaves its possible protected occupant intact. No Drop rolls back.
    pub fn move_into_slot(self) -> Result<MovedLeaf<'a>, CheckpointError> {
        self.move_into_slot_observed(&|_| {})
    }

    /// Observe actual namespace and directory-barrier boundaries for a
    /// separately reviewed fixture controller. The filesystem layer reads
    /// no environment and gives the callback no extra authority.
    pub fn move_into_slot_observed(
        self,
        boundary: &dyn Fn(&str),
    ) -> Result<MovedLeaf<'a>, CheckpointError> {
        let _profile = crate::profile::span(crate::profile::Metric::NamespaceMove);
        let (fresh_parent, fresh_name) =
            self.protected
                .source_parent_as(self.source, &self.source_rel, self.owner)?;
        if fresh_parent
            .identity()
            .map_err(|error| io_err(error, "witness fresh source parent", &self.source_rel))?
            != self
                .source_parent
                .identity()
                .map_err(|error| io_err(error, "witness held source parent", &self.source_rel))?
        {
            return Err(slot_error(
                refused(
                    "fs/broker-source-parent-changed",
                    "source parent changed since preparation",
                ),
                &self.slot_id,
                "before-move",
                "none",
            ));
        }
        let fresh = fresh_parent
            .open_file(OsStr::new(&fresh_name))
            .map_err(|error| io_err(error, "reopen source leaf no-follow", &self.source_rel))?;
        owned_regular_as(
            &fresh,
            self.protected.registration,
            self.protected.broker_uid,
            self.owner,
            self.max_bytes,
        )?;
        if !same_file(&fresh, &self.file)
            .map_err(|error| io_err(error, "compare live source identity", &self.source_rel))?
        {
            return Err(slot_error(
                refused(
                    "fs/broker-leaf-identity-changed",
                    "source leaf changed since preparation",
                ),
                &self.slot_id,
                "before-move",
                "none",
            ));
        }
        let current_slot = self.protected.slot(&self.slot_id)?;
        if current_slot
            .identity()
            .map_err(|error| io_err(error, "witness protected slot", &self.slot_id))?
            != self
                .slot
                .identity()
                .map_err(|error| io_err(error, "witness prepared slot", &self.slot_id))?
        {
            return Err(slot_error(
                refused(
                    "fs/broker-slot-identity-changed",
                    "prepared slot changed before movement",
                ),
                &self.slot_id,
                "before-move",
                "none",
            ));
        }
        #[cfg(test)]
        test_hook(&BEFORE_MOVE);
        self.source_parent
            .rename_noreplace(OsStr::new(&self.source_name), &self.slot, OsStr::new(OLD))
            .map_err(|error| {
                slot_error(
                    io_err(error, "move leaf to protected slot", &self.source_rel),
                    &self.slot_id,
                    "rename",
                    "unconfirmed",
                )
            })?;
        boundary("fs:leaf-renamed");
        // Even a type/identity substitution is retained intact. Never
        // descend into a moved directory or remove a mismatched occupant.
        let checked = (|| {
            let moved = self
                .slot
                .open_file(OsStr::new(OLD))
                .map_err(|error| io_err(error, "open moved leaf no-follow", &self.slot_id))?;
            owned_regular_as(
                &moved,
                self.protected.registration,
                self.protected.broker_uid,
                self.owner,
                self.max_bytes,
            )?;
            if !same_file(&moved, &self.file)
                .map_err(|error| io_err(error, "bind moved inode", &self.slot_id))?
            {
                return Err(refused(
                    "fs/broker-leaf-identity-changed",
                    "moved entry differs from the held pre-move inode",
                ));
            }
            boundary("fs:leaf-bound");
            sync_both(
                &self.source_parent,
                &self.slot,
                boundary,
                "fs:source-synced",
                "fs:slot-synced",
            )?;
            Ok(moved)
        })()
        .map_err(|error| slot_error(error, &self.slot_id, "after-move", "retained"))?;
        Ok(MovedLeaf {
            protected: self.protected,
            slot_id: self.slot_id,
            slot: self.slot,
            file: checked,
            identity: self.identity,
            removed: false,
            owner: self.owner,
            max_bytes: self.max_bytes,
        })
    }
}

impl MovedLeaf<'_> {
    pub fn identity(&self) -> HandleIdentity {
        self.identity
    }
    pub fn slot_id(&self) -> &str {
        &self.slot_id
    }
    pub fn is_removed(&self) -> bool {
        self.removed
    }

    fn revalidate(&self) -> Result<(), CheckpointError> {
        if self.removed {
            return Err(refused(
                "fs/broker-leaf-terminal",
                "the protected leaf already left its slot",
            ));
        }
        let fresh_slot = self.protected.slot(&self.slot_id)?;
        if fresh_slot
            .identity()
            .map_err(|error| io_err(error, "witness current slot", &self.slot_id))?
            != self
                .slot
                .identity()
                .map_err(|error| io_err(error, "witness held slot", &self.slot_id))?
        {
            return Err(refused(
                "fs/broker-slot-identity-changed",
                "protected slot changed",
            ));
        }
        let fresh = fresh_slot
            .open_file(OsStr::new(OLD))
            .map_err(|error| io_err(error, "revalidate protected leaf no-follow", &self.slot_id))?;
        owned_regular_as(
            &fresh,
            self.protected.registration,
            self.protected.broker_uid,
            self.owner,
            self.max_bytes,
        )?;
        if !same_file(&fresh, &self.file)
            .map_err(|error| io_err(error, "revalidate protected identity", &self.slot_id))?
        {
            return Err(refused(
                "fs/broker-leaf-identity-changed",
                "protected name no longer denotes the held moved inode",
            ));
        }
        Ok(())
    }

    /// Require the rescued POSIX mode from held metadata before hashing,
    /// then compare full content and immediately perform the local unlink.
    /// No observer, journal append, caller callback or IPC occurs
    /// between the successful comparison and unlink in non-test builds.
    pub fn compare_and_unlink(
        &mut self,
        expected_len: u64,
        expected_sha256: &str,
        expected_mode: u32,
        max_bytes: u64,
    ) -> Result<(), CheckpointError> {
        self.compare_and_unlink_observed(
            expected_len,
            expected_sha256,
            expected_mode,
            max_bytes,
            &|_| {},
        )
    }

    /// The observer runs only AFTER unlink and AFTER its directory sync.
    /// It can never insert a wait between final comparison and unlink.
    pub fn compare_and_unlink_observed(
        &mut self,
        expected_len: u64,
        expected_sha256: &str,
        expected_mode: u32,
        max_bytes: u64,
        boundary: &dyn Fn(&str),
    ) -> Result<(), CheckpointError> {
        let _profile = crate::profile::span(crate::profile::Metric::NamespaceUnlink);
        self.revalidate()?;
        let max_bytes = max_bytes.min(self.max_bytes);
        if expected_mode & !crate::MODE_MASK != 0 {
            return Err(refused(
                "fs/broker-mode-invalid",
                "expected POSIX mode exceeds the supported permission-bit mask",
            ));
        }
        if expected_sha256.len() != 64
            || !expected_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(refused(
                "fs/broker-content-invalid",
                "expected SHA-256 must be exactly 64 hexadecimal digits",
            ));
        }
        let metadata = self
            .file
            .metadata()
            .map_err(|error| io_err(error, "measure moved leaf", &self.slot_id))?;
        if metadata.mode() & crate::MODE_MASK != expected_mode {
            return Err(refused(
                "fs/broker-mode-changed",
                "moved leaf POSIX mode differs from its exact rescue",
            ));
        }
        let length = metadata.len();
        if length > max_bytes || expected_len > max_bytes {
            return Err(crate::error::budget_exceeded(
                &self.slot_id,
                "broker-leaf",
                length.max(expected_len),
                max_bytes,
            ));
        }
        if length != expected_len {
            return Err(refused(
                "fs/broker-content-changed",
                "moved leaf length differs from its rescue",
            ));
        }
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|error| io_err(error, "rewind moved leaf", &self.slot_id))?;
        let mut hasher = Sha256::new();
        let mut bytes = [0_u8; 64 * 1024];
        let mut total = 0_u64;
        let mut reader = (&mut self.file).take(max_bytes.saturating_add(1));
        loop {
            let amount = reader
                .read(&mut bytes)
                .map_err(|error| io_err(error, "read moved leaf", &self.slot_id))?;
            if amount == 0 {
                break;
            }
            total = total.saturating_add(amount as u64);
            if total > max_bytes {
                return Err(crate::error::budget_exceeded(
                    &self.slot_id,
                    "broker-leaf",
                    total,
                    max_bytes,
                ));
            }
            hasher.update(&bytes[..amount]);
        }
        let digest = format!("{:x}", hasher.finalize());
        if total != expected_len || !digest.eq_ignore_ascii_case(expected_sha256) {
            return Err(refused(
                "fs/broker-content-changed",
                "moved leaf bytes differ from their exact rescue",
            ));
        }
        #[cfg(test)]
        test_hook(&BEFORE_UNLINK);
        self.slot.remove_file(OsStr::new(OLD)).map_err(|error| {
            slot_error(
                io_err(error, "unlink protected leaf", &self.slot_id),
                &self.slot_id,
                "unlink",
                "unconfirmed",
            )
        })?;
        self.removed = true;
        boundary("fs:leaf-unlinked");
        sync_directory(&self.slot, "sync removed protected leaf").map_err(|error| {
            slot_error(
                error,
                &self.slot_id,
                "after-unlink",
                "removed-durability-unconfirmed",
            )
        })?;
        boundary("fs:unlink-dir-synced");
        Ok(())
    }

    /// Return to a freshly authorized U-owned destination. No old source
    /// pathname is stored or replayed, and an occupied name is preserved.
    pub fn return_to(
        &mut self,
        destination: &StdRootedDir,
        rel: &str,
    ) -> Result<(), CheckpointError> {
        self.return_to_observed(destination, rel, &|_| {})
    }

    /// Observe return's actual no-replace rename and both successful
    /// directory barriers. No callback authorizes source-path replay.
    pub fn return_to_observed(
        &mut self,
        destination: &StdRootedDir,
        rel: &str,
        boundary: &dyn Fn(&str),
    ) -> Result<(), CheckpointError> {
        self.revalidate()?;
        let (parent, name) = self
            .protected
            .source_parent_as(destination, rel, self.owner)?;
        self.slot
            .rename_noreplace(OsStr::new(OLD), &parent, OsStr::new(&name))
            .map_err(|error| {
                slot_error(
                    io_err(error, "return protected leaf no-replace", rel),
                    &self.slot_id,
                    "return",
                    "unconfirmed",
                )
            })?;
        self.removed = true;
        boundary("fs:leaf-returned");
        sync_both(
            &parent,
            &self.slot,
            boundary,
            "fs:return-destination-synced",
            "fs:return-slot-synced",
        )
        .map_err(|error| {
            slot_error(
                error,
                &self.slot_id,
                "after-return",
                "returned-durability-unconfirmed",
            )
        })
    }
}

#[cfg(test)]
thread_local! {
    static BEFORE_MOVE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static BEFORE_UNLINK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_hook(hook: &'static std::thread::LocalKey<std::cell::RefCell<Option<Box<dyn FnOnce()>>>>) {
    hook.with(|hook| {
        if let Some(callback) = hook.borrow_mut().take() {
            callback();
        }
    });
}

#[cfg(test)]
mod tests;

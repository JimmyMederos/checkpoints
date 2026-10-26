//! Explicit linked-worktree effects. Native eligibility and durable rescue
//! pins belong to the joined coordinator, not to these filesystem tokens.
//! Directory displacement is NOT leaf isolation: retained child dirfds can
//! still introduce entries. The only directory disposal is kernel rmdir.

use super::*;
use std::os::unix::fs::PermissionsExt;

/// Create a fresh private recovery child through a held, B-owned parent.
/// Same-UID callers are trusted; this is not isolation from another B process.
/// Existing names are refused and no failed creation is automatically removed.
pub fn create_linked_archive_output(
    parent: &StdRootedDir,
    parent_path: &Path,
    name: &str,
) -> Result<StdRootedDir, CheckpointError> {
    let parts = validate_rel_path(name)?;
    if parts.len() != 1 || parts[0] != name {
        return Err(refused(
            "fs/path-invalid",
            "archive output name must be one normal component",
        ));
    }
    if !parent_path.is_absolute()
        || !parent_path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return Err(refused(
            "fs/path-invalid",
            "archive output parent label must be absolute and normalized",
        ));
    }
    parent.revalidate_binding()?;
    parent.assert_path_binding(parent_path)?;
    parent.check_not_forbidden(&parent.root, "<archive-parent>")?;
    let metadata = parent
        .root
        .broker_file()
        .metadata()
        .map_err(|error| io_err(error, "inspect archive output parent", "<archive-parent>"))?;
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
        return Err(refused(
            "fs/broker-protected-permissions",
            "archive output parent must be B-owned without foreign write rights",
        ));
    }
    no_acl(parent.root.broker_file())?;
    // 0700 at the creation syscall: an ambient permissive umask must not
    // create a foreign-writable interval before we acquire the child handle.
    rustix::fs::mkdirat(
        parent.root.broker_file(),
        OsStr::new(name),
        rustix::fs::Mode::from_raw_mode(0o700),
    )
    .map_err(|error| io_err(error.into(), "create exclusive archive output", name))?;
    let mut child = parent.open_child_root_no_xdev(name)?;
    child.acquired_from = Some(parent_path.join(name));
    child
        .root
        .broker_file()
        .set_permissions(std::fs::Permissions::from_mode(0o700))
        .map_err(|error| io_err(error, "set fresh archive output mode", name))?;
    child.revalidate_binding()?;
    sync_directory(&child.root, "sync fresh archive output")?;
    sync_directory(&parent.root, "sync archive output parent")?;
    Ok(child)
}

/// Restore an explicitly archived root mode through its held directory handle.
/// The consumer must remove privileged bits according to its recovery policy.
/// No pathname is reopened for the effect; a changed root binding refuses.
pub fn set_linked_archive_root_mode(root: &StdRootedDir, mode: u32) -> Result<(), CheckpointError> {
    valid_directory_mode(mode)?;
    root.revalidate_binding()?;
    root.root
        .broker_file()
        .set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(|error| io_err(error, "restore held archive root mode", "<archive-root>"))?;
    sync_directory(&root.root, "sync restored archive root mode")
}

fn valid_directory_mode(mode: u32) -> Result<(), CheckpointError> {
    if mode & !0o7777 != 0 {
        return Err(refused(
            "fs/broker-mode-invalid",
            "directory mode contains unsupported bits",
        ));
    }
    Ok(())
}

fn directory_mode(dir: &StdDir) -> Result<u32, CheckpointError> {
    dir.broker_file()
        .metadata()
        .map(|metadata| metadata.mode() & 0o7777)
        .map_err(|error| io_err(error, "witness held directory mode", "<linked-directory>"))
}

fn require_directory_mode(dir: &StdDir, expected: u32) -> Result<(), CheckpointError> {
    valid_directory_mode(expected)?;
    if directory_mode(dir)? != expected {
        return Err(refused(
            "fs/broker-mode-changed",
            "held directory mode differs from its rescue",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkedMetadataLeaf {
    GitFile,
    WorkspaceMarker,
    AdminHead,
    AdminOrigHead,
    AdminIndex,
    AdminCommonDir,
    AdminBacklink,
    AdminHeadLog,
}

impl LinkedMetadataLeaf {
    pub fn relative_path(self) -> &'static str {
        match self {
            Self::GitFile => ".git",
            Self::WorkspaceMarker => ".checkpoint-workspace",
            Self::AdminHead => "HEAD",
            Self::AdminOrigHead => "ORIG_HEAD",
            Self::AdminIndex => "index",
            Self::AdminCommonDir => "commondir",
            Self::AdminBacklink => "gitdir",
            Self::AdminHeadLog => "logs/HEAD",
        }
    }

    fn owner(self) -> SourceOwner {
        match self {
            Self::GitFile | Self::WorkspaceMarker => SourceOwner::Project,
            _ => SourceOwner::Broker,
        }
    }

    fn max_bytes(self) -> u64 {
        match self {
            Self::AdminIndex | Self::AdminHeadLog => 16 * 1024 * 1024,
            Self::WorkspaceMarker => 16 * 1024,
            _ => 4096,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyDirectoryScope {
    Project,
    AdminLogs,
    AdminRefs,
}

impl EmptyDirectoryScope {
    fn owner(self) -> SourceOwner {
        if self == Self::Project {
            SourceOwner::Project
        } else {
            SourceOwner::Broker
        }
    }

    fn validate(self, rel: &str) -> Result<(), CheckpointError> {
        let parts = validate_rel_path(rel)?;
        let admitted = match self {
            Self::Project => !parts.iter().any(|part| {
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
            }),
            Self::AdminLogs => rel == "logs",
            Self::AdminRefs => rel == "refs",
        };
        if !admitted {
            return Err(refused(
                "fs/broker-directory-scope",
                "directory is outside its explicit removal scope",
            ));
        }
        Ok(())
    }
}

pub struct PreparedDirectory<'a> {
    protected: &'a ProtectedRoot,
    source: &'a StdRootedDir,
    source_rel: String,
    source_name: String,
    source_parent: StdDir,
    directory: StdDir,
    slot_id: String,
    slot: StdDir,
    scope: EmptyDirectoryScope,
    identity: HandleIdentity,
}

pub struct MovedDirectory<'a> {
    protected: &'a ProtectedRoot,
    slot_id: String,
    slot: StdDir,
    directory: StdDir,
    scope: EmptyDirectoryScope,
    removed: bool,
    identity: HandleIdentity,
}

fn dir_identity(dir: &StdDir) -> Result<HandleIdentity, CheckpointError> {
    dir.identity()
        .map_err(|error| io_err(error, "witness directory identity", "<linked-directory>"))
}

fn require_empty(dir: &StdDir) -> Result<(), CheckpointError> {
    match dir.entries_limited(1) {
        Ok(entries) if entries.is_empty() => Ok(()),
        Ok(_) => Err(refused(
            "fs/broker-directory-not-empty",
            "directory contains entries; it is retained intact",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::QuotaExceeded => Err(refused(
            "fs/broker-directory-not-empty",
            "directory contains entries; it is retained intact",
        )),
        Err(error) => Err(io_err(
            error,
            "inspect empty directory",
            "<linked-directory>",
        )),
    }
}

fn rmdir(dir: &StdDir, name: &str) -> Result<(), CheckpointError> {
    dir.remove_dir(OsStr::new(name)).map_err(|error| {
        if matches!(error.raw_os_error(), Some(39) | Some(17)) {
            refused(
                "fs/broker-directory-not-empty",
                "directory acquired entries; it is retained intact",
            )
        } else {
            io_err(error, "remove only empty directory", name)
        }
    })
}

impl ProtectedRoot {
    /// Exact metadata roles only. The ordinary regular-file API continues
    /// to refuse .git and markers. The caller pins the actual metadata bytes
    /// and binds this role/source identity into its immutable joined plan.
    pub fn prepare_linked_metadata<'a>(
        &'a self,
        source: &'a StdRootedDir,
        role: LinkedMetadataLeaf,
        slot_id: &str,
    ) -> Result<PreparedLeaf<'a>, CheckpointError> {
        self.prepare_leaf_as(
            source,
            role.relative_path(),
            slot_id,
            role.owner(),
            role.max_bytes(),
        )
    }

    pub fn reopen_linked_metadata_slot<'a>(
        &'a self,
        slot_id: &str,
        expected: HandleIdentity,
        role: LinkedMetadataLeaf,
    ) -> Result<Option<MovedLeaf<'a>>, CheckpointError> {
        self.reopen_leaf_as(slot_id, expected, role.owner(), role.max_bytes())
    }

    pub fn prepare_empty_directory<'a>(
        &'a self,
        source: &'a StdRootedDir,
        rel: &str,
        scope: EmptyDirectoryScope,
        slot_id: &str,
    ) -> Result<PreparedDirectory<'a>, CheckpointError> {
        scope.validate(rel)?;
        if source.identity() != self.registration.source_identity {
            return Err(refused(
                "fs/broker-source-unregistered",
                "directory source is not the enrolled root",
            ));
        }
        let (source_parent, source_name) = self.source_parent_as(source, rel, scope.owner())?;
        let directory = source_parent
            .open_subdir_no_xdev(OsStr::new(&source_name))
            .map_err(|error| super::super::no_xdev_err(error, rel))?;
        source.check_not_forbidden(&directory, rel)?;
        self.source_directory(&directory, scope.owner())?;
        require_empty(&directory)?;
        let slot = self.reserve_slot(slot_id)?;
        let identity = dir_identity(&directory)?;
        Ok(PreparedDirectory {
            protected: self,
            source,
            source_rel: rel.to_string(),
            source_name,
            source_parent,
            directory,
            slot_id: slot_id.to_string(),
            slot,
            scope,
            identity,
        })
    }

    /// Observe the exact typed metadata parent's effective mutation access.
    /// No slot is reserved and no move authority is returned.
    pub fn preflight_metadata_parent_access(
        &self,
        source: &StdRootedDir,
        role: LinkedMetadataLeaf,
        expected_parent: HandleIdentity,
    ) -> Result<(), CheckpointError> {
        self.preflight_parent_access_as(source, role.relative_path(), expected_parent, role.owner())
    }

    /// Observe the scoped directory's parent before any source effects.
    pub fn preflight_directory_parent_access(
        &self,
        source: &StdRootedDir,
        rel: &str,
        scope: EmptyDirectoryScope,
        expected_parent: HandleIdentity,
    ) -> Result<(), CheckpointError> {
        scope.validate(rel)?;
        self.preflight_parent_access_as(source, rel, expected_parent, scope.owner())
    }

    /// Missing is uncertainty, never a reconstructed removal receipt.
    pub fn reopen_empty_directory<'a>(
        &'a self,
        slot_id: &str,
        expected: HandleIdentity,
        scope: EmptyDirectoryScope,
    ) -> Result<Option<MovedDirectory<'a>>, CheckpointError> {
        let slot = match self.slot(slot_id) {
            Err(error) if error.code == "ENOENT" => return Ok(None),
            result => result?,
        };
        let directory = match slot.open_subdir_no_xdev(OsStr::new(OLD)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            result => result.map_err(|error| super::super::no_xdev_err(error, slot_id))?,
        };
        self.source_directory(&directory, scope.owner())?;
        if dir_identity(&directory)? != expected {
            return Err(refused(
                "fs/broker-directory-identity-changed",
                "slot directory differs from the durable expected identity; it is retained",
            ));
        }
        Ok(Some(MovedDirectory {
            protected: self,
            slot_id: slot_id.to_string(),
            slot,
            directory,
            scope,
            removed: false,
            identity: expected,
        }))
    }
}

impl<'a> PreparedDirectory<'a> {
    pub fn identity(&self) -> HandleIdentity {
        self.identity
    }
    pub fn slot_id(&self) -> &str {
        &self.slot_id
    }
    pub fn move_into_slot(self) -> Result<MovedDirectory<'a>, CheckpointError> {
        self.move_into_slot_observed(&|_| {})
    }

    pub fn move_into_slot_observed(
        self,
        boundary: &dyn Fn(&str),
    ) -> Result<MovedDirectory<'a>, CheckpointError> {
        let _profile = crate::profile::span(crate::profile::Metric::NamespaceMove);
        let (fresh_parent, fresh_name) =
            self.protected
                .source_parent_as(self.source, &self.source_rel, self.scope.owner())?;
        if dir_identity(&fresh_parent)? != dir_identity(&self.source_parent)? {
            return Err(refused(
                "fs/broker-source-parent-changed",
                "directory parent changed before movement",
            ));
        }
        let fresh = fresh_parent
            .open_subdir_no_xdev(OsStr::new(&fresh_name))
            .map_err(|error| super::super::no_xdev_err(error, &self.source_rel))?;
        self.protected
            .source_directory(&fresh, self.scope.owner())?;
        if dir_identity(&fresh)? != dir_identity(&self.directory)? {
            return Err(refused(
                "fs/broker-directory-identity-changed",
                "source directory changed before movement",
            ));
        }
        if dir_identity(&self.protected.slot(&self.slot_id)?)? != dir_identity(&self.slot)? {
            return Err(refused(
                "fs/broker-slot-identity-changed",
                "prepared directory slot changed",
            ));
        }
        #[cfg(test)]
        test_hook(&BEFORE_MOVE);
        self.source_parent
            .rename_noreplace(OsStr::new(&self.source_name), &self.slot, OsStr::new(OLD))
            .map_err(|error| {
                slot_error(
                    io_err(error, "move directory to private slot", &self.source_rel),
                    &self.slot_id,
                    "directory-rename",
                    "unconfirmed",
                )
            })?;
        boundary("fs:directory-renamed");
        let checked = (|| {
            let moved = self
                .slot
                .open_subdir_no_xdev(OsStr::new(OLD))
                .map_err(|error| super::super::no_xdev_err(error, &self.slot_id))?;
            self.protected
                .source_directory(&moved, self.scope.owner())?;
            if dir_identity(&moved)? != dir_identity(&self.directory)? {
                return Err(refused(
                    "fs/broker-directory-identity-changed",
                    "moved directory differs from the live pre-move handle",
                ));
            }
            boundary("fs:directory-bound");
            sync_both(
                &self.source_parent,
                &self.slot,
                boundary,
                "fs:directory-source-synced",
                "fs:directory-slot-synced",
            )?;
            Ok(moved)
        })()
        .map_err(|error| slot_error(error, &self.slot_id, "after-directory-move", "retained"))?;
        Ok(MovedDirectory {
            protected: self.protected,
            slot_id: self.slot_id,
            slot: self.slot,
            directory: checked,
            scope: self.scope,
            removed: false,
            identity: self.identity,
        })
    }
}

impl MovedDirectory<'_> {
    pub fn identity(&self) -> HandleIdentity {
        self.identity
    }
    pub fn mode(&self) -> Result<u32, CheckpointError> {
        self.revalidate()?;
        directory_mode(&self.directory)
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
                "fs/broker-directory-terminal",
                "directory already left its private slot",
            ));
        }
        let slot = self.protected.slot(&self.slot_id)?;
        if dir_identity(&slot)? != dir_identity(&self.slot)? {
            return Err(refused(
                "fs/broker-slot-identity-changed",
                "directory slot changed",
            ));
        }
        let fresh = slot
            .open_subdir_no_xdev(OsStr::new(OLD))
            .map_err(|error| super::super::no_xdev_err(error, &self.slot_id))?;
        self.protected
            .source_directory(&fresh, self.scope.owner())?;
        if dir_identity(&fresh)? != dir_identity(&self.directory)? {
            return Err(refused(
                "fs/broker-directory-identity-changed",
                "protected name no longer denotes the held directory",
            ));
        }
        Ok(())
    }

    pub fn remove_if_empty(&mut self) -> Result<(), CheckpointError> {
        self.remove_if_empty_observed(&|_| {})
    }
    pub fn remove_if_empty_observed(
        &mut self,
        boundary: &dyn Fn(&str),
    ) -> Result<(), CheckpointError> {
        self.remove_if_empty_inner(None, boundary)
    }
    pub fn remove_if_empty_matching_mode(
        &mut self,
        expected_mode: u32,
    ) -> Result<(), CheckpointError> {
        self.remove_if_empty_matching_mode_observed(expected_mode, &|_| {})
    }
    pub fn remove_if_empty_matching_mode_observed(
        &mut self,
        expected_mode: u32,
        boundary: &dyn Fn(&str),
    ) -> Result<(), CheckpointError> {
        valid_directory_mode(expected_mode)?;
        self.remove_if_empty_inner(Some(expected_mode), boundary)
    }
    fn remove_if_empty_inner(
        &mut self,
        expected_mode: Option<u32>,
        boundary: &dyn Fn(&str),
    ) -> Result<(), CheckpointError> {
        let _profile = crate::profile::span(crate::profile::Metric::NamespaceRmdir);
        self.revalidate()?;
        // No traversal or recursive cleanup. Kernel emptiness is decisive
        // even when an old U dirfd introduces a new entry after our check.
        if let Some(mode) = expected_mode {
            require_directory_mode(&self.directory, mode)?;
        }
        // No observer or external operation between this observation and rmdir.
        rmdir(&self.slot, OLD)?;
        self.removed = true;
        boundary("fs:directory-removed");
        sync_directory(&self.slot, "sync empty directory removal").map_err(|error| {
            slot_error(
                error,
                &self.slot_id,
                "after-directory-remove",
                "removed-durability-unconfirmed",
            )
        })?;
        boundary("fs:directory-remove-dir-synced");
        Ok(())
    }

    pub fn return_to(
        &mut self,
        destination: &StdRootedDir,
        rel: &str,
    ) -> Result<(), CheckpointError> {
        self.return_to_observed(destination, rel, &|_| {})
    }
    pub fn return_to_observed(
        &mut self,
        destination: &StdRootedDir,
        rel: &str,
        boundary: &dyn Fn(&str),
    ) -> Result<(), CheckpointError> {
        self.revalidate()?;
        let (parent, name) =
            self.protected
                .source_parent_as(destination, rel, self.scope.owner())?;
        self.slot
            .rename_noreplace(OsStr::new(OLD), &parent, OsStr::new(&name))
            .map_err(|error| {
                slot_error(
                    io_err(error, "return retained directory no-replace", rel),
                    &self.slot_id,
                    "directory-return",
                    "unconfirmed",
                )
            })?;
        self.removed = true;
        boundary("fs:directory-returned");
        sync_both(
            &parent,
            &self.slot,
            boundary,
            "fs:directory-return-destination-synced",
            "fs:directory-return-slot-synced",
        )
        .map_err(|error| {
            slot_error(
                error,
                &self.slot_id,
                "after-directory-return",
                "returned-durability-unconfirmed",
            )
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedRootOwner {
    Project,
    LinkedAdmin,
}

#[derive(Debug, Clone)]
pub struct ManagedRootRegistration {
    pub project_uid: u32,
    pub trusted_admin_uid: u32,
    pub mount_id: u64,
    pub parent_identity: HandleIdentity,
    pub child_name: String,
    pub child_identity: HandleIdentity,
    pub owner: ManagedRootOwner,
}

/// Only B can change the enrolled final child name. The child itself can
/// remain U-owned/editable. Missing after restart is an error, not success.
pub struct ManagedRootBoundary {
    parent: StdRootedDir,
    child: StdDir,
    registration: ManagedRootRegistration,
    broker_uid: u32,
    removed: bool,
}

impl ManagedRootBoundary {
    pub fn open(
        parent: &Path,
        registration: ManagedRootRegistration,
    ) -> Result<Self, CheckpointError> {
        let broker_uid = rustix::process::geteuid().as_raw();
        if broker_uid == 0
            || [0, broker_uid, registration.trusted_admin_uid].contains(&registration.project_uid)
        {
            return Err(refused(
                "fs/broker-principals",
                "managed roots require separate unprivileged B and U principals",
            ));
        }
        Self::acquire(parent, registration, broker_uid)
    }

    fn acquire(
        path: &Path,
        registration: ManagedRootRegistration,
        broker_uid: u32,
    ) -> Result<Self, CheckpointError> {
        if validate_rel_path(&registration.child_name)?.len() != 1 {
            return Err(refused(
                "fs/path-invalid",
                "managed root child name must be one component",
            ));
        }
        let parent = StdRootedDir::open(path)?;
        let checked = Self::check_parent(path, &registration, broker_uid)?;
        if dir_identity(&checked)? != parent.identity() {
            return Err(refused(
                "fs/root-identity-changed",
                "managed parent changed while opening",
            ));
        }
        let child = parent
            .root
            .open_subdir_no_xdev(OsStr::new(&registration.child_name))
            .map_err(|error| super::super::no_xdev_err(error, &registration.child_name))?;
        Self::check_child(&child, &registration, broker_uid)?;
        Ok(Self {
            parent,
            child,
            registration,
            broker_uid,
            removed: false,
        })
    }

    fn source_registration(registration: &ManagedRootRegistration) -> Registration {
        Registration {
            project_uid: registration.project_uid,
            trusted_admin_uid: registration.trusted_admin_uid,
            mount_id: registration.mount_id,
            protected_identity: registration.parent_identity,
            source_identity: registration.child_identity,
        }
    }

    fn check_parent(
        path: &Path,
        registration: &ManagedRootRegistration,
        broker_uid: u32,
    ) -> Result<StdDir, CheckpointError> {
        let dir = open_controlled_chain(
            path,
            Self::source_registration(registration),
            broker_uid,
            false,
        )?;
        if dir
            .broker_file()
            .metadata()
            .map_err(|error| io_err(error, "inspect managed root parent", "<managed-root>"))?
            .uid()
            != broker_uid
        {
            return Err(refused(
                "fs/broker-source-owner",
                "the stable managed root parent must be B-owned",
            ));
        }
        Ok(dir)
    }

    fn check_child(
        child: &StdDir,
        registration: &ManagedRootRegistration,
        broker_uid: u32,
    ) -> Result<(), CheckpointError> {
        if dir_identity(child)? != registration.child_identity {
            return Err(refused(
                "fs/broker-directory-identity-changed",
                "managed child differs from enrollment",
            ));
        }
        let r = Self::source_registration(registration);
        match registration.owner {
            ManagedRootOwner::Project => owned_source_parent(child, r)?,
            ManagedRootOwner::LinkedAdmin => {
                protected_directory(child, r, broker_uid, false)?;
                if child
                    .broker_file()
                    .metadata()
                    .map_err(|error| io_err(error, "inspect managed admin root", "<managed-root>"))?
                    .uid()
                    != broker_uid
                {
                    return Err(refused(
                        "fs/broker-source-owner",
                        "linked administrative root must be B-owned",
                    ));
                }
            }
        }
        require_mount(child.broker_file(), registration.mount_id)
    }

    /// Read-only access observation for this managed child's held parent.
    /// Existing enrollment/identity/mount checks remain required at removal.
    pub fn preflight_parent_access(&self) -> Result<(), CheckpointError> {
        self.revalidate_child()?;
        super::permissions::parent_mutation_access(
            &self.parent.root,
            self.registration.parent_identity,
            &self.registration.child_name,
        )
    }

    pub fn identity(&self) -> HandleIdentity {
        self.registration.child_identity
    }
    pub fn mode(&self) -> Result<u32, CheckpointError> {
        self.revalidate_child()?;
        directory_mode(&self.child)
    }
    pub fn child_name(&self) -> &str {
        &self.registration.child_name
    }
    pub fn is_removed(&self) -> bool {
        self.removed
    }
    pub fn remove_if_empty(&mut self) -> Result<(), CheckpointError> {
        self.remove_if_empty_observed(&|_| {})
    }
    pub fn remove_if_empty_observed(
        &mut self,
        boundary: &dyn Fn(&str),
    ) -> Result<(), CheckpointError> {
        self.remove_if_empty_inner(None, boundary)
    }
    pub fn remove_if_empty_matching_mode(
        &mut self,
        expected_mode: u32,
    ) -> Result<(), CheckpointError> {
        self.remove_if_empty_matching_mode_observed(expected_mode, &|_| {})
    }
    pub fn remove_if_empty_matching_mode_observed(
        &mut self,
        expected_mode: u32,
        boundary: &dyn Fn(&str),
    ) -> Result<(), CheckpointError> {
        valid_directory_mode(expected_mode)?;
        self.remove_if_empty_inner(Some(expected_mode), boundary)
    }
    fn revalidate_child(&self) -> Result<(), CheckpointError> {
        if self.removed {
            return Err(refused(
                "fs/broker-directory-terminal",
                "managed root was already removed through this live token",
            ));
        }
        self.parent.revalidate_binding()?;
        let path = self.parent.acquired_from.as_deref().ok_or_else(|| {
            refused(
                "fs/broker-root-unbound",
                "managed parent has no independent binding",
            )
        })?;
        Self::check_parent(path, &self.registration, self.broker_uid)?;
        let fresh = self
            .parent
            .root
            .open_subdir_no_xdev(OsStr::new(&self.registration.child_name))
            .map_err(|error| super::super::no_xdev_err(error, &self.registration.child_name))?;
        Self::check_child(&fresh, &self.registration, self.broker_uid)?;
        if dir_identity(&fresh)? != dir_identity(&self.child)? {
            return Err(refused(
                "fs/broker-directory-identity-changed",
                "managed root differs from live held directory",
            ));
        }
        Ok(())
    }
    fn remove_if_empty_inner(
        &mut self,
        expected_mode: Option<u32>,
        boundary: &dyn Fn(&str),
    ) -> Result<(), CheckpointError> {
        let _profile = crate::profile::span(crate::profile::Metric::NamespaceRmdir);
        self.revalidate_child()?;
        if let Some(mode) = expected_mode {
            require_directory_mode(&self.child, mode)?;
        }
        // No observer or external operation between this observation and rmdir.
        rmdir(&self.parent.root, &self.registration.child_name)?;
        self.removed = true;
        boundary("fs:managed-root-removed");
        sync_directory(&self.parent.root, "sync managed root removal").map_err(|mut error| {
            error
                .detail
                .set("stage", JsonValue::from("after-managed-root-removal"));
            error
                .detail
                .set("effect", JsonValue::from("removed-durability-unconfirmed"));
            error.detail.set(
                "child_name",
                JsonValue::from(self.registration.child_name.clone()),
            );
            error
        })?;
        boundary("fs:managed-root-parent-synced");
        Ok(())
    }
}

#[cfg(test)]
mod tests;

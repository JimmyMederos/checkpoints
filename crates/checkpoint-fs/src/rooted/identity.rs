use std::ffi::OsStr;
use std::io;
use std::path::Path;

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::backend::{DirEntryInfo, DirHandle, HandleIdentity};
use crate::error::io as io_err;
use crate::path::validate_rel_path;

use super::{no_xdev_err, open_subdir_err, RootedDir};

#[cfg(target_os = "macos")]
impl crate::StdRootedDir {
    /// Read the filesystem type from the held directory without reopening it.
    pub fn filesystem_type(&self) -> io::Result<String> {
        self.root.filesystem_type()
    }
}

impl<D: DirHandle> RootedDir<D> {
    /// Read the APFS name policy from the held directory, without creating
    /// probe entries or reopening the directory by path. An unidentified
    /// or non-APFS volume has no APFS policy.
    pub fn apfs_name_policy(&self) -> Option<crate::apfs::ApfsNamePolicy> {
        self.root.apfs_name_policy()
    }

    pub fn open(path: &Path) -> Result<Self, CheckpointError> {
        let root =
            D::open_root(path).map_err(|e| io_err(e, "open root", &path.display().to_string()))?;
        let identity = root
            .identity()
            .map_err(|e| io_err(e, "witness root identity", &path.display().to_string()))?;
        Ok(RootedDir {
            root,
            identity,
            forbidden: Vec::new(),
            // Where any user can mount over a directory (macOS), no rooted
            // authority ever carries an operation across a mount.
            no_cross_mounts: crate::UNPRIVILEGED_MOUNTS,
            acquired_from: Some(path.to_path_buf()),
        })
    }

    /// From now on this authority refuses to carry any operation across a
    /// mount point: every directory it opens is opened with the kernel's
    /// refusal to cross one (see the field's doc). A platform that cannot
    /// refuse fails each operation `fs/mount-guard-unavailable`.
    pub fn refuse_mount_crossing(&mut self) {
        self.no_cross_mounts = true;
    }

    /// The identities of this root's ancestors, nearest first, up to the
    /// filesystem root, found by opening `..` from the held handle each time
    /// (the kernel resolves it from the directory itself, not from any name).
    /// `Ok(None)` where the backend cannot open a parent by handle.
    pub fn ancestor_identities(&self) -> Result<Option<Vec<HandleIdentity>>, CheckpointError> {
        let mut out = Vec::new();
        let walked = self.walk_ancestors(|identity| {
            out.push(identity);
            false
        })?;
        Ok(walked.map(|_| out))
    }

    /// Whether `target` is one of this root's ancestors ([`Self::ancestor_identities`]),
    /// stopping as soon as it is found. `Ok(None)` where the backend cannot
    /// open a parent by handle.
    pub fn has_ancestor(&self, target: HandleIdentity) -> Result<Option<bool>, CheckpointError> {
        self.walk_ancestors(|identity| identity == target)
    }

    /// Visit each ancestor's identity, nearest first, until `stop` answers
    /// true (`Some(true)`) or the filesystem root is passed (`Some(false)`).
    ///
    /// The walk ends only at the directory `/` names for this process (the
    /// filesystem root, or a chroot's), recognised by its identity AND the
    /// mount it is reached through ([`DirHandle::mount_tag`]): a bind mount
    /// of `/`, or of any directory onto its own child, repeats an identity
    /// in another mount, and `..` of its root answers a directory with the
    /// same identity. Such a point is stepped over, not taken for the end.
    /// Where the backend gives no mount tag for `/`, the end cannot be told
    /// from such an alias, and the walk refuses. So does an ancestry that
    /// does not reach the root within a generous bound.
    fn walk_ancestors(
        &self,
        mut stop: impl FnMut(HandleIdentity) -> bool,
    ) -> Result<Option<bool>, CheckpointError> {
        let mut current = match self.root.open_parent() {
            Ok(parent) => parent,
            Err(e) if e.kind() == io::ErrorKind::Unsupported => return Ok(None),
            Err(e) => return Err(io_err(e, "open the root's parent", "..")),
        };
        let witness = |dir: &D| -> Result<(HandleIdentity, Option<Vec<u8>>), CheckpointError> {
            let identity = dir
                .identity()
                .map_err(|e| io_err(e, "witness an ancestor's identity", ".."))?;
            let tag = dir
                .mount_tag()
                .map_err(|e| io_err(e, "witness an ancestor's mount", ".."))?;
            Ok((identity, tag))
        };
        let top = D::open_filesystem_root()
            .map_err(|e| io_err(e, "open the filesystem root", "/"))
            .and_then(|root| witness(&root))?;
        if top.1.is_none() {
            // Without a mount witness the real root and a bind mount of it
            // look alike, and the walk could end early: refuse instead.
            return Err(io_err(
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "this system does not say which mount a directory is on (Linux needs \
                     statx STATX_MNT_ID or /proc/self/fdinfo), so the directory's ancestry \
                     cannot be told",
                ),
                "walk the root's ancestry",
                "..",
            ));
        }
        let mut below = self.identity;
        // Far past any real depth; a loop guard, not a limit anyone meets.
        for _ in 0..4096 {
            let here = witness(&current)?;
            if here.0 != below {
                if stop(here.0) {
                    return Ok(Some(true));
                }
                below = here.0;
            }
            if here == top {
                return Ok(Some(false));
            }
            current = current
                .open_parent()
                .map_err(|e| io_err(e, "open an ancestor's parent", ".."))?;
        }
        Err(io_err(
            io::Error::other("the ancestry did not end at the filesystem root"),
            "walk the root's ancestry",
            "..",
        ))
    }

    /// The root's current absolute path as its handle reports it, where the
    /// backend has no parent-by-handle open (Windows). `Ok(None)` elsewhere.
    pub fn held_path(&self) -> Result<Option<std::path::PathBuf>, CheckpointError> {
        self.root
            .held_path()
            .map_err(|e| io_err(e, "read the root's path from its handle", "<root>"))
    }

    /// The identity witnessed at open time (R2).
    pub fn identity(&self) -> HandleIdentity {
        self.identity
    }

    /// The id of the mount that this directory was reached through, as the
    /// mount table has it. `Ok(None)` where the system does not say.
    #[cfg(target_os = "linux")]
    pub fn mount_id(&self) -> Result<Option<u64>, CheckpointError> {
        let tag = self.root.mount_tag();
        let tag = tag.map_err(|e| io_err(e, "witness the root's mount", "<root>"))?;
        Ok(tag.and_then(|tag| Some(u64::from_le_bytes(tag.try_into().ok()?))))
    }

    /// Clone this already-opened authority without resolving its ambient
    /// pathname again. The clone names the same directory inode/handle and
    /// carries the same forbidden identities; only the original pathname-
    /// acquired authority retains responsibility for binding revalidation.
    pub fn try_clone(&self) -> Result<RootedDir<D>, CheckpointError> {
        let root = self.root_handle_clone()?;
        Ok(RootedDir {
            root,
            identity: self.identity,
            forbidden: self.forbidden.clone(),
            acquired_from: self.acquired_from.clone(),
            no_cross_mounts: self.no_cross_mounts,
        })
    }

    /// Refuse unless `path` currently names this already-opened authority.
    /// Constructors that also expose logical paths use this to prevent a
    /// caller from pairing one store's handle with another store's layout.
    pub fn assert_path_binding(&self, path: &Path) -> Result<(), CheckpointError> {
        let fresh = D::open_root(path)
            .map_err(|e| io_err(e, "validate authority path", &path.display().to_string()))?;
        let identity = fresh
            .identity()
            .map_err(|e| io_err(e, "witness authority path", &path.display().to_string()))?;
        if identity != self.identity {
            return Err(checkpoint_format::error::refusal(
                "fs/root-identity-changed",
                format!(
                    "the path {:?} does not name the supplied rooted authority",
                    path.display().to_string()
                ),
                JsonObject::from([("path", JsonValue::from(path.display().to_string()))]),
            ));
        }
        Ok(())
    }

    /// Register a forbidden identity: from now on,
    /// every component walk this authority performs (`durable_write`,
    /// `ensure_dir_all`, `create_symlink`, `chmod`, `metadata`, reads)
    /// re-witnesses each opened directory handle's identity and refuses
    /// typed (`fs/forbidden-identity`) the moment the walk ENTERS a
    /// forbidden inode — before any effect. Enforcement lives in the
    /// effect's own traversal, so a directory RENAMED beneath this root
    /// mid-operation is still caught: the walk enters the inode regardless
    /// of what it is named now. Cost: one identity witness (fstat) per
    /// opened component, only while the set is non-empty.
    pub fn forbid_identity(&mut self, identity: HandleIdentity) {
        self.forbidden.push(identity);
    }

    /// Refuse when `dir`'s witnessed identity is forbidden (see
    /// [`Self::forbid_identity`]). Cheap path: an empty set costs one
    /// branch, no syscall.
    pub(super) fn check_not_forbidden(&self, dir: &D, rel: &str) -> Result<(), CheckpointError> {
        if self.forbidden.is_empty() {
            return Ok(());
        }
        let identity = dir
            .identity()
            .map_err(|e| io_err(e, "witness component identity", rel))?;
        self.check_identity_not_forbidden(identity, rel)
    }

    pub(in crate::rooted) fn check_identity_not_forbidden(
        &self,
        identity: HandleIdentity,
        rel: &str,
    ) -> Result<(), CheckpointError> {
        if self.forbidden.contains(&identity) {
            return Err(checkpoint_format::error::refusal(
                "fs/forbidden-identity",
                format!(
                    "refusing to act through {rel:?}: the walk entered a directory \
                     whose identity is forbidden for this authority"
                ),
                JsonObject::from([("path", JsonValue::from(rel))]),
            ));
        }
        Ok(())
    }

    /// Acquire a DIRECT child directory as a new rooted authority, entirely
    /// handle-relative: the named component is opened through
    /// [`DirHandle::open_subdir`] (no-follow on the name — a symlink swapped
    /// in at the name fails typed, never followed, C3/A3) and the child
    /// handle's identity is witnessed exactly as at [`RootedDir::open`]
    /// (R2). The returned `RootedDir` is bound to the child HANDLE, so it
    /// pins the witnessed inode: renaming or replacing the NAME afterwards
    /// cannot redirect anything the child authority does. This is the
    /// acquisition primitive for witnessed-empty destination authorities
    /// (FS-THREAT-MODEL §4.3) that must not re-resolve a path string between
    /// witness and use. Forbidden identities still apply to the new root
    /// and its descendants. `name` must be a single component. Absence surfaces
    /// as an `ENOENT`-coded error (C8), for callers that distinguish
    /// vanished from hostile.
    pub fn open_child_root(&self, name: &str) -> Result<RootedDir<D>, CheckpointError> {
        self.open_child_root_via(name, D::open_subdir)
    }

    /// [`Self::open_child_root`] asking only for the rights to list, traverse
    /// and read (never to add an entry: [`DirHandle::open_subdir_read`]), for
    /// a caller that only reads, or locks a file that already exists, in the
    /// child. Creating an entry through the result may be refused where the
    /// platform checks rights per handle.
    pub fn open_child_root_read(&self, name: &str) -> Result<RootedDir<D>, CheckpointError> {
        self.open_child_root_via(name, D::open_subdir_read)
    }

    /// Do `self` and `other` hold the SAME directory? Compared by the strong
    /// identity of the two handles ([`DirHandle::file_id`]: device and inode,
    /// the full 128-bit file id on Windows), read now.
    pub fn is_same_directory(&self, other: &RootedDir<D>) -> Result<bool, CheckpointError> {
        let mine = self
            .root
            .file_id()
            .map_err(|e| io_err(e, "witness directory identity", "."))?;
        let theirs = other
            .root
            .file_id()
            .map_err(|e| io_err(e, "witness directory identity", "."))?;
        Ok(mine == theirs)
    }

    fn open_child_root_via(
        &self,
        name: &str,
        open: fn(&D, &OsStr) -> std::io::Result<D>,
    ) -> Result<RootedDir<D>, CheckpointError> {
        let components = validate_rel_path(name)?;
        if components.len() != 1 {
            return Err(checkpoint_format::error::refusal(
                "fs/path-invalid",
                format!("child root name {name:?} must be a single component"),
                JsonObject::from([("path", JsonValue::from(name))]),
            ));
        }
        let root = if self.no_cross_mounts {
            self.root
                .open_subdir_no_xdev(OsStr::new(&components[0]))
                .map_err(|e| no_xdev_err(e, name))?
        } else {
            open(&self.root, OsStr::new(&components[0])).map_err(|e| open_subdir_err(e, name))?
        };
        let identity = root
            .identity()
            .map_err(|e| io_err(e, "witness child root identity", name))?;
        self.check_identity_not_forbidden(identity, name)?;
        Ok(RootedDir {
            root,
            identity,
            forbidden: self.forbidden.clone(),
            no_cross_mounts: self.no_cross_mounts,
            acquired_from: None,
        })
    }

    /// [`Self::open_child_root`] that may cross a mount even where this
    /// authority refuses to (macOS, [`crate::UNPRIVILEGED_MOUNTS`]): for
    /// ACQUIRING a root along a path the caller named (`init` walking from
    /// `/` to a project under `/Users`, across the System-to-Data firmlink,
    /// or to one on a volume under `/Volumes`). The name is still opened
    /// no-follow, and the directory opened must be the one the caller
    /// inspected (`seen`, the device and inode its `metadata` reported), so a
    /// volume mounted there after the inspection refuses `fs/mount-boundary`.
    /// The returned authority keeps this one's mount policy for everything
    /// beneath it.
    pub fn open_child_root_across_mounts(
        &self,
        name: &str,
        seen: HandleIdentity,
    ) -> Result<RootedDir<D>, CheckpointError> {
        let components = validate_rel_path(name)?;
        if components.len() != 1 {
            return Err(checkpoint_format::error::refusal(
                "fs/path-invalid",
                format!("child root name {name:?} must be a single component"),
                JsonObject::from([("path", JsonValue::from(name))]),
            ));
        }
        let root = self
            .root
            .open_subdir(OsStr::new(&components[0]))
            .map_err(|e| open_subdir_err(e, name))?;
        let identity = root
            .identity()
            .map_err(|e| io_err(e, "witness child root identity", name))?;
        if identity != seen {
            // Not the directory the caller inspected: something was mounted
            // (or swapped) there in between. Nothing in it is touched.
            return Err(crate::error::mount_boundary(name));
        }
        self.check_identity_not_forbidden(identity, name)?;
        Ok(RootedDir {
            root,
            identity,
            forbidden: self.forbidden.clone(),
            no_cross_mounts: self.no_cross_mounts,
            acquired_from: None,
        })
    }

    /// [`Self::open_child_root`] that the KERNEL refuses to turn into a
    /// descent into a mount (`RESOLVE_NO_XDEV`): a child that is a mount
    /// point of any kind, a same-filesystem bind mount included, fails
    /// `fs/mount-boundary` and nothing in it is touched. A platform that
    /// cannot give this guarantee fails `fs/mount-guard-unavailable`; it
    /// never silently opens without it.
    pub fn open_child_root_no_xdev(&self, name: &str) -> Result<RootedDir<D>, CheckpointError> {
        let components = validate_rel_path(name)?;
        if components.len() != 1 {
            return Err(checkpoint_format::error::refusal(
                "fs/path-invalid",
                format!("child root name {name:?} must be a single component"),
                JsonObject::from([("path", JsonValue::from(name))]),
            ));
        }
        let root = self
            .root
            .open_subdir_no_xdev(OsStr::new(&components[0]))
            .map_err(|e| no_xdev_err(e, name))?;
        let identity = root
            .identity()
            .map_err(|e| io_err(e, "witness child root identity", name))?;
        self.check_identity_not_forbidden(identity, name)?;
        Ok(RootedDir {
            root,
            identity,
            forbidden: self.forbidden.clone(),
            no_cross_mounts: self.no_cross_mounts,
            acquired_from: None,
        })
    }

    /// Whether the direct child `name` is the root of a mount, per the
    /// kernel's own attribute. `Ok(None)`: this platform or kernel does not
    /// say. Absence is the `ENOENT`-coded error.
    pub fn child_is_mount_root(&self, name: &str) -> Result<Option<bool>, CheckpointError> {
        let components = validate_rel_path(name)?;
        if components.len() != 1 {
            return Err(checkpoint_format::error::refusal(
                "fs/path-invalid",
                format!("child name {name:?} must be a single component"),
                JsonObject::from([("path", JsonValue::from(name))]),
            ));
        }
        self.root
            .child_is_mount_root(OsStr::new(&components[0]))
            .map_err(|e| io_err(e, "mount-root attribute", name))
    }

    /// Enumerate the root handle itself (the `read_dir(".")` a relative-path
    /// API cannot spell). Runs on the very handle this `RootedDir` is bound
    /// to, so an emptiness witness through it is a statement about the
    /// pinned inode, not about whatever a path would resolve to now (§4.3).
    pub fn root_entries(&self) -> Result<Vec<DirEntryInfo>, CheckpointError> {
        self.root
            .entries()
            .map(crate::rewrite_listing)
            .map_err(|e| io_err(e, "enumerate root", "<root>"))
    }

    /// Re-witness the root handle. The handle pins the directory, so a
    /// mismatch is impossible without fd misuse; this exists so authority
    /// types can make revalidation explicit (§4).
    pub fn revalidate(&self) -> Result<(), CheckpointError> {
        let now = self
            .root
            .identity()
            .map_err(|e| io_err(e, "revalidate root", "<root>"))?;
        if now != self.identity {
            return Err(checkpoint_format::error::refusal(
                "fs/root-identity-changed",
                "the root handle no longer has the identity witnessed at open",
                JsonObject::new(),
            ));
        }
        Ok(())
    }

    /// Revalidate the root's NAME BINDING (R2, the real §4 witness): re-open
    /// the acquisition path — the one ambient resolution this type still
    /// performs, and a pure READ (the reopened handle witnesses and is
    /// dropped; no effect ever runs through it) — and compare its identity
    /// with the one witnessed at [`RootedDir::open`]. A store root renamed
    /// away, replaced with a fresh directory, or re-linked to some OTHER
    /// inode after open refuses typed `fs/root-identity-changed`: without
    /// this, a writer holding only the pinned handle would keep issuing
    /// receipts for a tree its name no longer names. A re-open FAILURE is
    /// not silently read as "changed" — it propagates honestly (C8:
    /// cannot-tell is never collapsed), which still refuses any writer that
    /// calls this before its effects. Child-root authorities (no independent
    /// binding) are trivially continuous.
    pub fn revalidate_binding(&self) -> Result<(), CheckpointError> {
        let Some(path) = &self.acquired_from else {
            return Ok(());
        };
        let fresh = D::open_root(path)
            .map_err(|e| io_err(e, "revalidate root binding", &path.display().to_string()))?;
        let now = fresh
            .identity()
            .map_err(|e| io_err(e, "re-witness root binding", &path.display().to_string()))?;
        drop(fresh);
        if now != self.identity {
            return Err(checkpoint_format::error::refusal(
                "fs/root-identity-changed",
                format!(
                    "the path {:?} no longer names the directory witnessed at open \
                     (the store root was renamed, replaced, or re-linked)",
                    path.display().to_string()
                ),
                JsonObject::from([("path", JsonValue::from(path.display().to_string()))]),
            ));
        }
        Ok(())
    }
}

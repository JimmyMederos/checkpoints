//! Witness the workspace and index throughout verification on APFS.

use super::*;
use checkpoint_fs::{EntryKind, EntryMeta, PlatformRootedDir};
use std::path::PathBuf;

pub(super) struct Witness {
    store: PlatformRootedDir,
    admin: PlatformRootedDir,
    admin_path: PathBuf,
    git_entry: EntryMeta,
    index: Identity,
}

impl Witness {
    pub(super) fn open(
        tree: &Tree<'_>,
        store: PlatformRootedDir,
        record: &Record,
    ) -> Result<Self, CheckpointError> {
        check_marker(tree, record)?;
        let git_entry = tree.root.metadata(".git")?.ok_or_else(|| changed(record))?;
        let local = match git_entry.kind {
            EntryKind::Dir => Some(tree.root.open_child_root_no_xdev(".git")?),
            EntryKind::File => None,
            _ => return Err(changed(record)),
        };
        let out = git::run(tree.path(), &["rev-parse", "--absolute-git-dir"])
            .map_err(|err| git_failed(record, "`git rev-parse`", &err))?;
        let path = std::str::from_utf8(out.strip_suffix(b"\n").unwrap_or(&out))
            .map_err(|_| changed(record))?;
        let admin_path = PathBuf::from(path);
        if !admin_path.is_absolute() {
            return Err(changed(record));
        }
        let admin = match local {
            Some(dir) => dir,
            None => PlatformRootedDir::open(&admin_path)?,
        };
        admin.assert_path_binding(&admin_path)?;
        let index = index_identity(&admin, record)?;
        Ok(Self {
            store,
            admin,
            admin_path,
            git_entry,
            index,
        })
    }

    /// The store directory held since the start.
    pub(super) fn store(&self) -> &PlatformRootedDir {
        &self.store
    }

    pub(super) fn check(
        &self,
        tree: &Tree<'_>,
        registry: &Registry,
        record: &Record,
    ) -> Result<(), CheckpointError> {
        tree.root.assert_path_binding(tree.path())?;
        self.store.assert_path_binding(registry.store())?;
        self.admin.assert_path_binding(&self.admin_path)?;
        check_marker(tree, record)?;
        if tree.root.metadata(".git")? != Some(self.git_entry)
            || index_identity(&self.admin, record)? != self.index
        {
            return Err(changed(record));
        }
        Ok(())
    }
}

fn index_identity(admin: &PlatformRootedDir, record: &Record) -> Result<Identity, CheckpointError> {
    let file = admin
        .open_regular_file("index")?
        .ok_or_else(|| changed(record))?;
    handle_identity(&file).map_err(|_| changed(record))
}

fn check_marker(tree: &Tree<'_>, record: &Record) -> Result<(), CheckpointError> {
    if !crate::registry::read_marker_at(&tree.root)?.is_some_and(|m| {
        m.workspace_id == record.workspace_id && m.marker_nonce == record.marker_nonce
    }) {
        return Err(changed(record));
    }
    Ok(())
}

pub(super) fn changed(record: &Record) -> CheckpointError {
    fail(
        "ws/verify-changed",
        format!(
            "the workspace or its Git index at {} could not be bound to this verification",
            record.path
        ),
        record,
    )
}

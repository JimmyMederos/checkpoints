//! Build beside the destination, then place without replacement.

use super::{
    fresh_plan_for_destination, write_fresh_tree, Durability, FreshOptions, FreshReport,
    VerifiedBlobs, STAGING_PREFIX,
};
use crate::manifest::TreeManifest;
use checkpoint_format::seam::crash_point;
use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{FreshTree, RootedDir};
use std::collections::BTreeSet;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};

/// Name of the tree inside its staging container.
const TREE: &str = "tree";

#[cfg(test)]
static FAIL_PARENT_SYNC: AtomicBool = AtomicBool::new(false);

/// Materialize `manifest` as the NEW directory `target` (one component) in
/// `parent`: [`stage_new_tree`], then [`StagedTree::place`].
pub fn materialize_new_tree<D, S>(
    parent: &RootedDir<D>,
    target: &str,
    manifest: &TreeManifest,
    blobs: &S,
    options: &FreshOptions,
) -> Result<FreshReport, CheckpointError>
where
    D: DirHandle + Sync,
    S: VerifiedBlobs + Sync + ?Sized,
{
    stage_new_tree(parent, target, manifest, blobs, options)?.place()
}

/// A complete tree in its staging container beside `target`, not yet
/// placed. Dropped without [`Self::place`], it is removed
/// ([`Self::discard`]).
pub struct StagedTree<'p, D: DirHandle> {
    parent: &'p RootedDir<D>,
    target: String,
    container_name: String,
    container: Option<RootedDir<D>>,
    tree: Option<FreshTree<D>>,
    /// Every path the build may have created (the manifest's).
    paths: Vec<String>,
    report: FreshReport,
    durable: bool,
}

/// Build `manifest` as a new tree in a private staging container in
/// `parent`, beside `target` (one component, which must not exist). See the
/// module docs. Refuses `materialize/target-exists` when anything is at
/// `target`, before anything is written. On any failure the staging is
/// removed before the error returns (and the error names it when it could
/// not be).
pub fn stage_new_tree<'p, D, S>(
    parent: &'p RootedDir<D>,
    target: &str,
    manifest: &TreeManifest,
    blobs: &S,
    options: &FreshOptions,
) -> Result<StagedTree<'p, D>, CheckpointError>
where
    D: DirHandle + Sync,
    S: VerifiedBlobs + Sync + ?Sized,
{
    if checkpoint_fs::validate_rel_path(target)?.len() != 1 {
        return Err(error::refusal(
            "materialize/target-invalid",
            format!("the new directory must be one name inside its parent, not {target:?}"),
            JsonObject::from([("target", JsonValue::from(target))]),
        ));
    }
    if parent.metadata(target)?.is_some() {
        return Err(target_exists(target, "exists"));
    }
    let (container_name, container) = parent.create_private_dir(STAGING_PREFIX)?;
    let tree = match container.create_fresh_tree(TREE) {
        Ok(tree) => tree,
        Err(err) => {
            drop(container);
            let cleaned = parent.remove_empty_dir(&container_name);
            return Err(with_leftover(err, cleaned.err(), &container_name));
        }
    };
    let durable = options.durability == Durability::Durable;
    let mut staged = StagedTree {
        parent,
        target: target.to_string(),
        container_name,
        container: Some(container),
        tree: Some(tree),
        paths: manifest
            .entries()
            .iter()
            .map(|e| e.path().to_string())
            .collect(),
        report: FreshReport::default(),
        durable,
    };
    let barrier = checkpoint_fs::FILESYSTEM_SYNC_AVAILABLE;
    let sync_each = durable && !barrier;
    let tree = staged.tree.as_mut().expect("just set");
    let plan = fresh_plan_for_destination(
        manifest,
        tree.name_semantics(),
        tree.root().apfs_name_policy(),
    );
    let built = plan.and_then(|plan| {
        let mut report = write_fresh_tree(tree, &plan, blobs, options, sync_each)?;
        if durable {
            // Without a filesystem barrier every file was synced as it was
            // written and the directories are synced here; where directories
            // cannot be synced (some volumes on Windows) the answer is the honest
            // `false` (R5), the files having been flushed one by one.
            report.synced = if barrier {
                tree.sync_filesystem()
            } else {
                tree.sync_directories()
            }
            .map_err(|err| {
                error::refusal(
                    "materialize/not-durable",
                    format!(
                        "the new tree could not be made durable ({}); it was not placed",
                        err.message
                    ),
                    JsonObject::from([("code", JsonValue::from(err.code))]),
                )
            })?;
        }
        Ok(report)
    });
    match built {
        Ok(report) => staged.report = report,
        Err(err) => {
            let name = staged.container_name.clone();
            let cleaned = staged.remove();
            return Err(with_leftover(err, cleaned.err(), &name));
        }
    }
    crash_point("fresh-tree:written-unplaced");
    Ok(staged)
}

impl<D: DirHandle> StagedTree<'_, D> {
    /// What was written.
    pub fn report(&self) -> &FreshReport {
        &self.report
    }

    /// The staging container's name in the parent.
    pub fn staging_name(&self) -> &str {
        &self.container_name
    }

    /// The staged tree's root authority (to read it back before placing).
    pub fn tree(&self) -> Option<&RootedDir<D>> {
        self.tree.as_ref().map(FreshTree::root)
    }

    /// Rename the tree to `target` in the parent, as one no-replace rename
    /// between the held container and parent handles: whatever took the
    /// name since [`stage_new_tree`] looked wins (`materialize/target-appeared`,
    /// nothing at it touched, the staging removed). A parent opened by path
    /// whose path no longer names it refuses `materialize/parent-moved` first.
    /// Durable: the destination parent is synced after the rename, as is
    /// the source container on macOS. Then the empty container is removed
    /// and macOS syncs the destination parent again to persist that removal.
    /// A failed removal is reported in [`FreshReport::staging_left`].
    pub fn place(mut self) -> Result<FreshReport, CheckpointError> {
        // Every handle below the tree is closed before it moves (Windows
        // will not rename a directory with open handles inside it).
        let paths = std::mem::take(&mut self.paths);
        let tree = self.tree.take().expect("a staged tree has its tree");
        drop(tree.finish());
        let container = self
            .container
            .take()
            .expect("a staged tree has its container");
        // The parent's path still names the directory held since the start
        // (R2): otherwise the tree would be placed somewhere the path the
        // caller gave no longer leads.
        if let Err(err) = self.parent.revalidate_binding() {
            let cleaned = remove_staged(self.parent, &container, &self.container_name, &paths);
            let err = error::refusal(
                "materialize/parent-moved",
                format!(
                    "the directory the new tree was to be placed in was moved or replaced \
                     while it was written ({}); nothing was placed",
                    err.message
                ),
                JsonObject::from([("target", JsonValue::from(self.target.as_str()))]),
            );
            return Err(with_leftover(err, cleaned.err(), &self.container_name));
        }
        if let Err(err) = container.rename_noreplace_into(TREE, self.parent, &self.target) {
            let appeared = self.parent.metadata(&self.target).ok().flatten().is_some();
            let err = if appeared {
                target_exists(&self.target, "appeared")
            } else {
                error::refusal(
                    "materialize/place-failed",
                    format!(
                        "could not rename the new tree to {:?}: {}",
                        self.target, err.message
                    ),
                    JsonObject::from([("target", JsonValue::from(self.target.as_str()))]),
                )
            };
            // The tree is still in the container: take it down by walking
            // what it holds again, through a fresh look (its handles are
            // closed).
            let cleaned = remove_staged(self.parent, &container, &self.container_name, &paths);
            return Err(with_leftover(err, cleaned.err(), &self.container_name));
        }
        let mut report = std::mem::take(&mut self.report);
        // Through the held handles: the rename changed these directories.
        let parent_synced = if self.durable {
            Some(self.sync_placement(&container))
        } else {
            None
        };
        crash_point("fresh-tree:placed-staging-left");
        drop(container);
        if self.parent.remove_empty_dir(&self.container_name).is_err() {
            report.staging_left = Some(self.container_name.clone());
        }
        #[cfg(target_os = "macos")]
        let parent_synced = parent_synced.map(|result| {
            result.and_then(|synced| {
                if report.staging_left.is_some() {
                    return Ok(synced);
                }
                self.parent
                    .sync_held_directory()
                    .map(|removed| synced && removed)
                    .map_err(|err| ("directory holding it after staging cleanup", err))
            })
        });
        match parent_synced {
            None => {}
            Some(Ok(synced)) => report.synced &= synced,
            // Placed, but the rename may not survive a power loss: the
            // caller asked for a durable tree and is told it is not one.
            Some(Err((parent, err))) => {
                let mut detail = JsonObject::from([
                    ("target", JsonValue::from(self.target.as_str())),
                    ("placed", JsonValue::Bool(true)),
                    ("code", JsonValue::from(err.code)),
                ]);
                detail.set(
                    "staging_left",
                    report
                        .staging_left
                        .clone()
                        .map(JsonValue::from)
                        .unwrap_or(JsonValue::Null),
                );
                let left = report
                    .staging_left
                    .as_deref()
                    .map(|name| {
                        format!(" The empty staging directory {name} beside it is left; remove it.")
                    })
                    .unwrap_or_default();
                return Err(error::refusal(
                    "materialize/placed-not-durable",
                    format!(
                        "the new tree was placed at {:?}, complete and verified, but the \
                         {parent} could not be synced ({}), so the rename may not \
                         survive a power loss.{left}",
                        self.target, err.message
                    ),
                    detail,
                ));
            }
        }
        Ok(report)
    }

    fn sync_placement(
        &self,
        container: &RootedDir<D>,
    ) -> Result<bool, (&'static str, CheckpointError)> {
        let destination = "directory holding it";
        #[cfg(target_os = "macos")]
        let source_synced = container
            .sync_held_directory()
            .map_err(|err| ("staging directory it moved from", err))?;
        #[cfg(not(target_os = "macos"))]
        let source_synced = {
            let _ = container;
            true
        };
        #[cfg(test)]
        if FAIL_PARENT_SYNC.load(Ordering::SeqCst) {
            return Err((
                destination,
                error::refusal("fs/io", "injected sync failure", JsonObject::new()),
            ));
        }
        let dest_synced = self
            .parent
            .sync_held_directory()
            .map_err(|err| (destination, err))?;
        Ok(source_synced && dest_synced)
    }

    /// Remove the staged tree and its container without placing it.
    pub fn discard(mut self) -> Result<(), CheckpointError> {
        self.remove()
    }

    fn remove(&mut self) -> Result<(), CheckpointError> {
        let Some(container) = self.container.take() else {
            return Ok(());
        };
        let removed = match self.tree.take() {
            Some(tree) => tree
                .discard(self.paths.iter().map(String::as_str))
                .and_then(|_| container.remove_empty_dir(TREE)),
            None => Ok(()),
        };
        drop(container);
        removed.and_then(|_| self.parent.remove_empty_dir(&self.container_name))
    }
}

impl<D: DirHandle> Drop for StagedTree<'_, D> {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

/// Take down a staged tree whose handles were already closed (a failed
/// placement): reopen it as a fresh look and unlink what the manifest names,
/// then the directories, with `rmdir` only.
fn remove_staged<D: DirHandle>(
    parent: &RootedDir<D>,
    container: &RootedDir<D>,
    container_name: &str,
    paths: &[String],
) -> Result<(), CheckpointError> {
    let tree = container.open_child_root(TREE)?;
    let mut dirs: BTreeSet<&str> = BTreeSet::new();
    for path in paths {
        match tree.metadata(path)? {
            Some(meta) if meta.kind != checkpoint_fs::EntryKind::Dir => {
                tree.remove_entry(path)?;
            }
            _ => {}
        }
        let mut path = path.as_str();
        while let Some((dir, _)) = path.rsplit_once('/') {
            if !dirs.insert(dir) {
                break;
            }
            path = dir;
        }
    }
    let mut dirs: Vec<&str> = dirs.into_iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
    for dir in dirs {
        if tree.metadata(dir)?.is_some() {
            tree.remove_empty_dir(dir)?;
        }
    }
    drop(tree);
    container.remove_empty_dir(TREE)?;
    parent.remove_empty_dir(container_name)
}

fn target_exists(target: &str, how: &str) -> CheckpointError {
    let (code, message) = if how == "appeared" {
        (
            "materialize/target-appeared",
            format!(
                "{target:?} appeared while the new tree was being built; nothing at it was \
                 touched or replaced, and the tree was not placed"
            ),
        )
    } else {
        (
            "materialize/target-exists",
            format!(
                "{target:?} already exists; materialize only creates a new directory and never \
                 writes into or replaces an existing one. Nothing was written"
            ),
        )
    };
    error::refusal(
        code,
        message,
        JsonObject::from([("target", JsonValue::from(target))]),
    )
}

/// Add the staging container to an error when it could not be removed.
fn with_leftover(
    mut err: CheckpointError,
    cleanup: Option<CheckpointError>,
    container: &str,
) -> CheckpointError {
    if let Some(cleanup) = cleanup {
        err.message = format!(
            "{}. The staging directory {container} beside it could not be removed ({}): \
             nothing reads it; remove it",
            err.message, cleanup.message
        );
        err.detail
            .set("staging_left", JsonValue::from(container.to_string()));
    }
    err
}

#[cfg(all(test, target_os = "linux"))]
mod placement_tests {
    use super::{materialize_new_tree, FAIL_PARENT_SYNC};
    use crate::engine::BlobSource;
    use crate::fresh::{FreshOptions, Rehashing};
    use crate::manifest::TreeManifest;
    use checkpoint_format::{CheckpointError, ContentHash, JsonValue};
    use std::sync::atomic::Ordering;

    struct One(Vec<u8>);
    impl BlobSource for &One {
        fn read_blob(&self, _hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
            Ok(self.0.clone())
        }
    }

    /// Review item 5: a parent sync that failed after the rename returned a
    /// plain I/O error, with the tree placed and its container left. It is
    /// the typed `materialize/placed-not-durable`, saying the tree is there,
    /// and the empty container is removed first.
    #[test]
    fn a_failed_parent_sync_after_the_rename_says_placed_not_durable() {
        let base = std::env::temp_dir().join(format!("ckpt-place-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let _base_guard = checkpoint_testdir::TestDir::adopt(&base);
        let blob = One(b"x".to_vec());
        let manifest = TreeManifest::new(
            None,
            Vec::new(),
            None,
            vec![crate::ManifestEntry::File {
                path: "f".into(),
                hash: Some(checkpoint_format::sha256_hex(b"x")),
                size: Some(1),
                mode: None,
            }],
        )
        .unwrap();
        let parent = checkpoint_fs::StdRootedDir::open(&base).unwrap();
        FAIL_PARENT_SYNC.store(true, Ordering::SeqCst);
        let result = materialize_new_tree(
            &parent,
            "out",
            &manifest,
            &Rehashing(&blob),
            &FreshOptions::default(),
        );
        FAIL_PARENT_SYNC.store(false, Ordering::SeqCst);
        let err = result.unwrap_err();
        assert_eq!(err.code, "materialize/placed-not-durable");
        assert_eq!(err.detail.get("placed"), Some(&JsonValue::Bool(true)));
        assert_eq!(std::fs::read(base.join("out/f")).unwrap(), b"x");
        let names: Vec<_> = std::fs::read_dir(&base).unwrap().collect();
        assert_eq!(names.len(), 1, "only the placed tree");
        let _ = std::fs::remove_dir_all(&base);
    }
}

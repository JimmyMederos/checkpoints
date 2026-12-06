//! What a reclaim reads of the store's restore record, and the blocker it
//! raises for an interrupted restore inside the tree it would delete.
//!
//! A destructive `ws reclaim` holds the restore guard shared for its whole run
//! and reads the record THROUGH THAT GUARD ([`Registry::with_restore_record`]),
//! both when it plans and in its last look before the rename, so the record it
//! judges is the one in the `restore/` directory its lock stands in
//! (docs/HAZARDS.md R19). Given no reader (a look, a stale report, a recycle)
//! the record is looked up from the store root without following anything
//! (`inspect_intent_in_store`). Either way a record that cannot be inspected,
//! or is there but cannot be read as a record (torn, not UTF-8, invalid), is
//! never taken for "no restore": it blocks the reclaim as cannot-tell.

use std::path::Path;
use std::sync::Arc;

use checkpoint_format::CheckpointError;
use checkpoint_fs::PlatformRootedDir;
use checkpoint_reconcile::RestoreInspection;

use super::{engine::identity_text, Blocker, TRASH_DIR};
use crate::registry::Registry;

/// Reads the store's restore record for a reclaim: in the CLI, through the
/// shared restore guard the command holds.
#[derive(Clone)]
pub struct RestoreRecordReader(Arc<dyn Fn() -> std::io::Result<RestoreInspection> + Send + Sync>);

impl RestoreRecordReader {
    pub fn new(
        read: impl Fn() -> std::io::Result<RestoreInspection> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(read))
    }
}

impl std::fmt::Debug for RestoreRecordReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RestoreRecordReader")
    }
}

impl Registry {
    /// This registry, reading the store's restore record with `reader` (the
    /// guard the caller holds) for every reclaim check, never by path.
    pub fn with_restore_record(mut self, reader: RestoreRecordReader) -> Registry {
        self.restore_record = Some(reader);
        self
    }

    fn read_restore_record(&self) -> std::io::Result<RestoreInspection> {
        match &self.restore_record {
            Some(reader) => (reader.0)(),
            None => checkpoint_reconcile::inspect_intent_in_store(self.store()),
        }
    }
}

/// An interrupted restore (`restore/restore-intent.json` in the store) whose
/// directory is this workspace or lies inside it. Reclaiming deletes that
/// directory, after which `--continue` and `--abort` have nothing to act on and
/// the record blocks `ckpt save` and every restore for good, so the reclaim
/// refuses until the restore is finished, undone, or the record is moved aside
/// by hand. A record that cannot be inspected refuses too (cannot tell): it
/// may be exactly that restore. Reads the record; changes nothing.
pub(crate) fn interrupted_restore_blocker(registry: &Registry, tree: &Path) -> Option<Blocker> {
    use checkpoint_reconcile::{interrupted_restore_advice, release_record_by_hand};
    let control_dir = registry.store().join("restore");
    let record_file = control_dir.join(checkpoint_reconcile::describe::RESTORE_INTENT_FILE);
    let prior = match registry.read_restore_record() {
        Ok(RestoreInspection::Incomplete(prior)) => prior,
        Ok(RestoreInspection::None | RestoreInspection::Complete(_)) => return None,
        // A torn, non-UTF-8 or invalid record is not "no restore": it may be
        // the record of a restore into this very tree, cut off mid-write.
        // `--continue` and `--abort` refuse it; so does the reclaim.
        Ok(RestoreInspection::Unreadable { reason }) => {
            return Some(Blocker::cannot_tell(
                "ws/cannot-tell",
                format!(
                    "the store's restore record ({}) cannot be read as a restore record \
                     ({reason}), so ckpt cannot tell whether a restore into this workspace was \
                     interrupted; nothing was changed. Resolve it {}; then run this again",
                    record_file.display(),
                    checkpoint_reconcile::unreadable_intent_advice(&reason, &control_dir).recover,
                ),
            ))
        }
        Err(error) => {
            return Some(Blocker::cannot_tell(
                "ws/cannot-tell",
                format!(
                    "the store's restore record ({}) cannot be inspected ({error}), so ckpt \
                     cannot tell whether a restore into this workspace was interrupted; \
                     nothing was changed. Make it readable (or, if it is not a directory with \
                     a regular file in it, move `{}` aside) and run this again",
                    record_file.display(),
                    control_dir.display(),
                ),
            ))
        }
    };
    let root = Path::new(&prior.root);
    let root_label = checkpoint_reconcile::restore_command::recorded_root_for_advice(&prior.root)
        .unwrap_or("the original destination whose spelling must be verified");
    match contains_restore_root(tree, root, &prior.root_id) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(reason) => {
            return Some(Blocker::cannot_tell(
                "ws/cannot-tell",
                format!(
                    "the store's interrupted restore at {} could not be located relative to {} \
                     ({reason}); finish or undo it before reclaiming, or {}",
                    root_label,
                    tree.display(),
                    release_record_by_hand(&prior, &control_dir),
                ),
            ));
        }
    }
    let advice = interrupted_restore_advice(&prior, &control_dir);
    let way = match &prior.lineage {
        Some(lineage) => {
            use checkpoint_reconcile::describe::Resolution;
            let verb = &lineage.target.verb;
            let instruction = checkpoint_reconcile::restore_command::with_recovery_store(
                registry.store(),
                || {
                    let finish = Resolution::Continue.render_for(verb, &prior, &[], false);
                    let abort = Resolution::Abort.render_for(verb, &prior, &[], false);
                    match (finish.code(), abort.code()) {
                        (Some(finish), Some(abort)) => {
                            format!("Finish or undo it first: {finish} or {abort} (add --dry-run to look).")
                        }
                        _ => format!(
                            "{} Alternatively, {} Add --dry-run to look.",
                            finish.plain(),
                            abort.plain()
                        ),
                    }
                },
            );
            format!(
                "{instruction} If you mean to let go of it instead, {}",
                release_record_by_hand(&prior, &control_dir)
            )
        }
        None => advice.recover.clone(),
    };
    Some(Blocker::verdict(
        "ws/restore-interrupted-here",
        format!(
            "a restore into {} was interrupted and its record is in the store at {}. \
             Moving or deleting this tree would put the restore directory or its recorded path \
             out of reach, preventing `--continue` and `--abort`. {way}",
            root_label,
            record_file.display(),
        ),
    ))
}

#[cfg(not(windows))]
fn path_is_within(path: &Path, tree: &Path) -> bool {
    path.starts_with(tree)
}

#[cfg(windows)]
fn path_is_within(path: &Path, tree: &Path) -> bool {
    use std::ffi::OsStr;
    use std::path::{Component, Prefix};

    let same_name = |left: &OsStr, right: &OsStr| {
        left == right
            || match (left.to_str(), right.to_str()) {
                (Some(left), Some(right)) => checkpoint_fs::ntfs::same_name_any_case(left, right),
                _ => false,
            }
    };
    let mut path = path.components();
    tree.components()
        .all(|expected| match (path.next(), expected) {
            (Some(Component::Normal(left)), Component::Normal(right)) => same_name(left, right),
            (Some(Component::Prefix(left)), Component::Prefix(right)) => {
                match (left.kind(), right.kind()) {
                    (
                        Prefix::Disk(left) | Prefix::VerbatimDisk(left),
                        Prefix::Disk(right) | Prefix::VerbatimDisk(right),
                    ) => left.eq_ignore_ascii_case(&right),
                    (
                        Prefix::UNC(left_host, left_share)
                        | Prefix::VerbatimUNC(left_host, left_share),
                        Prefix::UNC(right_host, right_share)
                        | Prefix::VerbatimUNC(right_host, right_share),
                    ) => same_name(left_host, right_host) && same_name(left_share, right_share),
                    (Prefix::Verbatim(left), Prefix::Verbatim(right)) => same_name(left, right),
                    (left, right) => left == right,
                }
            }
            (Some(actual), expected) => actual == expected,
            (None, _) => false,
        })
}

/// Protect the path recovery must open even if a symlink on it points
/// outside the tree. Also compare the directories reached by the paths:
/// the recorded path may reach into the tree through a symlink elsewhere.
/// If the root does not resolve to its recorded identity, fail closed.
fn contains_restore_root(tree: &Path, root: &Path, root_id: &str) -> Result<bool, String> {
    if path_is_within(root, tree)
        || std::fs::canonicalize(tree).is_ok_and(|current| path_is_within(root, &current))
    {
        return Ok(true);
    }
    let restored = PlatformRootedDir::open(root).map_err(|err| err.message)?;
    if identity_text(restored.identity()) != root_id {
        return Err("the recorded root's identity changed".into());
    }
    let candidate = PlatformRootedDir::open(tree).map_err(|err| err.message)?;
    if restored.identity() == candidate.identity() {
        return Ok(true);
    }
    match restored
        .has_ancestor(candidate.identity())
        .map_err(|err| err.message)?
    {
        Some(inside) => Ok(inside),
        None => {
            match (
                restored.held_path().map_err(|err| err.message)?,
                candidate.held_path().map_err(|err| err.message)?,
            ) {
                (Some(restored), Some(candidate)) => Ok(path_is_within(&restored, &candidate)),
                _ => {
                    let canonical =
                        |path: &Path| std::fs::canonicalize(path).map_err(|err| err.to_string());
                    Ok(path_is_within(&canonical(root)?, &canonical(tree)?))
                }
            }
        }
    }
}

/// Remove an emptied trash directory if the restore record allows it.
pub(super) fn tidy(registry: &Registry, parent: &Path) {
    if interrupted_restore_blocker(registry, &parent.join(TRASH_DIR)).is_none() {
        if let Ok(dir) = PlatformRootedDir::open(parent) {
            let _ = dir.remove_empty_dir(TRASH_DIR);
        }
    }
}

/// [`interrupted_restore_blocker`] for a reclaim about to delete `tree` (or
/// move it, before the rename): `Err(refuse(blocker))` when the record names
/// `tree` or a directory inside it, or cannot be read. Every delete calls it
/// with the path the tree stands at NOW: a tree in the trash area is checked
/// at its trash path, which is where a restore into it (`--root` at the
/// quarantined tree) recorded it (docs/HAZARDS.md R20).
pub(crate) fn refuse_restore_in(
    registry: &Registry,
    tree: &Path,
    refuse: impl FnOnce(Blocker) -> CheckpointError,
) -> Result<(), CheckpointError> {
    match interrupted_restore_blocker(registry, tree) {
        Some(blocker) => Err(refuse(blocker)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_path_containment_ignores_case_and_respects_component_boundaries() {
        let tree = Path::new(r"C:\Work\Workspace");
        assert!(path_is_within(
            Path::new(r"\\?\c:\work\workspace\data"),
            tree
        ));
        assert!(!path_is_within(
            Path::new(r"c:\work\workspace-two\data"),
            tree
        ));
        assert!(path_is_within(
            Path::new(r"\\?\UNC\host\share\work\data"),
            Path::new(r"\\HOST\SHARE\Work"),
        ));
        assert!(!path_is_within(
            Path::new(r"c:\work\strasse\data"),
            Path::new(r"C:\Work\straße"),
        ));
        let name = "ß".repeat(128);
        let plain = std::path::PathBuf::from(r"C:\Work").join(&name);
        let verbatim = std::path::PathBuf::from(r"\\?\c:\work")
            .join(&name)
            .join("data");
        assert!(path_is_within(&verbatim, &plain));
    }

    #[cfg(unix)]
    #[test]
    fn the_recorded_path_can_be_inside_the_current_canonical_tree_only() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!(
            "ckpt-reclaim-current-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let actual = base.join("current/workspace");
        let outside = base.join("outside");
        std::fs::create_dir_all(&actual).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let actual = std::fs::canonicalize(actual).unwrap();
        let root = actual.join("data");
        symlink(&outside, &root).unwrap();
        symlink(base.join("current"), base.join("registered")).unwrap();
        let tree = base.join("registered/workspace");
        let root_id = identity_text(PlatformRootedDir::open(&outside).unwrap().identity());

        assert!(!path_is_within(&root, &tree));
        assert!(!path_is_within(
            &std::fs::canonicalize(&root).unwrap(),
            &actual
        ));
        assert_eq!(contains_restore_root(&tree, &root, &root_id), Ok(true));
        std::fs::remove_dir_all(base).unwrap();
    }

    /// A reclaim reads the record through the reader it was given, and an
    /// inspection that fails is never taken for "no restore".
    #[test]
    fn the_given_reader_is_used_and_a_failed_inspection_blocks() {
        let store = std::env::temp_dir().join(format!(
            "ckpt-reclaim-record-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&store).unwrap();
        let tree = store.join("tree");
        // Nothing at the path: by path, nothing blocks.
        assert!(interrupted_restore_blocker(&Registry::open(&store), &tree).is_none());
        let failing = Registry::open(&store).with_restore_record(RestoreRecordReader::new(|| {
            Err(std::io::Error::other("the held directory cannot be read"))
        }));
        let blocker = interrupted_restore_blocker(&failing, &tree).expect("a failure blocks");
        assert!(blocker.cannot_tell, "{blocker:?}");
        assert!(
            blocker.message.contains("cannot be read"),
            "{}",
            blocker.message
        );
        // A link at `restore` is an inspection failure by path too, never a
        // record read from where it points.
        #[cfg(unix)]
        {
            let elsewhere = store.join("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, store.join("restore")).unwrap();
            let blocker = interrupted_restore_blocker(&Registry::open(&store), &tree)
                .expect("a linked restore directory blocks");
            assert!(blocker.cannot_tell, "{blocker:?}");
        }
        let _ = std::fs::remove_dir_all(&store);
    }

    /// PR #26 review 2, item 1: a record that is there but cannot be read as
    /// a restore record (torn JSON, bytes that are not UTF-8, a field that is
    /// not valid) is not "no restore". It may be the record of a restore into
    /// this very tree, cut off mid-write; `--continue` and `--abort` refuse it,
    /// and so does every reclaim, through a held reader or from the store root.
    #[test]
    fn an_unreadable_record_blocks_as_cannot_tell() {
        let store = std::env::temp_dir().join(format!(
            "ckpt-reclaim-torn-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&store);
        std::fs::create_dir_all(store.join("restore")).unwrap();
        let tree = store.join("tree");
        let record = store
            .join("restore")
            .join(checkpoint_reconcile::describe::RESTORE_INTENT_FILE);
        let bodies: [&[u8]; 3] = [
            b"{\"phase\": \"writ",
            b"{\"phase\": \"\xff\xfe\"}",
            b"{\"phase\": \"writing\"}",
        ];
        for body in bodies {
            std::fs::write(&record, body).unwrap();
            assert!(matches!(
                checkpoint_reconcile::inspect_intent_in_store(&store).unwrap(),
                RestoreInspection::Unreadable { .. }
            ));
            // From the store root (a look, a stale report).
            let blocker = interrupted_restore_blocker(&Registry::open(&store), &tree)
                .expect("an unreadable record blocks");
            assert!(blocker.cannot_tell, "{blocker:?}");
            assert_eq!(blocker.code, "ws/cannot-tell");
            assert!(
                blocker
                    .message
                    .contains("cannot be read as a restore record"),
                "{}",
                blocker.message
            );
        }
        // Through a held reader (an acting reclaim, ordinary or stale).
        let held = Registry::open(&store).with_restore_record(RestoreRecordReader::new(|| {
            Ok(RestoreInspection::Unreadable {
                reason: "malformed JSON".into(),
            })
        }));
        let blocker = interrupted_restore_blocker(&held, &tree).expect("it blocks held too");
        assert!(blocker.cannot_tell, "{blocker:?}");
        let _ = std::fs::remove_dir_all(&store);
    }
}

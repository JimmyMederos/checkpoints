//! Phases 6 and 7 — THE HUSKS (after writes, never before) and FINALIZE
//! (the intent reaches Complete with its finish time).

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{CheckpointError, JsonObject};

use super::{now_iso, refuse, Site};
use crate::describe::{RestoreIntent, RestorePhase};

/// The husk pass's outcome: removed dirs, and dirs kept WITH THE REASON.
pub(crate) struct HuskOutcome {
    pub(crate) removed_dirs: Vec<String>,
    pub(crate) kept_dirs: Vec<(String, String)>,
}

pub(crate) fn phase_husk_pass(
    site: &Site<'_>,
    emptied_dirs: &[String],
) -> Result<HuskOutcome, CheckpointError> {
    // ---- 3b. THE HUSKS: after writes, never before; `rmdir` cannot remove
    // a non-empty directory, so the kernel refusal IS the guard.
    site.authority.revalidate_binding().map_err(|e| {
        refuse(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    let root_real = &site.root_real;
    let mut removed_dirs = Vec::new();
    let mut kept_dirs: Vec<(String, String)> = Vec::new();
    for dir in emptied_dirs {
        // RE-RESOLVED here: containment via the walk itself; boundaries by name.
        let display = root_real.join(dir.replace('/', std::path::MAIN_SEPARATOR_STR));
        if crate::resolve::boundary_for(
            &display,
            root_real,
            site.plan.store_root_real.as_deref(),
            &site.plan.floor_paths,
            site.authority.name_semantics(),
            &|rel| site.authority.folds_under(rel),
        )
        .is_some()
        {
            kept_dirs.push((dir.clone(), "protected boundary".to_string()));
            continue;
        }
        match site.rooted.remove_empty_dir_no_xdev(dir) {
            Ok(()) => {
                removed_dirs.push(dir.clone());
                // PER-EFFECT GRANULARITY:
                // the same law mid-delete carries — a kill between two
                // rmdirs leaves a resumable writing-phase intent, and the
                // resume re-runs the remaining husks.
                super::crash_point("restore:mid-husk");
            }
            Err(e) => kept_dirs.push((dir.clone(), e.code.to_string())),
        }
    }
    Ok(HuskOutcome {
        removed_dirs,
        kept_dirs,
    })
}

/// Phase 7 — FINALIZE: the intent reaches Complete with its finish time.
///
/// `make_durable` runs FIRST and must succeed: `complete` is a promise that
/// the tree holds the checkpoint, and it is written durably, while the
/// restored bytes were published atomic-only. A replacement is move aside,
/// unlink, rename into a vacant name, so ext4's `auto_da_alloc` does not
/// cover it: after a power loss the record could say complete over
/// zero-length files whose old bytes are unlinked, with no interrupted
/// record to say so (docs/HAZARDS.md H132). If the barrier fails, the record
/// stays in its writing phase: an interrupted restore, resolved with
/// `--continue` or `--abort`.
pub(crate) fn finalize_intent(
    control_dir: &Path,
    intent: &mut RestoreIntent,
    make_durable: impl FnOnce() -> Result<(), CheckpointError>,
) -> Result<(), CheckpointError> {
    if let Err(error) = make_durable() {
        // The record says so, for the pass that finishes this restore: the
        // error has been seen, so its own `syncfs` will not report it again,
        // and the tree's cached bytes may read correctly while the disk
        // holds something else. That pass rewrites every file (H132).
        if let Some(lineage) = intent.lineage.as_mut() {
            lineage.durability_failed = true;
            let _ = crate::describe::record_intent(control_dir, intent);
        }
        return Err(error);
    }
    if let Some(lineage) = intent.lineage.as_mut() {
        lineage.durability_failed = false;
    }
    intent.phase = RestorePhase::Complete;
    intent.finished_at = Some(now_iso());
    crate::describe::record_intent(control_dir, intent)
}

#[cfg(test)]
thread_local! {
    /// Test-only fault seam: the next barrier on this thread reports a
    /// writeback error, as `syncfs` does after an EIO or ENOSPC.
    pub(crate) static FAIL_NEXT_BARRIER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// How many times a restore has made its tree durable (the barrier before
/// `complete`). Process-wide and monotone, like the engine's application
/// counter: a probe for tests, never a decision input.
static TREE_DURABILITY_BARRIERS: AtomicU64 = AtomicU64::new(0);

/// See [`TREE_DURABILITY_BARRIERS`].
pub fn tree_durability_barriers() -> u64 {
    TREE_DURABILITY_BARRIERS.load(Ordering::SeqCst)
}

/// The barrier [`finalize_intent`] runs on a live restore: everything the
/// restore wrote reaches stable storage. Linux: one `syncfs` on the root's
/// own handle. Elsewhere (no such call): every file was synced before the
/// rename that published it (`CoreOptions::content_fsync`), so what is left
/// is each directory the restore wrote into (a no-op on Windows, W13).
pub(crate) fn make_tree_durable(
    rooted: &checkpoint_fs::PlatformRootedDir,
    written: &[String],
) -> Result<(), CheckpointError> {
    let not_durable = |e: CheckpointError| {
        refuse(
            "restore/not-durable",
            format!(
                "the restored files could not be made durable ({}), so the restore is not recorded as \
                 complete; it stays interrupted: run the same command with --continue to finish it (it \
                 writes every restored file again from the checkpoint, since what reads back may not be \
                 what is on disk), or \
                 --abort to put the tree back",
                e.message
            ),
            JsonObject::from([("cause", checkpoint_format::JsonValue::from(e.code))]),
        )
    };
    TREE_DURABILITY_BARRIERS.fetch_add(1, Ordering::SeqCst);
    #[cfg(test)]
    if FAIL_NEXT_BARRIER.with(|fail| fail.replace(false)) {
        return Err(not_durable(refuse(
            "EIO",
            "injected writeback error",
            JsonObject::new(),
        )));
    }
    if rooted.sync_filesystem().map_err(not_durable)? {
        return Ok(());
    }
    let mut dirs: Vec<&str> = written
        .iter()
        .map(|path| path.rsplit_once('/').map_or("", |(dir, _)| dir))
        .collect();
    dirs.sort_unstable();
    dirs.dedup();
    for dir in dirs {
        // A directory that is not there holds nothing this restore wrote
        // (an entry it only verified, under a parent removed since).
        let is_dir = dir.is_empty()
            || matches!(rooted.metadata(dir), Ok(Some(meta)) if meta.kind == checkpoint_fs::EntryKind::Dir);
        if is_dir {
            rooted.sync_directory(dir).map_err(not_durable)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::describe::{inspect_intent, AnnouncedTotals, RestoreInspection};

    fn writing_intent() -> RestoreIntent {
        RestoreIntent {
            phase: RestorePhase::Writing,
            root: "/data/work".to_string(),
            root_id: "root-id".to_string(),
            rescue_ref: "rescue@1".to_string(),
            rescue_head: None,
            announced: AnnouncedTotals::default(),
            confirmed_unusual: false,
            unusual_reasons: Vec::new(),
            planned_deletes: Vec::new(),
            planned_writes: vec!["a.txt".to_string()],
            plan_digest: None,
            started_at: "2026-10-22T00:00:00.000Z".to_string(),
            finished_at: None,
            lineage: None,
        }
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ckpt-finalize-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// H132: `complete` is recorded only after the barrier, and never when
    /// the barrier fails.
    #[test]
    fn complete_is_recorded_only_after_the_tree_is_durable() {
        let control = scratch("order");
        let mut intent = writing_intent();
        crate::describe::record_intent(&control, &intent).unwrap();
        let mut barrier_saw = None;
        finalize_intent(&control, &mut intent, || {
            barrier_saw = Some(inspect_intent(&control).unwrap().phase());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            barrier_saw,
            Some(Some(RestorePhase::Writing)),
            "the barrier ran while the record still said writing"
        );
        assert!(matches!(
            inspect_intent(&control).unwrap(),
            RestoreInspection::Complete(_)
        ));

        let mut intent = writing_intent();
        crate::describe::record_intent(&control, &intent).unwrap();
        let err = finalize_intent(&control, &mut intent, || {
            Err(refuse("restore/not-durable", "EIO", JsonObject::new()))
        })
        .unwrap_err();
        assert_eq!(err.code, "restore/not-durable");
        assert!(
            inspect_intent(&control).unwrap().blocks_fresh_restore(),
            "a failed barrier leaves an interrupted restore, never complete"
        );
        let _ = std::fs::remove_dir_all(&control);
    }

    /// H132: the real barrier syncs on this platform's backend.
    #[test]
    fn the_tree_barrier_syncs_the_written_tree() {
        let root = scratch("barrier");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a.txt"), b"a").unwrap();
        let rooted = checkpoint_fs::PlatformRootedDir::open(&root).unwrap();
        let before = tree_durability_barriers();
        make_tree_durable(&rooted, &["sub/a.txt".to_string(), "b.txt".to_string()]).unwrap();
        assert!(tree_durability_barriers() > before);
        if checkpoint_fs::FILESYSTEM_SYNC_AVAILABLE {
            assert!(rooted.sync_filesystem().unwrap(), "syncfs ran");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

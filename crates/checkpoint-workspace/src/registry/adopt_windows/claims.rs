//! Who else has a claim to the folder, asked under the store's lock.

use super::super::adopt::leads_to;
use super::*;

impl Admitted {
    /// Under the store's lock: the folder is the one that was looked at, its
    /// path is its own, and it belongs to no other workspace, whatever its
    /// marker or a recorded path says. (A workspace that is ready at this very
    /// path is this one.) The folder is handed on as it was opened here.
    pub(in crate::registry) fn unclaimed(
        &self,
        registry: &Registry,
        listing: &Listing,
        tree: &Path,
        store: &Path,
    ) -> Result<HeldTree, CheckpointError> {
        let dir = PlatformRootedDir::open(tree)?;
        // A link to the folder, put in its place, leads to the same one.
        if dir.identity() != self.identity || !same_path(&dir.real_path()?, tree) {
            return Err(no(
                "ws/busy",
                tree,
                format!(
                    "{} was moved, or replaced by another folder, while it was looked at",
                    tree.display()
                ),
            ));
        }
        let was = dir.read_file_bounded(MARKER_FILE, MARKER_BUDGET)?;
        let marker = was.as_deref().and_then(Marker::parse);
        let mut known = false;
        for record in listing.records.iter().filter(|r| !is_history(&r.state)) {
            let marked = marker.as_ref().is_some_and(|m| names(record, m));
            known |= marked;
            claims(record, marked, tree, self.identity, registry.store())?;
        }
        let already = listing.records.iter().any(|record| {
            record.state == STATE_READY
                && same_path(Path::new(&record.path), tree)
                && marker.as_ref().is_some_and(|m| names(record, m))
        });
        if let Some(damaged) = listing.damaged.first().filter(|_| !already) {
            let file = damaged.file.split('/');
            let file = file.fold(registry.store().to_path_buf(), |at, name| at.join(name));
            return Err(no(
                "ws/cannot-tell",
                tree,
                format!(
                    "a workspace record cannot be read ({}: {}), and it may be of {}, or of a \
                     folder in it or above it. Put the file back as it was, or move it out of \
                     that folder if its workspace is gone for good; then adopt again",
                    file.display(),
                    damaged.reason,
                    tree.display()
                ),
            ));
        }
        let theirs = marker.filter(|_| !known);
        if let Some(marker) = &theirs {
            of_another_store(marker, was.as_deref().unwrap_or_default(), tree, store)?;
        }
        Ok(HeldTree {
            dir,
            held: Held::new(tree, store, was, theirs),
        })
    }
}

/// Is `marker` one that the workspace `record` gave its tree, or a tree that
/// is to become its own when what is under way is done?
fn names(record: &Record, marker: &Marker) -> bool {
    let is = |id: &str, nonce: &str| marker.workspace_id == id && marker.marker_nonce == nonce;
    let id = &record.workspace_id;
    let restoring = record.restore.as_ref().filter(|op| op.in_progress());
    let recycling = record
        .recycle
        .as_ref()
        .filter(|_| record.state == STATE_RECYCLING);
    is(id, &record.marker_nonce)
        || restoring.is_some_and(|op| is(id, &op.marker_nonce))
        || recycling.is_some_and(|op| is(&op.into_id, &op.marker_nonce))
        || (record.state == STATE_CREATING && marker.workspace_id == *id)
}

/// Where `path` leads now, through every link and short name on the way to it,
/// also when nothing is there any more.
pub(crate) fn resolved(path: &Path) -> PathBuf {
    let stands = path
        .ancestors()
        .find_map(|at| Some((at, real_path(at).ok()?)));
    match stands {
        Some((at, real)) => match path.strip_prefix(at) {
            Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
            _ => real,
        },
        None => path.to_path_buf(),
    }
}

/// Does the workspace `record` have a claim to `tree`, or to a part of it?
/// `marked`: the tree's marker names it. A folder above its tree may have been
/// moved, with a link left in its place, so its path is compared as it is
/// recorded and as it leads.
fn claims(
    record: &Record,
    marked: bool,
    tree: &Path,
    identity: HandleIdentity,
    store: &Path,
) -> Result<(), CheckpointError> {
    let at = Path::new(&record.path);
    let shown = tree.display();
    let name = &record.name;
    let real = resolved(at);
    let here = same_path(at, tree) || same_path(&real, tree) || leads_to(at, identity);
    let ready = record.state == STATE_READY;
    if ready && here {
        // `adopt_locked` goes on with it.
        return Ok(());
    }
    if ready && marked {
        // Its tree, moved here, or a copy. Both may still hold another tree of
        // it, or lie in one: what follows is asked of them too.
        moved_or_copied(record, tree)?;
    } else if marked || here {
        return match record.state.as_str() {
            STATE_QUARANTINED => Err(quarantine_pending(store, record)),
            STATE_HELD => Err(no(
                "ws/stale-held",
                tree,
                format!(
                    "{shown} belongs to the workspace {name}, whose tree a stale reclaim holds; \
                     {} returns it",
                    advice::move_back_command(store, advice::selector(record))
                ),
            )),
            STATE_RECLAIMING => Err(reclaiming(store, record, tree, "is the tree of")),
            STATE_CREATING => Err(no(
                "ws/creating",
                tree,
                format!(
                    "{shown} belongs to the workspace {name}, which a `ws new` that was stopped \
                     is creating: {}",
                    advice::unfinished_new(store, record)
                ),
            )),
            STATE_RESTORING => Err(being_restored(store, record, tree)),
            STATE_PRESERVED => Err(super::adopt::preserved(record)),
            state => {
                let (code, why) = advice::recycled(store, record).unwrap_or_else(|| {
                    ("ws/not-ready", format!("the workspace {name} is {state}"))
                });
                Err(no(code, tree, format!("{shown}: {why}")))
            }
        };
    }
    // A workspace that is gone has nothing here. (Its marker is not asked
    // for: a program may have it open.)
    let gone = |at: &Path| {
        std::fs::metadata(at).is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    };
    if ready && gone(at) {
        return Ok(());
    }
    let restoring = record.restore.as_ref().filter(|op| op.in_progress());
    let target = restoring.map(|op| PathBuf::from(&op.target));
    let target: Vec<PathBuf> = target
        .into_iter()
        .flat_map(|at| [resolved(&at), at])
        .collect();
    if target.iter().any(|at| same_path(at, tree)) {
        return Err(being_restored(store, record, tree));
    }
    for place in [at, &real]
        .into_iter()
        .chain(target.iter().map(PathBuf::as_path))
    {
        if path_within(place, tree) {
            return Err(no(
                "ws/contains-workspace",
                tree,
                format!(
                    "the workspace {name} ({}) is inside {shown}: a reclaim would delete it too",
                    place.display()
                ),
            ));
        }
        if path_within(tree, place) && record.state == STATE_RECLAIMING {
            return Err(reclaiming(store, record, tree, "is inside the tree of"));
        }
        if path_within(tree, place) {
            return Err(no(
                "ws/inside-workspace",
                tree,
                format!(
                    "{shown} is inside the workspace {name} ({}), which holds and saves it already",
                    place.display()
                ),
            ));
        }
    }
    Ok(())
}

fn reclaiming(store: &Path, record: &Record, tree: &Path, is: &str) -> CheckpointError {
    no(
        "ws/reclaiming",
        tree,
        format!(
            "{} {is} the workspace {}, which is being reclaimed; {}",
            tree.display(),
            record.name,
            super::super::adopt::goes_on(store, record)
        ),
    )
}

fn being_restored(store: &Path, record: &Record, tree: &Path) -> CheckpointError {
    no(
        "ws/restoring",
        tree,
        format!(
            "{}: the workspace {} is being restored; {}",
            tree.display(),
            record.name,
            advice::unfinished_restore(store, record)
        ),
    )
}

/// The marker names a ready workspace with another path: the tree was moved
/// here when that path is gone, and copied when the workspace still stands.
/// When neither can be told, nothing is.
fn moved_or_copied(record: &Record, tree: &Path) -> Result<(), CheckpointError> {
    let live = liveness(record);
    let why = match (&live.path, &live.marker) {
        (PathState::Unreadable(why), _) | (_, MarkerState::Unreadable(why)) => why,
        _ => return Ok(()),
    };
    Err(no(
        "ws/cannot-tell",
        tree,
        format!(
            "{} has the marker of the workspace {}, and whether that still stands at {} cannot \
             be told ({why})",
            tree.display(),
            record.name,
            record.path
        ),
    ))
}

/// A marker that no record of this store is for. Written by an adopt that was
/// killed before its record, it is nobody's. Another store's workspace is not
/// to be taken from it.
pub(super) fn of_another_store(
    marker: &Marker,
    bytes: &[u8],
    tree: &Path,
    store: &Path,
) -> Result<(), CheckpointError> {
    let named = parse_json_bytes(bytes).ok().and_then(|value| {
        let store = value.as_object()?.get("store")?.as_str()?;
        Some(PathBuf::from(store))
    });
    let shown = tree.display();
    let remove = advice::remove_file(&tree.join(MARKER_FILE).to_string_lossy());
    let remove = advice::code(&remove);
    let gone = |why: String| {
        no(
            "ws/other-store",
            tree,
            format!(
                "{shown} is marked as the workspace {} of another store, {why}. If that store is \
                 gone for good, remove the marker ({remove}) and adopt the folder again",
                marker.workspace_id
            ),
        )
    };
    let Some(other) = named.filter(|other| other.is_absolute()) else {
        return Err(gone("which the marker does not name".to_string()));
    };
    // As on the other systems: not there is not the same as not to be told.
    match Registry::open(store).ask(&other, &marker.workspace_id) {
        owner::Named::This => return Ok(()),
        owner::Named::Unknown(why) => {
            return Err(owner::unknown_tree(
                marker,
                tree,
                &tree.join(MARKER_FILE),
                &other,
                &why,
            ))
        }
        _ => {}
    }
    let asked = other.clone();
    let looked = owner::in_time(move || {
        let real = real_path(&asked).map_err(|err| err.to_string())?;
        let listing = Registry::open(&real).list().map_err(|err| err.message)?;
        Ok((real, listing))
    });
    let Some(looked) = looked else {
        let why = "it did not answer in time";
        return Err(owner::unknown_tree(
            marker,
            tree,
            &tree.join(MARKER_FILE),
            &other,
            why,
        ));
    };
    let (real, listing) = looked.map_err(|err: String| {
        gone(format!("{}, which cannot be read ({err})", other.display()))
    })?;
    // Also one that an unfinished restore there gave its tree.
    let mut live = listing.records.iter().filter(|r| !is_history(&r.state));
    let record = live.find(|r| names(r, marker));
    let its_own = |r: &Record| r.marker_nonce == marker.marker_nonce;
    let stands = |r: &Record| {
        let r = r.clone();
        owner::in_time(move || liveness(&r).is_ok()) == Some(true)
    };
    match record {
        None if listing.damaged.is_empty() => Ok(()),
        None => Err(gone(format!(
            "{}, whose registry has a record that cannot be read",
            real.display()
        ))),
        // The folder is a copy of it, which the workspace does not need.
        Some(record)
            if its_own(record) && stands(record) && !same_path(Path::new(&record.path), tree) =>
        {
            Ok(())
        }
        Some(record) => Err(no(
            "ws/other-store",
            tree,
            format!(
                "{shown} is the workspace {} of another store, {}{}",
                record.name,
                real.display(),
                if record.state == STATE_RESTORING {
                    format!(
                        ", where it is being restored: {}",
                        advice::unfinished_restore(&real, record)
                    )
                } else {
                    String::new()
                }
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HERE: &str = r"Z:\w\alpha";

    fn record(state: &str, path: &str) -> Record {
        Record {
            workspace_id: "ws-00ff".into(),
            name: "alpha".into(),
            path: path.into(),
            project_id: None,
            base_checkpoint: None,
            base_vcs_rev: None,
            policy_hash: None,
            backend: BACKEND_ADOPTED.into(),
            state: state.into(),
            created_at: "2026-12-06T00:00:00.000Z".into(),
            last_seen_at: "2026-12-06T00:00:00.000Z".into(),
            rescue_head: None,
            released_at: None,
            worktree: None,
            session: None,
            marker_nonce: "own".into(),
            reclaim: None,
            restore: None,
            create: None,
            recycle: None,
            recycled_from: None,
            store: None,
        }
    }

    fn restore(phase: &str, target: &str) -> RestoreInfo {
        RestoreInfo {
            op: "op".into(),
            phase: phase.into(),
            target: target.into(),
            name: "alpha".into(),
            checkpoint: String::new(),
            checkpoints: Vec::new(),
            from_reclaim: None,
            marker_nonce: "restored".into(),
            staging: Vec::new(),
            staging_left: Vec::new(),
            tree_identity: None,
            git_temp: None,
            reclaim_op: None,
            started_at: String::new(),
            restored_at: None,
            git: None,
            note: None,
            register: None,
        }
    }

    /// No folder of these names is there: the records alone are judged.
    fn claim(record: &Record, tree: &str) -> Result<(), &'static str> {
        let nobody = HandleIdentity {
            device: 1,
            inode: 1,
        };
        claims(record, false, Path::new(tree), nobody, Path::new(r"Z:\s")).map_err(|err| err.code)
    }

    /// Where a restore put a tree once is nobody's place any more; where one is
    /// putting it now is that restore's, and so is what is around it.
    #[test]
    fn only_a_restore_under_way_has_a_claim_to_its_target() {
        let mut moved = record(STATE_READY, r"Z:\elsewhere\alpha");
        for phase in [RESTORE_DONE, RESTORE_ABANDONED] {
            moved.restore = Some(restore(phase, HERE));
            for state in [STATE_READY, STATE_RECLAIMING] {
                moved.state = state.into();
                for tree in [HERE, r"Z:\w", r"Z:\w\alpha\src"] {
                    assert_eq!(claim(&moved, tree), Ok(()), "{phase} {state} {tree}");
                }
            }
        }
        let mut busy = record(STATE_RESTORING, r"Z:\elsewhere\alpha");
        for phase in [RESTORE_INTENT, RESTORE_PLACED] {
            busy.restore = Some(restore(phase, HERE));
            assert_eq!(claim(&busy, HERE), Err("ws/restoring"), "{phase}");
            assert_eq!(claim(&busy, r"Z:\W"), Err("ws/contains-workspace"));
            assert_eq!(claim(&busy, r"Z:\w\alpha\src"), Err("ws/inside-workspace"));
        }
    }

    /// The marker that an unfinished step gave the tree, or will, is its
    /// workspace's.
    #[test]
    fn a_marker_of_a_step_that_is_under_way_is_known() {
        let marker = |id: &str, nonce: &str| Marker {
            workspace_id: id.into(),
            marker_nonce: nonce.into(),
        };
        let mut one = record(STATE_READY, HERE);
        assert!(names(&one, &marker("ws-00ff", "own")));
        assert!(!names(&one, &marker("ws-00ff", "restored")));
        assert!(!names(&one, &marker("ws-00aa", "own")));
        one.restore = Some(restore(RESTORE_DONE, HERE));
        assert!(!names(&one, &marker("ws-00ff", "restored")));
        one.restore = Some(restore(RESTORE_STAGED, HERE));
        assert!(names(&one, &marker("ws-00ff", "restored")));
        // Its record takes a nonce of its own only when it is done.
        let creating = record(STATE_CREATING, HERE);
        assert!(names(&creating, &marker("ws-00ff", "any")));

        let mut old = record(STATE_RECYCLING, HERE);
        old.recycle = Some(RecycleInfo {
            op: "op".into(),
            phase: RECYCLE_PLACING.into(),
            into_id: "ws-00aa".into(),
            into_name: "beta".into(),
            rev: String::new(),
            commit: String::new(),
            checkpoint: String::new(),
            branch: None,
            new_branch: false,
            common_dir: String::new(),
            staging: String::new(),
            marker_nonce: "recycled".into(),
            rescue_checkpoints: Vec::new(),
            saved_files: 0,
            saved_bytes: 0,
            ignore_digest: String::new(),
            git: None,
            dir_identity: String::new(),
            parent_identity: None,
            started_at: String::new(),
            finished_at: None,
            removed: 0,
            written: 0,
            kept: 0,
            note: None,
            umask: None,
            git_step: None,
            no_sync: false,
            rewritten: Vec::new(),
        });
        assert!(names(&old, &marker("ws-00aa", "recycled")));
        assert!(!names(&old, &marker("ws-00aa", "own")));
        old.state = STATE_READY.into();
        assert!(!names(&old, &marker("ws-00aa", "recycled")));
    }
}

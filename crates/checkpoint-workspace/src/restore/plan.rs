//! Planning `ws restore`: the rescue, the target and what stands there.

use super::*;

/// Look at `record` and say what restoring it would do. Reads the store
/// (every object of the rescue is read back and re-hashed) and the disk;
/// writes nothing.
pub fn plan(
    registry: &Registry,
    record: Record,
    options: &RestoreOptions,
) -> Result<RestorePlan, CheckpointError> {
    if record.backend == "broker-linked-prototype" {
        return Err(fail(
            "ws/vcs-unsupported",
            "this workspace belongs to the explicit linked broker prototype",
            &record,
        ));
    }
    registry.refuse_unless_ours(&record)?;
    let resume =
        match record.state.as_str() {
            STATE_RECLAIMED | crate::registry::STATE_RECYCLED => None,
            STATE_RESTORING => match record.restore.clone().filter(RestoreInfo::in_progress) {
                Some(op) => Some(op),
                None => {
                    return Err(fail(
                        "ws/restore-record-damaged",
                        format!(
                            "{} says it is being restored but its record names no operation (a \
                             ckpt that predates `ws restore` rewrote it); {} puts it back to \
                             reclaimed with its rescue",
                            record.name,
                            advice::restore_command(registry.store(), &record, &["--abandon"])
                        ),
                        &record,
                    ))
                }
            },
            STATE_QUARANTINED | STATE_HELD => return Err(quarantined(registry.store(), &record)),
            // Once it deletes, only the end of the reclaim is left.
            STATE_RECLAIMING
                if record
                    .reclaim
                    .as_ref()
                    .is_some_and(|i| i.due_at.is_some() && !i.delete_started) =>
            {
                return Err(quarantined(registry.store(), &record))
            }
            STATE_RECLAIMING => {
                return Err(fail(
                    "ws/restore-reclaim-unfinished",
                    format!(
                        "the reclaim of {} has not finished; {} finishes or reports it, then it \
                         can be restored",
                        record.name,
                        advice::named_command(registry.store(), advice::selector(&record), "--yes")
                    ),
                    &record,
                ))
            }
            STATE_READY => {
                return Err(fail(
                    "ws/restore-not-reclaimed",
                    format!(
                        "{} is not reclaimed: it is a ready workspace at {}. There is nothing to \
                     restore",
                        record.name, record.path
                    ),
                    &record,
                ))
            }
            STATE_DAMAGED => {
                let files = checkpoint_reconcile::restore_command::preview_in_store_empty_dir(
                    registry.store(),
                    record.rescue_head.as_deref().unwrap_or("<head>"),
                );
                return Err(fail(
                    "ws/reclaim-damaged",
                    format!(
                    "the reclaim of {} ended with its rescue not whole ({}); it is not restored \
                     from here. Look first: {files}",
                    record.name,
                    record
                        .reclaim
                        .as_ref()
                        .and_then(|i| i.note.as_deref())
                        .unwrap_or("no detail was recorded")
                ),
                    &record,
                ));
            }
            STATE_PRESERVED => return Err(fail(
                "ws/preserved",
                "this workspace is preserved with retained artifacts; it is not restored in place",
                &record,
            )),
            crate::registry::STATE_REMOVED => {
                let gone = advice::and_if_removed(registry.store(), &record);
                return Err(fail(
                    "ws/removed",
                    format!(
                        "{} was not reclaimed by ckpt, but removed{gone}",
                        record.name
                    ),
                    &record,
                ));
            }
            other => {
                return Err(fail(
                    "ws/restore-not-reclaimed",
                    format!("{} is {other}; there is nothing to restore", record.name),
                    &record,
                ))
            }
        };

    // A recycle that has not readied the workspace it made: finish it first
    // (its `--continue` reads this record).
    if let (crate::registry::STATE_RECYCLED, Some(recycle)) =
        (record.state.as_str(), &record.recycle)
    {
        if registry.list()?.records.iter().any(|r| {
            r.workspace_id == recycle.into_id && r.state == crate::registry::STATE_CREATING
        }) {
            return Err(fail(
                "ws/recycle-unfinished",
                format!(
                    "the recycle of {} into `{}` has not finished; {} finishes it, then this \
                     restore can run",
                    record.name,
                    recycle.into_name,
                    advice::new_command(registry.store(), &recycle.into_name, "--continue")
                ),
                &record,
            ));
        }
    }
    let store = registry.store().to_path_buf();
    let mut blockers: Vec<Blocker> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    let info = record.reclaim.as_ref();
    // ---- the target ---------------------------------------------------
    // Every target is judged by where it REALLY leads: its parent resolved
    // (symlinks too), the name kept. The recorded path was canonical when it
    // was recorded; a symlink put in place of a directory on it since
    // (H139, review F2) would otherwise carry the tree somewhere else
    // (inside another workspace, into the store) under checks made on text.
    let asked = match (&options.to, &resume) {
        (Some(to), _) => Some(resolve_target(to)?),
        _ => None,
    };
    let recorded_target = match &resume {
        Some(op) => PathBuf::from(&op.target),
        None => PathBuf::from(&record.path),
    };
    let target = match &asked {
        Some(asked) => asked.clone(),
        None => real_path(&recorded_target),
    };
    // Spelled as the run before this one wrote it down: what that run made
    // names it so, and Git compares the text.
    #[cfg(windows)]
    let target = match &resume {
        Some(op) if checkpoint_fs::ntfs::same_path(&target, Path::new(&op.target)) => {
            PathBuf::from(&op.target)
        }
        _ => target,
    };
    let placed = match &resume {
        Some(op) => is_placed(Path::new(&op.target), &record.workspace_id, op)?,
        None => false,
    };
    if let (true, Some(op)) = (placed, &resume) {
        if !checkpoint_fs::ntfs::same_path(&target, Path::new(&op.target)) {
            blockers.push(Blocker::verdict(
                "ws/restore-path-differs",
                format!(
                    "an earlier run of this restore already placed the tree at {}; finish it \
                     without --to",
                    op.target
                ),
            ));
        }
    }
    // A registration under way is for one path, and its container is beside it.
    if let Some(op) = resume
        .as_ref()
        .filter(|op| !placed && op.register.is_some())
    {
        if !checkpoint_fs::ntfs::same_path(&target, Path::new(&op.target)) {
            blockers.push(Blocker::verdict(
                "ws/restore-path-differs",
                format!(
                    "an earlier run of this restore is putting the tree and its Git \
                     registration at {}; finish it without --to, or let go of it first with {}",
                    op.target,
                    advice::restore_command(&store, &record, &["--abandon"])
                ),
            ));
        }
    }
    if asked.is_none() && !placed {
        let to_command =
            advice::restore_to_command(&store, &record, &target.to_string_lossy(), "--dry-run");
        if !checkpoint_fs::ntfs::same_path(&target, &recorded_target) {
            blockers.push(Blocker::verdict(
                "ws/restore-parent-moved",
                format!(
                    "{} now leads to {} (a directory on the way was replaced, by a symbolic \
                     link or otherwise), so it is not the place the workspace was reclaimed \
                     from. Nothing was written. If that is where it belongs, say so: \
                     {to_command} (then --yes)",
                    recorded_target.display(),
                    target.display(),
                ),
            ));
        } else if let Some(want) = info.and_then(|i| i.parent_identity.as_deref()) {
            // The same real path, but maybe another directory: tooling that
            // empties and recreates `.worktrees/`, say (review N4). One that is
            // yours alone (and passes the parent rule below) is accepted, with
            // a note; any other refuses, with the exact command.
            let parent = target.parent().unwrap_or(Path::new("/"));
            let now = dir_identity(parent);
            let same = now.as_deref().is_some_and(|now| same_identity(want, now));
            if !same {
                if owned_by_me(parent) {
                    notes.push(format!(
                        "{} is not the directory the workspace was reclaimed from (it was \
                         made again since, at the same path); it is yours, so the workspace \
                         goes back into it",
                        parent.display()
                    ));
                } else {
                    blockers.push(Blocker::verdict(
                        "ws/restore-parent-moved",
                        format!(
                            "{} is not the directory the workspace was reclaimed from (it was \
                             replaced since) and it is not yours. Nothing was written. If that \
                             is where it belongs, say so: {to_command} (then --yes)",
                            parent.display()
                        ),
                    ));
                }
            }
        }
    }
    // A container whose placement began (its sentinel is there), or one
    // holding a tree after this operation recorded its placement (the placed
    // tree moved back into it), may hold what was public (R3.1): described,
    // never named for removal.
    let placed_once = resume
        .as_ref()
        .is_some_and(|op| crate::register::evidence::may_have_been_public(&op.phase, false));
    let mut leftovers: Vec<String> = Vec::new();
    for path in resume
        .iter()
        .chain(record.restore.iter())
        .flat_map(|op| op.staging.iter().chain(&op.staging_left))
        .filter(|path| !crate::staging::gone(Path::new(path)))
        .collect::<std::collections::BTreeSet<&String>>()
    {
        let here = Path::new(path);
        let this_one = resume
            .as_ref()
            .is_some_and(|op| op.staging.contains(path) && attach::is_for(path, &op.target));
        match look(here, placed_once && this_one) {
            Left::Kept(why) => {
                notes.push(why);
                continue;
            }
            Left::Gone => continue,
            Left::Removable => {}
        }
        // (`Removable`: both can be looked at.)
        let sentinel = !crate::staging::gone(&here.join(crate::register::evidence::SENTINEL));
        if sentinel && crate::staging::gone(&here.join("tree")) {
            // The placement landed; the run that finishes clears it.
            continue;
        }
        leftovers.push(path.clone());
    }

    let name = match (&options.name, &resume) {
        (Some(name), _) => {
            crate::registry::validate_name(name)?;
            name.clone()
        }
        (None, Some(op)) => op.name.clone(),
        (None, None) => record.name.clone(),
    };

    // ---- the source ---------------------------------------------------
    let head = record.rescue_head.clone().ok_or_else(|| {
        fail(
            "ws/restore-no-rescue",
            format!(
                "{} has no rescue head recorded; there is nothing to restore from",
                record.name
            ),
            &record,
        )
    })?;
    let checkpoints: Vec<String> = match (&resume, info) {
        (Some(op), _) if !op.checkpoints.is_empty() => op.checkpoints.clone(),
        (Some(op), _) => vec![op.checkpoint.clone()],
        (None, Some(info)) => info.rescue_parts(),
        (None, None) => Vec::new(),
    };
    let Some(checkpoint) = checkpoints.last().cloned() else {
        return Err(fail(
            "ws/restore-no-rescue",
            format!(
                "the reclaim of {} recorded no rescue checkpoint; there is nothing to restore \
                 from",
                record.name
            ),
            &record,
        ));
    };
    let by_hand = |what: &str| {
        #[cfg(windows)]
        let said = windows::by_hand(&store, &head, what);
        #[cfg(not(windows))]
        let said = format!(
            "{what}. Nothing was written. Look at every checkpoint of the head with {}, and \
             restore each by hand into an empty directory with `ckpt \
             restore-files <checkpoint> --root <empty dir> --accept-different-root --dry-run` \
             (then --yes)",
            advice::log_command(&store, &head)
        );
        said
    };
    // A record from before the parts were recorded: its note was the only
    // account of a split, and a later note could replace it (review F1).
    let legacy = info.is_some_and(|i| i.rescue_checkpoints.is_empty()) && resume.is_none();
    if let Some(note) = info
        .and_then(|i| i.note.as_deref())
        .filter(|n| legacy && n.contains(crate::reclaim::SPLIT_RESCUE_NOTE))
    {
        blockers.push(Blocker::verdict(
            "ws/restore-split-rescue",
            by_hand(&format!(
                "the rescue of {} is split over two checkpoints ({note}) and its record \
                 predates the list of them, so restoring one would present half the tree as \
                 the whole",
                record.name
            )),
        ));
    }
    let reader = StoreReader::new(&store);
    match reader.resolve(Some(head.as_str())) {
        Ok(tip) if tip.id != checkpoint => notes.push(format!(
            "head {head} has moved on to {} since the reclaim; the reclaim's verified rescue \
             {} is restored",
            short(&tip.id),
            short(&checkpoint)
        )),
        Ok(_) => {}
        Err(err) => {
            return Err(fail(
                "ws/restore-no-rescue",
                format!(
                    "the rescue head {head} of {} cannot be read ({}); nothing to restore from",
                    record.name,
                    err.code_string()
                ),
                &record,
            ))
        }
    }

    let (mut objects_verified, mut bytes_verified) = (0, 0);
    if !placed {
        // Everything the rescue names is read back and re-hashed BEFORE
        // anything is written, by the reclaim's own verification.
        #[cfg(windows)]
        let _step = crate::reclaim::progress_step("reading every file of the rescue back");
        let mut done = HashSet::new();
        for part in &checkpoints {
            let proven = crate::reclaim::verify_objects(&store, part, &mut done)?;
            objects_verified += proven.objects;
            bytes_verified += proven.bytes;
        }
    }
    let manifest = match source_manifest(&reader, &checkpoints) {
        Ok(manifest) => manifest,
        Err(why) => {
            blockers.push(Blocker::verdict(
                "ws/restore-split-conflict",
                by_hand(&format!(
                    "the rescue's checkpoints cannot be combined into one tree: {why}"
                )),
            ));
            saved::load_manifest(&reader, &checkpoint).map_err(|why| {
                fail(
                    "ws/rescue-unverified",
                    format!("the rescue's manifest could not be read: {why}"),
                    &record,
                )
            })?
        }
    };
    let (files, bytes) = totals_of(&manifest);
    if checkpoints.len() > 1 {
        notes.push(format!(
            "the rescue is split over {} checkpoints ({}): files changed while its delete was \
             under way, so a later checkpoint saved what was left then. They are restored as \
             one tree, the later checkpoint winning where both hold a path. A file a writer \
             deleted (or renamed) between them comes back too (the old name beside the new): \
             look before you build on it",
            checkpoints.len(),
            checkpoints
                .iter()
                .map(|c| short(c))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // The record's tip is the checkpoint its delete was verified against: it
    // must be the last part, or the parts are not the rescue (review N1).
    if let Some(info) = info.filter(|i| resume.is_none() && !i.rescue_checkpoints.is_empty()) {
        if info.rescue_checkpoint.as_deref() != info.rescue_checkpoints.last().map(String::as_str) {
            blockers.push(Blocker::verdict(
                "ws/restore-rescue-mismatch",
                by_hand(&format!(
                    "the reclaim's rescue tip {} is not the last of its recorded parts ({}), so \
                     which checkpoints make the tree cannot be told",
                    info.rescue_checkpoint.as_deref().map_or("(none)", short),
                    info.rescue_checkpoints
                        .iter()
                        .map(|c| short(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            ));
        }
    }
    // The first part is the tree the reclaim verified whole: its counts are
    // the ones the reclaim recorded. Anything else is not that rescue. A
    // record from before the parts were listed kept its intent-time counts
    // even when the tip legitimately moved before anything was deleted
    // (review N3): there, only FEWER files than recorded refuses (the half
    // of a split looks like that); more, or other bytes, is a caution.
    if let (Some(info), Some(first)) = (info.filter(|_| resume.is_none()), checkpoints.first()) {
        let held = crate::reclaim::manifest_totals(&store, first);
        let recorded = (info.saved_files, info.saved_bytes);
        let legacy_ok = legacy && held.is_some_and(|(files, _)| files >= recorded.0);
        if held != Some(recorded) {
            let what = format!(
                "checkpoint {} holds {}, but the reclaim recorded saving {} file(s), {} byte(s)",
                short(first),
                held.map_or("nothing readable".to_string(), |(f, b)| format!(
                    "{f} file(s), {b} byte(s)"
                )),
                recorded.0,
                recorded.1
            );
            if legacy_ok {
                notes.push(format!(
                    "{what}; the record predates the list of rescue parts, and a tree that \
                     changed between its rescue and its move explains that. Look at the plan \
                     before --yes ({} lists the head's checkpoints)",
                    advice::log_command(&store, &head)
                ));
            } else {
                blockers.push(Blocker::verdict(
                    "ws/restore-rescue-mismatch",
                    by_hand(&format!(
                        "{what}, so it cannot be shown to be the whole rescue"
                    )),
                ));
            }
        }
    }

    // ---- where it goes ------------------------------------------------
    let mut state = TargetState::Placed;
    #[cfg(windows)]
    let mut admit = false;
    if !placed {
        match target.parent() {
            Some(parent) => {
                blockers.extend(parent_blocker(parent));
                #[cfg(windows)]
                {
                    admit = blockers.iter().all(|b| b.code != "ws/restore-no-parent");
                }
            }
            None => blockers.push(Blocker::verdict(
                "ws/restore-no-parent",
                format!("{} has no parent directory", target.display()),
            )),
        }
        match target_state(&store, &target, &record.workspace_id) {
            Ok(found) => state = found,
            Err(blocker) => {
                state = if blocker.cannot_tell {
                    TargetState::Unknown
                } else {
                    TargetState::Taken
                };
                blockers.push(blocker);
            }
        }
        if target.to_str().is_none() {
            blockers.push(Blocker::verdict(
                "ws/path-not-utf8",
                "the registry stores paths as UTF-8 text; this target is not",
            ));
        }
        if target
            .components()
            .any(|c| c.as_os_str() == crate::reclaim::TRASH_DIR)
        {
            blockers.push(Blocker::verdict(
                "ws/restore-inside-trash",
                format!(
                    "{} is inside a reclaim's trash area; a tree there is moved back or \
                     deleted with it. Restore it somewhere else with --to",
                    target.display()
                ),
            ));
        }
    }
    let fold = target
        .parent()
        .is_some_and(|p| checkpoint_fs::name_semantics_at(p).folds_boundaries());
    let store_real = real_path(&store);
    if within(&store_real, &target, fold) || within(&target, &store_real, fold) {
        blockers.push(Blocker::verdict(
            "ws/restore-inside-store",
            format!(
                "{} and the store {} overlap; a workspace never lives in its store or holds it",
                target.display(),
                store_real.display()
            ),
        ));
    }
    let listing = registry.list()?;
    #[cfg(windows)]
    blockers.extend(windows::damaged(registry, &listing, &target));
    // Judged again under the store lock when the restore claims the target
    // (`Run::claim`): this read took no lock.
    let allowed_outer = original_outer(&record, &target, asked.is_none() && resume.is_none());
    blockers.extend(claim_blockers(
        &listing,
        &record,
        &target,
        fold,
        allowed_outer,
        &mut notes,
    ));
    for other in listing
        .records
        .iter()
        .filter(|r| r.workspace_id != record.workspace_id && !crate::registry::is_history(&r.state))
    {
        if other.name == name {
            blockers.push(Blocker::verdict(
                "ws/restore-name-taken",
                format!(
                    "another workspace ({}, {}) is now named `{name}`; restore under another \
                     name with --name",
                    other.workspace_id, other.state
                ),
            ));
        }
    }

    // ---- a session ----------------------------------------------------
    if let Some(session) = &record.session {
        use crate::session::{session_state, ScopeState};
        match session_state(session) {
            ScopeState::Running { processes } => blockers.push(Blocker::verdict(
                "ws/session-active",
                format!(
                    "{}'s `ws run` session is still running ({}); a restore under a running \
                     agent would hand it a tree mid-write. Stop it, then restore",
                    record.name,
                    crate::session::processes_in(processes, &session.unit)
                ),
            )),
            ScopeState::CannotTell(why) => blockers.push(Blocker::cannot_tell(
                "ws/cannot-tell",
                format!(
                    "whether {}'s `ws run` session ({}) ended cannot be told: {why}",
                    record.name, session.unit
                ),
            )),
            ScopeState::Ended => notes.push(format!(
                "its `ws run` session ({}) has ended; the restored workspace has none",
                session.unit
            )),
        }
    }

    let recorded_git = record.reclaim.as_ref().and_then(|i| i.git.as_ref());
    // A restore that was publishing its registration is taken up as it
    // stands (its own registration may hold the branch now): the checks
    // of the plan would read it as "checked out elsewhere".
    let attaching = resume.as_ref().is_some_and(is_attaching);
    // `--files-only` is a promise not to ask git anything; an operation
    // that already built a registration is let go of first, by the state
    // table's own rules (finding 6).
    if options.files_only && resume.as_ref().is_some_and(|op| op.register.is_some()) {
        return Err(fail(
            "ws/restore-files-only-in-flight",
            format!(
                "an earlier run of this restore was putting git back (it built a worktree \
                 registration), so `--files-only` cannot take it up as it stands. Nothing was \
                 changed: {} lets go of it (by the same rules as always), then {} restores the \
                 files without git",
                advice::restore_command(&store, &record, &["--abandon"]),
                advice::restore_command(&store, &record, &["--files-only", "--yes"])
            ),
            &record,
        ));
    }
    let git = match attaching.then(|| git::resume_plan(recorded_git)).flatten() {
        Some(resumed) => resumed,
        None => {
            // Its tree stands at the target, and no registration was begun: the
            // run that placed it restored the files alone. It is finished as it
            // began, with nothing asked of Git: also when Git could take it
            // now, and when the repository cannot answer.
            let alone = placed && resume.as_ref().is_some_and(|op| op.register.is_none());
            let mut planned = git::plan(
                recorded_git,
                record.reclaim.as_ref().and_then(|i| i.vcs_cleanup.as_ref()),
                &target,
                options.files_only || alone,
            )?;
            if let (true, false, git::GitPlan::FilesOnly { layout, reason, .. }) =
                (alone, options.files_only, &mut planned)
            {
                if *layout == "linked_worktree" {
                    *reason = "the run that placed the files restored them without git, and this \
                               one finishes it; ckpt asked git nothing"
                        .to_string();
                }
            }
            planned
        }
    };
    #[cfg(windows)]
    if admit {
        let was_here = checkpoint_fs::ntfs::same_path(&target, Path::new(&record.path));
        let has_git = matches!(git, git::GitPlan::Attach(_));
        blockers.extend(windows::place(&store, &target, was_here, has_git));
        blockers.extend(windows::contents(
            &manifest,
            &target,
            (&store, &head),
            &mut notes,
        ));
    }
    let op = match &resume {
        Some(op) => op.op.clone(),
        None => new_hex(8)?,
    };
    Ok(RestorePlan {
        record,
        resume,
        op,
        target,
        name,
        head,
        checkpoint,
        checkpoints,
        files,
        bytes,
        objects_verified,
        bytes_verified,
        target_state: state,
        git,
        leftovers,
        notes,
        blockers,
    })
}

/// Git may know of the registration that `op` was publishing.
fn is_attaching(op: &RestoreInfo) -> bool {
    use crate::registry::{PHASE_PLACED, PHASE_PLACING, PHASE_REGISTERING};
    let phase = op.phase.as_str();
    op.register.is_some() && [PHASE_REGISTERING, PHASE_PLACING, PHASE_PLACED].contains(&phase)
}

/// The one nesting allowed (review F6): a tree restored to its own recorded
/// path, with no `--to` and no earlier run, may go back inside the workspace
/// it lay in when it was reclaimed. That workspace's id, if so.
pub(super) fn original_outer<'r>(
    record: &'r Record,
    target: &Path,
    own_path: bool,
) -> Option<&'r str> {
    if !own_path || !checkpoint_fs::ntfs::same_path(target, Path::new(&record.path)) {
        return None;
    }
    record.reclaim.as_ref()?.inside_workspace.as_deref()
}

/// What `target` would collide with among the places other live records
/// hold ([`claims_of`]): one of them (`ws/restore-path-claimed`), inside one
/// (`ws/restore-inside-workspace`; `allowed_outer`'s path only adds a note),
/// or holding one (`ws/restore-contains-workspace`).
pub(super) fn claim_blockers(
    listing: &crate::registry::Listing,
    record: &Record,
    target: &Path,
    fold: bool,
    allowed_outer: Option<&str>,
    notes: &mut Vec<String>,
) -> Vec<Blocker> {
    let mut blockers = Vec::new();
    for other in listing
        .records
        .iter()
        .filter(|r| r.workspace_id != record.workspace_id && !crate::registry::is_history(&r.state))
    {
        for (claimed, what) in claims_of(other) {
            let (code, how) = if same_path(&claimed, target, fold) {
                ("ws/restore-path-claimed", "is")
            } else if within(target, &claimed, fold) {
                if what == "the path" && allowed_outer == Some(other.workspace_id.as_str()) {
                    notes.push(format!(
                        "it goes back inside workspace {} ({}), where it was when it was \
                         reclaimed; that workspace's reclaim refuses while it is there",
                        other.name, other.workspace_id
                    ));
                    continue;
                }
                ("ws/restore-inside-workspace", "lies inside")
            } else if within(&claimed, target, fold) {
                ("ws/restore-contains-workspace", "would hold")
            } else {
                continue;
            };
            blockers.push(Blocker::verdict(
                code,
                format!(
                    "{} {how} {what} of the {} workspace {} ({}): a workspace inside another \
                     is saved by the outer one and blocks its reclaim, and a tree in a trash \
                     area goes wherever that tree goes. Restore it somewhere else with --to",
                    target.display(),
                    other.state,
                    other.name,
                    other.workspace_id
                ),
            ));
        }
    }
    blockers
}

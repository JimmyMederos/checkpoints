//! `ws adopt`: an existing working tree becomes a workspace.

use super::*;

use checkpoint_fs::ntfs::{path_within, real_path, same_path};

use super::ops::same_place;
use crate::reclaim::{advice, purge_not_begun};

/// The folder to adopt, open from the last look at it to its record.
pub(super) struct HeldTree {
    pub(super) dir: PlatformRootedDir,
    #[cfg(windows)]
    pub(super) held: adopt_windows::Held,
}

#[cfg(not(windows))]
impl HeldTree {
    fn marker(&self) -> Result<MarkerRead, CheckpointError> {
        read_marker(&self.dir)
    }

    fn mark(&mut self, bytes: &[u8]) -> Result<(), CheckpointError> {
        self.dir
            .durable_write(MARKER_FILE, bytes, PublishOptions::DURABLE)
            .map(drop)
    }
}

#[cfg(windows)]
impl HeldTree {
    fn marker(&self) -> Result<MarkerRead, CheckpointError> {
        Ok(self.held.marker())
    }

    fn mark(&mut self, bytes: &[u8]) -> Result<(), CheckpointError> {
        adopt_windows::mark(self, bytes)
    }
}

/// A preserved workspace's tree is not adopted again.
pub(super) fn preserved(record: &Record) -> CheckpointError {
    refusal(
        "ws/preserved",
        "this workspace is preserved with retained artifacts; recover into a fresh workspace instead of re-adopting its identity",
        detail([("workspace_id", JsonValue::from(record.workspace_id.as_str()))]),
    )
}

/// The folder is registered as `here`, and the marker in it is the one of
/// another workspace of this store: somebody moved or copied that one's tree
/// over this one's. Writing the marker of `here` would make a reclaim of it
/// take the other's files.
fn no_other_workspaces_marker(
    listing: &Listing,
    here: &Record,
    marker: &MarkerRead,
    tree: &str,
) -> Result<(), CheckpointError> {
    let MarkerRead::Valid(marker) = marker else {
        return Ok(());
    };
    let other = listing.records.iter().find(|r| {
        r.workspace_id != here.workspace_id
            && !is_history(&r.state)
            && r.workspace_id == marker.workspace_id
            && r.marker_nonce == marker.marker_nonce
    });
    let Some(other) = other else {
        return Ok(());
    };
    Err(refusal(
        "ws/marker-of-another",
        format!(
            "{tree} is registered as the workspace {} ({}), but its marker is the one of {} ({}), \
             registered at {}. If the files are those of {}, move the folder back there, or to a \
             new path and adopt it there. If they are those of {}, remove {} and adopt the folder \
             again. Nothing was changed",
            here.name,
            here.workspace_id,
            other.name,
            other.workspace_id,
            other.path,
            other.name,
            here.name,
            Path::new(tree).join(MARKER_FILE).display()
        ),
        detail([
            ("path", JsonValue::from(tree)),
            ("workspace_id", JsonValue::from(here.workspace_id.as_str())),
            ("marker_of", JsonValue::from(other.workspace_id.as_str())),
        ]),
    ))
}

/// The marker in the folder `tree` names the workspace `old`, whose own folder
/// has lost it, and `old`'s folder is still there, inside `tree`: the marker is
/// a copy, or was moved up. To follow it would make all of `tree` that
/// workspace, and a reclaim of it would delete what was never its.
fn does_not_hold_it(old: &Record, tree: &str) -> Result<(), CheckpointError> {
    let Ok(was) = real_path(Path::new(&old.path)) else {
        return Ok(());
    };
    let tree = Path::new(tree);
    if same_path(&was, tree) || !path_within(&was, tree) {
        return Ok(());
    }
    Err(refusal(
        "ws/contains-workspace",
        format!(
            "{} has the marker of the workspace {} ({}), whose own folder {} is still there, \
             inside it: a reclaim of the workspace would delete everything here. Adopt {} to \
             repair the workspace, or remove that folder if the workspace's files are here now. \
             Nothing was changed",
            tree.display(),
            old.name,
            old.workspace_id,
            old.path,
            old.path
        ),
        detail([
            ("path", JsonValue::from(tree.to_string_lossy().as_ref())),
            ("workspace_id", JsonValue::from(old.workspace_id.as_str())),
        ]),
    ))
}

/// How the reclaim of `record` that is under way is ended. `ws reclaim <name>
/// --yes` goes on with an ordinary one, and with the delete of a purge that was
/// already sure. A stale one that stopped earlier is continued as one
/// (`ws/quarantined` otherwise).
pub(super) fn goes_on(store: &Path, record: &Record) -> String {
    let deletes = |info: &ReclaimInfo| {
        info.due_at.is_none() || (info.phase == PHASE_DELETING && !purge_not_begun(info))
    };
    if record.reclaim.as_ref().is_none_or(deletes) {
        let finishes = advice::named_command(store, advice::selector(record), "--yes");
        format!("{finishes} finishes that")
    } else {
        format!(
            "{} continues that, every check repeated, and {} returns the workspace to ready",
            advice::sweep_command(store),
            advice::move_back_command(store, advice::selector(record))
        )
    }
}

/// The ready workspace whose registered path leads to the folder `tree` holds,
/// but is not its own path: a folder above it was moved, and a link left in its
/// place.
fn registered_by_another_path<'a>(
    listing: &'a Listing,
    tree: &PlatformRootedDir,
) -> Option<&'a Record> {
    let mut ready = listing.records.iter().filter(|r| r.state == STATE_READY);
    ready.find(|record| leads_to(Path::new(&record.path), tree.identity()))
}

/// Does `path` lead to the folder `folder`?
pub(super) fn leads_to(path: &Path, folder: checkpoint_fs::HandleIdentity) -> bool {
    PlatformRootedDir::open(path).is_ok_and(|dir| dir.identity() == folder)
}

#[cfg(target_os = "linux")]
impl Listing {
    /// The one live record selected at this path, or still no record there.
    pub fn matches_cleanup(&self, tree: &Path, expected: Option<&Record>) -> bool {
        let mut here = self
            .records
            .iter()
            .filter(|r| !is_history(&r.state) && same_path(Path::new(&r.path), tree));
        self.damaged.is_empty() && here.next() == expected && here.next().is_none()
    }
}

impl Registry {
    /// Register an existing working tree. See the module docs for what it
    /// writes; it never moves, renames or deletes anything.
    pub fn adopt(&self, request: AdoptRequest<'_>) -> Result<AdoptOutcome, CheckpointError> {
        self.adopt_with(request, true, |_, _| Ok(()))
    }

    /// [`Registry::adopt`] of a linked Git worktree that writes nothing into it.
    /// Git, or another program, can be deleting it just now, and would fail for
    /// a file that comes while it does.
    pub(crate) fn adopt_by_id(
        &self,
        request: AdoptRequest<'_>,
    ) -> Result<AdoptOutcome, CheckpointError> {
        self.adopt_with(request, false, |_, _| Ok(()))
    }

    /// An explicit cleanup handoff may only mark the selected, still
    /// unmarked worktree. Another adoption, a new session or an ownership
    /// change since the preview must stop it before the first write.
    #[cfg(target_os = "linux")]
    pub fn adopt_for_cleanup(
        &self,
        request: AdoptRequest<'_>,
        held: &PlatformRootedDir,
        common: &Path,
        expected: Option<&Record>,
    ) -> Result<AdoptOutcome, CheckpointError> {
        self.adopt_with(request, true, |listing, opened| {
            held.assert_path_binding(request.tree)?;
            if opened.identity() != held.identity()
                || !listing.matches_cleanup(request.tree, expected)
                || (expected.is_none() && registered_by_another_path(listing, held).is_some())
                || self.cleanup_ownership(request.tree, common, expected) != Ok(false)
            {
                return Err(refusal(
                    "ws/stale-changed",
                    "the worktree or its registration changed before handoff",
                    JsonObject::new(),
                ));
            }
            Ok(())
        })
    }

    fn adopt_with(
        &self,
        request: AdoptRequest<'_>,
        mark: bool,
        confirm: impl FnOnce(&Listing, &PlatformRootedDir) -> Result<(), CheckpointError>,
    ) -> Result<AdoptOutcome, CheckpointError> {
        if let Some(name) = request.name {
            validate_name(name)?;
        }
        let tree = canonical_tree(request.tree)?;
        let tree_text = tree
            .to_str()
            .ok_or_else(|| {
                refusal(
                    "ws/path-not-utf8",
                    "the registry stores paths as UTF-8 text; this path is not",
                    detail([("path", JsonValue::from(tree.to_string_lossy().as_ref()))]),
                )
            })?
            .to_owned();
        let meta = std::fs::metadata(&tree).map_err(|e| {
            refusal(
                "ws/path-unreadable",
                format!("cannot inspect {tree_text}: {e}"),
                detail([("path", JsonValue::from(tree_text.as_str()))]),
            )
        })?;
        if !meta.is_dir() {
            return Err(refusal(
                "ws/not-a-directory",
                format!("{tree_text} is not a directory"),
                detail([("path", JsonValue::from(tree_text.as_str()))]),
            ));
        }
        let store_real =
            checkpoint_fs::ntfs::real_path(&self.store).unwrap_or_else(|_| self.store.clone());
        if checkpoint_fs::ntfs::path_within(&tree, &store_real) {
            return Err(refusal(
                "ws/inside-store",
                "a store's own directory cannot be registered as a workspace",
                detail([
                    ("path", JsonValue::from(tree_text.as_str())),
                    (
                        "store",
                        JsonValue::from(store_real.to_string_lossy().as_ref()),
                    ),
                ]),
            ));
        }

        #[cfg(windows)]
        let admitted = adopt_windows::admit(request.tree, &tree, &store_real)?;
        #[cfg(windows)]
        checkpoint_format::seam::pause_point("ws-adopt:looked-before-lock");
        let outcome = self.locked("ws-adopt", || {
            let hold = |listing: &Listing| {
                #[cfg(windows)]
                let selected = admitted.unclaimed(self, listing, &tree, &store_real)?;
                #[cfg(not(windows))]
                let selected = HeldTree {
                    dir: PlatformRootedDir::open(&tree)?,
                };
                confirm(listing, &selected.dir)?;
                Ok(selected)
            };
            self.adopt_locked(&request, mark, hold, &tree_text, &store_real)
        })?;
        crash_point("ws-adopt:recorded-unexcluded");
        let git_excluded = mark.then(|| exclude_marker_from_git(&tree)).flatten();
        // Last: a stale reclaim can then show that nothing changed since.
        crate::activity::journal::note(self, &tree);
        #[cfg(windows)]
        let named_streams = Some(StreamsFound {
            entries: admitted.streams.entries,
            sample: admitted.streams.sample,
        });
        #[cfg(not(windows))]
        let named_streams = None;
        #[cfg(windows)]
        let changeable_by = Some(admitted.changeable_by);
        #[cfg(not(windows))]
        let changeable_by = None;
        Ok(AdoptOutcome {
            git_excluded,
            named_streams,
            changeable_by,
            ..outcome
        })
    }

    /// `hold` opens the tree, once the registry was read.
    fn adopt_locked(
        &self,
        request: &AdoptRequest<'_>,
        mark: bool,
        hold: impl FnOnce(&Listing) -> Result<HeldTree, CheckpointError>,
        tree_text: &str,
        store_real: &Path,
    ) -> Result<AdoptOutcome, CheckpointError> {
        let listing = self.list()?;
        let authority = PlatformRootedDir::open(&self.store)?;
        let mut tree = hold(&listing)?;
        let marker = tree.marker()?;
        let linked = worktree::linked(Path::new(tree_text))?;
        if !mark && linked.is_none() {
            return Err(refusal(
                "ws/no-such-worktree",
                format!("{tree_text} is no linked worktree of Git any more"),
                detail([("path", JsonValue::from(tree_text))]),
            ));
        }
        let named = match &marker {
            MarkerRead::Valid(_) => owner::marker_store(&tree.dir)?.and_then(|(_, store)| store),
            _ => None,
        };
        if let (MarkerRead::Valid(marker), Some(named)) = (&marker, &named) {
            let known = |r: &Record| r.workspace_id == marker.workspace_id;
            let known = listing.records.iter().any(known);
            self.refuse_anothers_tree(marker, named, tree_text, known)?;
        }
        // So does the id of a worktree, which has no marker perhaps.
        if let Some((store, theirs)) = worktree::by_id(Path::new(tree_text)) {
            self.refuse_anothers_tree(&Marker::of(&theirs), &store, tree_text, false)?;
        }
        if let Some(git) = &linked {
            self.refuse_untold(git, tree_text)?;
        }
        let outcome = |record: Record, kind: AdoptKind| AdoptOutcome {
            record,
            kind,
            git_excluded: None,
            named_streams: None,
            changeable_by: None,
        };

        let has_id_of = |r: &Record| {
            let id = linked.as_ref().and_then(|git| git.id.as_deref());
            id == Some(&r.workspace_id)
        };
        // One that was removed can come back, from a backup or with its disk. It goes
        // on as the same workspace, unless another one has its name by now.
        let is_back = |r: &Record| {
            let mut live = listing.records.iter().filter(|r| !is_history(&r.state));
            r.state == STATE_REMOVED && !live.any(|other| other.name == r.name)
        };
        let is_known = |r: &Record| has_id_of(r) && (r.state == STATE_READY || is_back(r));
        // Nobody is there to say that this project has one that cannot be told.
        let is_ours = |r: &Record| match mark {
            true => self.refuse_anothers(r),
            false => self.refuse_unless_ours(r),
        };
        let is_new = |r: &Record| !mark || linked.is_some() && worktree::had_id(r);
        if let Some(retained) = listing.records.iter().find(|record| {
            // Git makes a worktree at a path that is free: the preserved one is not
            // there any more, unless the tree says that it is that one.
            record.state == STATE_PRESERVED
                && (!is_new(record) && same_place(&record.path, tree_text)
                    || has_id_of(record)
                    || matches!(&marker, MarkerRead::Valid(m)
                        if m.workspace_id == record.workspace_id
                            && m.marker_nonce == record.marker_nonce))
        }) {
            return Err(preserved(retained));
        }

        // A path whose workspace is being reclaimed, or one inside it, is
        // not ours to adopt: its tree is (or is about to be) in the trash
        // area. (A reclaim that judged the tree before this record existed
        // refuses as its intent is written, under this same lock.)
        if let Some(busy) = listing.records.iter().find(|r| {
            r.state == STATE_RECLAIMING && path_within(Path::new(tree_text), Path::new(&r.path))
        }) {
            let inside = if same_place(&busy.path, tree_text) {
                String::new()
            } else {
                format!(" (inside {})", busy.path)
            };
            return Err(refusal(
                "ws/reclaiming",
                format!(
                    "{tree_text}{inside} is being reclaimed ({}); {}",
                    busy.workspace_id,
                    goes_on(&self.store, busy)
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // A path a restore is bringing a workspace back to belongs to that
        // restore: the tree there (or about to be) is that workspace's, with
        // a marker the record takes only when the restore finishes.
        if let Some(busy) = listing.records.iter().find(|r| {
            r.state == STATE_RESTORING
                && r.restore.as_ref().is_some_and(|op| {
                    same_place(&op.target, tree_text) || same_place(&r.path, tree_text)
                })
        }) {
            return Err(refusal(
                "ws/restoring",
                format!(
                    "{} is being restored there ({}); finish it with {}",
                    busy.name,
                    busy.workspace_id,
                    advice::restore_command(&self.store, busy, &["--yes"])
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // A path `ws new` is creating a workspace at belongs to that run.
        if let Some(busy) = listing.records.iter().find(|r| {
            r.state == STATE_CREATING
                && (same_place(&r.path, tree_text)
                    || matches!(&marker, MarkerRead::Valid(m) if m.workspace_id == r.workspace_id))
        }) {
            return Err(refusal(
                "ws/creating",
                format!(
                    "{} is being created there by `ckpt ws new` ({}); finish it with {}",
                    busy.name,
                    busy.workspace_id,
                    advice::new_command(&self.store, &busy.name, "--continue")
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // A tree a recycle is turning into another workspace belongs to it.
        if let Some(busy) = listing
            .records
            .iter()
            .find(|r| same_place(&r.path, tree_text) && r.state == STATE_RECYCLING)
        {
            let into = busy.recycle.as_ref().map_or("?", |r| r.into_name.as_str());
            return Err(refusal(
                "ws/recycling",
                format!(
                    "{} is being recycled into workspace `{}` (`ckpt ws new --recycle`); finish it \
                     with {}",
                    tree_text,
                    into,
                    advice::new_command(&self.store, into, "--continue"),
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // 1. Already registered at this path. (A reclaimed record is
        // history: a new tree at the same path is a new workspace.)
        let ready_here = listing
            .records
            .iter()
            .find(|r| same_place(&r.path, tree_text) && r.state == STATE_READY);
        // The same, registered by a path that still leads here but is no
        // longer the folder's own: never a second workspace of one folder.
        let ready_here = ready_here.or_else(|| registered_by_another_path(&listing, &tree.dir));
        // Of a Git worktree its id says which workspace it is. Without one it is
        // the workspace of this path only if the marker says so too, and no id
        // was written for that one. Else another worktree was here, and is gone.
        let at_path = ready_here;
        let marked_as = |r: &Record| {
            matches!(&marker, MarkerRead::Valid(m)
            if m.workspace_id == r.workspace_id && m.marker_nonce == r.marker_nonce)
        };
        if !mark {
            // A replacement can carry either a copied marker or a Git id
            // from before restore. Neither identifies the directory placed.
            let pending = |r: &&Record| {
                r.state == STATE_READY && !worktree::had_id(r) && (marked_as(r) || has_id_of(r))
            };
            for record in listing.records.iter().filter(pending) {
                worktree::restored_here(record, Path::new(tree_text))?;
            }
        }
        let mut copy_of = None;
        let ready_here = match &linked {
            None => at_path,
            Some(git) => {
                let by_id = listing.records.iter().find(|r| is_known(r));
                if let Some(r) = by_id {
                    // Or the whole project was copied, and the first one is done with it.
                    let is_copy =
                        git.is_copy_of(r)? || !git.is_folder_of(r) && self.other_store(r).is_some();
                    copy_of = is_copy.then(|| r.workspace_id.clone());
                }
                let by_id = by_id.filter(|_| copy_of.is_none());
                by_id.or(at_path.filter(|r| marked_as(r) && !worktree::had_id(r)))
            }
        };
        let another = |r: &&Record| ready_here.is_none_or(|it| it.workspace_id != r.workspace_id);
        let gone = at_path.filter(another);
        if let Some(gone) = gone {
            is_ours(gone)?;
        }
        if let Some(existing) = ready_here {
            is_ours(existing)?;
            no_other_workspaces_marker(&listing, existing, &marker, tree_text)?;
            let agrees = marked_as(existing);
            let moved = !same_place(&existing.path, tree_text);
            // The marker names the store the project had before it was moved:
            // who adopts the tree says that the workspace is this one's.
            // So where it names none, and the record one that cannot be looked at.
            let named_here = named.as_deref().is_some_and(|named| self.is_at(named));
            let is_ready = existing.state == STATE_READY;
            let unchanged = is_ready && agrees && !moved && named_here;
            let id_agrees = linked.as_ref().is_none_or(|git| git.is_known_as(existing));
            if unchanged && id_agrees {
                return Ok(outcome(existing.clone(), AdoptKind::AlreadyRegistered));
            }
            if mark && (!agrees || !named_here) {
                let bytes = Marker::of(existing).to_bytes(store_real)?;
                tree.mark(&bytes)?;
                crash_point("ws-adopt:marker-repaired-record-untouched");
            }
            let mut touched = existing.clone();
            touched.state = STATE_READY.to_string();
            self.name_store(&mut touched);
            touched.last_seen_at = now_iso();
            let mut kind = if unchanged {
                AdoptKind::AlreadyRegistered
            } else {
                AdoptKind::MarkerRepaired
            };
            if moved {
                let from = std::mem::replace(&mut touched.path, tree_text.to_owned());
                kind = AdoptKind::Moved { from };
            }
            self.identified(&authority, linked.as_ref(), gone, &mut touched)?;
            self.record_adopted(&authority, &tree, &touched, Some(existing))?;
            return Ok(outcome(touched, kind));
        }

        // 2. The marker names a registered workspace that lives elsewhere.
        let mut kind = copy_of.map_or(AdoptKind::Registered, |of| AdoptKind::Copied { of });
        if let MarkerRead::Valid(m) = &marker {
            if let Some(old) = listing.records.iter().find(|r| {
                r.workspace_id == m.workspace_id
                    && r.marker_nonce == m.marker_nonce
                    && r.state == STATE_READY
            }) {
                if liveness(old).is_ok() {
                    // The original still stands: this tree is a copy of it
                    // and gets a fresh identity.
                    kind = AdoptKind::Copied {
                        of: old.workspace_id.clone(),
                    };
                } else if linked.is_some() && worktree::had_id(old) {
                    // The marker was copied here from a worktree that is gone:
                    // one that was moved would have its id.
                } else {
                    is_ours(old)?;
                    does_not_hold_it(old, tree_text)?;
                    let named = named.as_deref();
                    if mark && named.is_none_or(|named| !same_path(named, store_real)) {
                        tree.mark(&m.to_bytes(store_real)?)?;
                    }
                    let from = old.path.clone();
                    let mut moved = old.clone();
                    moved.path = tree_text.to_owned();
                    self.name_store(&mut moved);
                    moved.last_seen_at = now_iso();
                    self.identified(&authority, linked.as_ref(), gone, &mut moved)?;
                    self.record_adopted(&authority, &tree, &moved, Some(old))?;
                    return Ok(outcome(moved, AdoptKind::Moved { from }));
                }
            }
        }

        // 3. New identity.
        self.register_new(
            request,
            mark,
            &listing,
            &authority,
            &mut tree,
            tree_text,
            store_real,
            kind,
            linked.as_ref(),
            gone,
        )
    }

    /// Before `record` is written: give the Git worktree its id, and settle the
    /// workspace `gone`, whose worktree was at this path before: Git moved it, or
    /// has it no more.
    fn identified(
        &self,
        authority: &PlatformRootedDir,
        linked: Option<&worktree::Linked>,
        gone: Option<&Record>,
        record: &mut Record,
    ) -> Result<(), CheckpointError> {
        let Some(git) = linked else {
            return Ok(());
        };
        git.identify(record)?;
        crash_point("ws-adopt:identified-unrecorded");
        if let Some(gone) = gone {
            let mut gone = gone.clone();
            match worktree::place_of(&gone)? {
                Some(tree) => gone.path = tree.to_string_lossy().into_owned(),
                None => self.set_removed(&mut gone),
            }
            self.write_record(authority, &gone)?;
            crash_point("ws-adopt:old-settled-new-unrecorded");
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn register_new(
        &self,
        request: &AdoptRequest<'_>,
        mark: bool,
        listing: &Listing,
        authority: &PlatformRootedDir,
        tree: &mut HeldTree,
        tree_text: &str,
        store_real: &Path,
        kind: AdoptKind,
        linked: Option<&worktree::Linked>,
        gone: Option<&Record>,
    ) -> Result<AdoptOutcome, CheckpointError> {
        // A reclaimed workspace gives its name back, and so does one that was
        // here and that Git has nowhere else.
        let ends = match (linked, gone) {
            (Some(_), Some(gone)) if worktree::place_of(gone)?.is_none() => Some(gone),
            _ => None,
        };
        let taken = |name: &str| {
            let mut others = listing.records.iter().filter(|r| !is_history(&r.state));
            others.any(|r| {
                r.name == name && ends.is_none_or(|ends| ends.workspace_id != r.workspace_id)
            })
        };
        let name = match request.name {
            Some(name) if taken(name) => {
                return Err(refusal(
                    "ws/name-taken",
                    format!("a workspace named `{name}` is already registered"),
                    detail([("name", JsonValue::from(name))]),
                ));
            }
            Some(name) => name.to_owned(),
            None => {
                let base = derived_name(Path::new(tree_text));
                let mut candidate = base.clone();
                let mut n = 2;
                while taken(&candidate) {
                    candidate = format!("{base}-{n}");
                    n += 1;
                }
                validate_name(&candidate)?;
                candidate
            }
        };
        let id_bytes = random_bytes_from(&GetrandomSource, 8)?;
        let nonce_bytes = random_bytes_from(&GetrandomSource, 16)?;
        let now = now_iso();
        // The effective policy: the tree's own file, else the project's.
        let policy_hash = crate::policy::effective_hash(Path::new(tree_text), store_real);
        let mut record = Record {
            workspace_id: format!("ws-{}", hex(&id_bytes)),
            name,
            path: tree_text.to_owned(),
            project_id: request.project_id.map(str::to_owned),
            base_checkpoint: None,
            base_vcs_rev: None,
            policy_hash,
            backend: BACKEND_ADOPTED.to_string(),
            state: STATE_READY.to_string(),
            created_at: now.clone(),
            last_seen_at: now,
            rescue_head: None,
            released_at: None,
            session: None,
            marker_nonce: hex(&nonce_bytes),
            reclaim: None,
            restore: None,
            create: None,
            recycle: None,
            recycled_from: None,
            worktree: None,
            store: Some(store_real.to_string_lossy().into_owned()),
        };
        // Marker first: a crash between the two leaves an unclaimed marker,
        // which a later adopt treats as foreign and replaces. The other
        // order would leave a record whose tree can never agree with it.
        if mark {
            tree.mark(&Marker::of(&record).to_bytes(store_real)?)?;
            crash_point("ws-adopt:marked-unrecorded");
        }
        #[cfg(windows)]
        checkpoint_format::seam::pause_point("ws-adopt:marked-before-record");
        self.identified(authority, linked, gone, &mut record)?;
        self.record_adopted(authority, tree, &record, None)?;
        Ok(AdoptOutcome {
            record,
            kind,
            git_excluded: None,
            named_streams: None,
            changeable_by: None,
        })
    }

    /// Write `record`, whose marker the tree has. `_previous` is the record of
    /// the same workspace as it was, which a step that fails puts back.
    fn record_adopted(
        &self,
        authority: &PlatformRootedDir,
        _tree: &HeldTree,
        record: &Record,
        _previous: Option<&Record>,
    ) -> Result<(), CheckpointError> {
        #[cfg(windows)]
        return adopt_windows::record(self, authority, _tree, record, _previous);
        #[cfg(not(windows))]
        self.write_record(authority, record)
    }
}

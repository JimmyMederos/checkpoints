//! Resolving an interrupted restore: what `--continue` and `--abort` read from
//! the record, and every check they make before they plan anything.
//!
//! Nothing here changes the tree or the record. The two resolutions are
//! ordinary restores (`load`, `take`, `restore-files`) given three things by
//! this module: WHERE to go (the target recorded when the restore began, or
//! the rescue copy taken before it began), the exact record they stand behind
//! (so the executor releases that record and no other), and the promise that
//! the sources they name still exist and read. They plan again from the tree
//! as it is now, probe it, ask for consent and rescue what they would replace,
//! exactly like the run they replace; they never replay it. See HAZARDS R1-R12.

use std::path::{Path, PathBuf};

use checkpoint_cas::BlobReader;
use checkpoint_format::error::refusal;
use checkpoint_format::layout::StorePaths;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
use checkpoint_history::records::{EntryState, RecordStoreReader};
use checkpoint_reconcile::describe::interrupted_restore_advice_for_history;
pub use checkpoint_reconcile::describe::Resolution;
use checkpoint_reconcile::restore_command::recorded_root_for_advice;
use checkpoint_reconcile::{
    inspect_intent_in_store, interrupted_restore_advice, release_record_by_hand,
    unreadable_intent_advice, Lineage, RestoreInspection, RestoreIntent, NOTHING_TO_RESCUE,
};
use checkpoint_store::Publisher;

use crate::history_error::flatten;
use crate::restore_guard::{RestoreGuard, SharedRestoreGuard};

/// How one restore run relates to an interrupted restore. The default is an
/// ordinary run.
#[derive(Debug, Clone, Default)]
pub struct RestoreRun {
    /// The exact record this run replaces (`--continue` / `--abort`).
    pub supersede: Option<RestoreIntent>,
    /// The rescue head's basis (`pre-<basis>-MMDD`); the verb's own when `None`.
    pub basis: Option<&'static str>,
    /// Resolve the source checkpoint by this exact record id, never by a name
    /// that could have moved (or by a head that happens to be named like an id).
    pub source_id: Option<String>,
    /// The normalized selectors recorded with the restore.
    pub selectors: Option<Vec<String>>,
    /// Widened effective spellings recorded when recovery bridged a folding
    /// rescue onto a differently cased destination.
    pub resolved_selectors: Option<Vec<String>>,
    /// `--abort` of a `take`: a selector that names nothing in the rescue copy
    /// (a file the take created) is reported, not refused.
    pub lenient_scope: bool,
    /// `--abort` of a restore into a directory that held nothing: the source's
    /// entries are treated as none, so that what the restore wrote is removed.
    pub empty_source: bool,
    /// The by-hand way out of the record ([`release_record_by_hand`]), carried
    /// to the refusals that can strand it (the directory was replaced).
    pub by_hand: Option<String>,
    /// `--abort`: what the stopped restore wrote where the source has a file
    /// ([`checkpoint_reconcile::ReconcilePolicy::undo_written`]).
    pub undo_written: Vec<checkpoint_reconcile::ManifestEntry>,
    /// Patterns that count beside the `.ckptignore` that is there: of what a save
    /// of the destination leaves out though no such file in it says so, and, for a
    /// run that resolves a stopped restore, those that restore began with.
    pub left_out: Vec<String>,
}

impl RestoreRun {
    /// Is this a `--continue` / `--abort` run?
    pub fn is_resolution(&self) -> bool {
        self.supersede.is_some()
    }

    pub(crate) fn is_abort(&self) -> bool {
        self.basis == Some("abort")
    }
}

/// An interrupted restore whose record can be acted on.
#[derive(Debug, Clone)]
pub struct OpenRestore {
    pub intent: RestoreIntent,
    pub lineage: Lineage,
    /// The by-hand way out of this record: move `restore-intent.json` aside,
    /// keep it, and which heads hold what.
    pub by_hand: String,
}

impl OpenRestore {
    /// The directory the restore was into, as the person would type it.
    pub fn root(&self) -> PathBuf {
        PathBuf::from(display_root(&self.intent.root))
    }
}

fn display_root(root: &str) -> &str {
    #[cfg(windows)]
    let root = root
        .strip_prefix(r"\\?\")
        .filter(|path| Path::new(root).is_absolute() && Path::new(path).is_absolute())
        .unwrap_or(root);
    root
}

fn root_label(root: &str) -> &str {
    recorded_root_for_advice(root)
        .unwrap_or("the original destination whose spelling must be verified")
}

fn root_detail(root: &str) -> JsonValue {
    recorded_root_for_advice(root).map_or(JsonValue::Null, JsonValue::from)
}

fn control_dir(store_root: &Path) -> PathBuf {
    store_root.join("restore")
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Read the record for a caller that holds no guard (`open_restore`, before
/// any guard is taken; a caller that has just probed the guard; or one that
/// only reads to report): an unguarded observation, looked up from the store
/// root WITHOUT FOLLOWING anything (`inspect_intent_in_store`), so a link at
/// `<store>/restore` is an error, never a record read from where it points.
/// A caller that holds the guard reads through it instead ([`inspect_held`]).
fn inspect(store_root: &Path) -> Result<RestoreInspection, CheckpointError> {
    inspect_failed(inspect_intent_in_store(store_root))
}

/// Read the record through the `restore/` directory `hold` was taken in, so
/// that the record read and the lock held are in one directory, whatever is
/// renamed over `<store>/restore` between the two (docs/HAZARDS.md R19).
fn inspect_held(hold: &SharedRestoreGuard) -> Result<RestoreInspection, CheckpointError> {
    inspect_failed(hold.inspect_intent())
}

fn inspect_failed(
    read: std::io::Result<RestoreInspection>,
) -> Result<RestoreInspection, CheckpointError> {
    read.map_err(|e| {
        refusal(
            "restore/intent-inspect-failed",
            e.to_string(),
            JsonObject::new(),
        )
    })
}

/// The refusal for a record that blocks, with what is half done and how to
/// resolve it. `code` is the refusing verb's own code; the details are the same
/// for all of them.
fn blocked(
    code: &'static str,
    prefix: &str,
    prior: &RestoreIntent,
    store_root: &Path,
) -> CheckpointError {
    let control = control_dir(store_root);
    let advice = if code == "head/interrupted-restore-present" {
        interrupted_restore_advice_for_history(prior, &control)
    } else {
        interrupted_restore_advice(prior, &control)
    };
    let mut detail = JsonObject::from([
        ("recover", JsonValue::from(advice.recover.as_str())),
        ("root", root_detail(&prior.root)),
        ("phase", JsonValue::from(prior.phase.as_str())),
        ("rescue_ref", JsonValue::from(prior.rescue_ref.as_str())),
        (
            "rescue_head",
            prior
                .rescue_head
                .as_deref()
                .map_or(JsonValue::Null, JsonValue::from),
        ),
    ]);
    if let Some(lineage) = &prior.lineage {
        detail.set("verb", JsonValue::from(lineage.target.verb.as_str()));
    }
    refusal(code, format!("{prefix}{}", advice.what), detail)
}

/// THE GUARD EVERY COMMAND THAT SAVES A TREE OR MOVES A HEAD RUNS FIRST. While
/// a restore is running, or its record is on disk (incomplete, or unreadable
/// and so possibly incomplete), the tree is half of one checkpoint and half of
/// another and the heads are what the record's rescue and target are found by:
/// saving the tree would record the mixture on a line, and moving a head would
/// change what the person is asked to resolve. `code` is the refusing
/// command's own refusal code.
///
/// RETURNS THE HOLD: the restore guard, taken shared, which the caller keeps
/// for the whole of its operation. A restore cannot start while it is held, so
/// a capture cannot be overtaken by one that rewrites the tree half way
/// through it (HAZARDS R8). The record is read AFTER the guard is taken, so a
/// restore that finishes recording between the two cannot be missed.
#[must_use = "the guard must be held for the whole operation, not just checked"]
pub fn refuse_while_restore_open(
    store_root: &Path,
    code: &'static str,
) -> Result<SharedRestoreGuard, CheckpointError> {
    // MUTANT:guard-ignores-a-running-restore
    let hold = RestoreGuard::acquire_shared(store_root)?;
    // A harness starts a restore here: it must be refused, the guard being held.
    checkpoint_format::seam::pause_point("restore:guard-held-before-record-read");
    refuse_if_held_record_open(&hold, store_root, code)?;
    Ok(hold)
}

/// [`refuse_while_restore_open`] for a command that SAVES ONE TREE onto ONE
/// HEAD (`save`, `ws save`). An interrupted record protects two things: the
/// half-restored directory (a save of it, or of a directory inside or around
/// it, would record the mixture) and the heads its resolution relies on (its
/// rescue heads; for a `load`, the head whose pointer moves last). A save of
/// another directory onto another head touches neither, so one crashed
/// restore into a scratch directory no longer freezes every save in the
/// store (docs/HAZARDS.md H135). Anything that cannot be proven apart (the
/// restored directory is gone or replaced, so it could be anywhere, the tree
/// itself cannot be opened, an unreadable record) refuses as before.
#[must_use = "the guard must be held for the whole operation, not just checked"]
pub fn refuse_while_restore_open_unless_beside(
    store_root: &Path,
    code: &'static str,
    tree: &Path,
    head: &str,
) -> Result<SharedRestoreGuard, CheckpointError> {
    let hold = RestoreGuard::acquire_shared(store_root)?;
    checkpoint_format::seam::pause_point("restore:guard-held-before-record-read");
    // ONE read, through the held guard's directory: the record judged beside
    // this save is the record refused on.
    let inspection = inspect_held(&hold)?;
    if let RestoreInspection::Incomplete(prior) = &inspection {
        if saves_beside(prior, tree, head) {
            return Ok(hold);
        }
    }
    refuse_if_open(inspection, store_root, code)?;
    Ok(hold)
}

/// The identity of the directory at `path`, through the platform's own
/// handle (device and inode on Linux; volume and file index on Windows).
fn dir_identity(path: &Path) -> Option<checkpoint_fs::HandleIdentity> {
    checkpoint_fs::PlatformRootedDir::open(path)
        .ok()
        .map(|dir| dir.identity())
}

/// May a save of `tree` onto `head` run beside the interrupted `prior`?
/// Fail closed: `false` whenever something cannot be told.
fn saves_beside(prior: &RestoreIntent, tree: &Path, head: &str) -> bool {
    let Some(lineage) = &prior.lineage else {
        return false;
    };
    // The heads the resolution reads: every rescue, and a load's target.
    let mut relied_on: Vec<&str> = prior.rescue_head.iter().map(String::as_str).collect();
    relied_on.extend(
        lineage
            .later_rescues
            .iter()
            .filter_map(|note| note.rescue_head.as_deref()),
    );
    if lineage.target.verb == checkpoint_reconcile::VERB_LOAD {
        relied_on.extend(lineage.target.target_head.as_deref());
    }
    if relied_on.contains(&head) {
        return false;
    }
    // The restored directory must still be where the record says, as the
    // same directory (the record's root id is its identity then): if it was
    // moved, it could now be inside the tree being saved.
    let restored = Path::new(&prior.root);
    let Some(restored_id) = dir_identity(restored) else {
        return false;
    };
    if format!("{}:{}", restored_id.device, restored_id.inode) != prior.root_id {
        return false;
    }
    // Both walked by where they REALLY are: an ancestor of the restored
    // directory moved into the tree, a symlink left at its old name, still
    // opens the same directory (the identity above matches) while its
    // lexical ancestors never pass through the tree (H135 review).
    let Ok(restored) = std::fs::canonicalize(restored) else {
        return false;
    };
    if dir_identity(&restored) != Some(restored_id) {
        return false;
    }
    let restored = restored.as_path();
    let Ok(tree) = std::fs::canonicalize(tree) else {
        return false;
    };
    let Some(tree_id) = dir_identity(&tree) else {
        return false;
    };
    // Neither may hold the other, by identity (a bind mount or another
    // spelling of one directory is still the one directory): the tree is no
    // ancestor-or-self of the restored directory, and the restored directory
    // is no ancestor-or-self of the tree.
    let holds = |outer: checkpoint_fs::HandleIdentity, inner: &Path| {
        inner
            .ancestors()
            .any(|dir| dir_identity(dir).is_none_or(|id| id == outer))
    };
    !holds(tree_id, restored) && !holds(restored_id, &tree)
}

/// The record half of [`refuse_while_restore_open`], for a caller that has just
/// probed the restore guard itself (it holds no guard, so the record is looked
/// up from the store root without following anything, [`inspect`]). A caller
/// that HOLDS the shared guard uses
/// [`refuse_if_held_record_open`].
pub fn refuse_if_restore_record_open(
    store_root: &Path,
    code: &'static str,
) -> Result<(), CheckpointError> {
    refuse_if_open(inspect(store_root)?, store_root, code)
}

/// The record half of [`refuse_while_restore_open`] for a caller that holds
/// the shared guard `hold`: the record is read through the `restore/`
/// directory the guard was taken in, never by path. `store_root` only names
/// paths in the advice.
pub fn refuse_if_held_record_open(
    hold: &SharedRestoreGuard,
    store_root: &Path,
    code: &'static str,
) -> Result<(), CheckpointError> {
    refuse_if_open(inspect_held(hold)?, store_root, code)
}

fn refuse_if_open(
    inspection: RestoreInspection,
    store_root: &Path,
    code: &'static str,
) -> Result<(), CheckpointError> {
    match inspection {
        RestoreInspection::Incomplete(prior) => Err(blocked(code, "", &prior, store_root)),
        RestoreInspection::Unreadable { reason } => {
            let advice = unreadable_intent_advice(&reason, &control_dir(store_root));
            Err(refusal(
                code,
                advice.what,
                JsonObject::from([("recover", JsonValue::from(advice.recover))]),
            ))
        }
        RestoreInspection::None | RestoreInspection::Complete(_) => Ok(()),
    }
}

/// Read the record `--continue` / `--abort` will act on, or say exactly why
/// there is nothing it can act on. The caller holds no guard yet; this only
/// reads.
pub fn open_restore(
    store_root: &Path,
    verb: &str,
    resolution: Resolution,
    retry_flags: &[&str],
) -> Result<OpenRestore, CheckpointError> {
    let fresh_preview = || {
        use checkpoint_reconcile::restore_command::{
            render, with_recovery_store, Destination, Root,
        };
        let (flags, selectors): (&[&str], &str) = if verb == checkpoint_reconcile::VERB_TAKE {
            (
                &["--dry-run", "--", "'<paths>'"],
                " Replace the paths with the ones to take.",
            )
        } else {
            (&["--dry-run"], "")
        };
        with_recovery_store(store_root, || {
            render(verb, Some("<checkpoint>"), None, flags, Destination {
                root: Some(Root::Template("<absolute destination>")),
                ..Destination::default()
            }).describe(|code| format!(
                "To preview a new restore, supply the checkpoint and absolute destination.{selectors}\n  {code}"
            ))
        })
    };
    match inspect(store_root)? {
        RestoreInspection::None => Err(refusal(
            "restore/nothing-to-resolve",
            format!(
                "There is no interrupted restore in this store. Nothing was changed.\n{}",
                fresh_preview()
            ),
            JsonObject::new(),
        )),
        RestoreInspection::Complete(done) => Err(refusal(
            "restore/nothing-to-resolve",
            format!(
                "The last restore into {} finished at {}. Nothing was changed.\n{}",
                root_label(&done.root),
                done.finished_at.as_deref().unwrap_or("an unrecorded time"),
                fresh_preview(),
            ),
            JsonObject::new(),
        )),
        RestoreInspection::Unreadable { reason } => {
            let advice = unreadable_intent_advice(&reason, &control_dir(store_root));
            Err(refusal(
                "restore/intent-unreadable",
                advice.what,
                JsonObject::from([("recover", JsonValue::from(advice.recover))]),
            ))
        }
        RestoreInspection::Incomplete(prior) => {
            let Some(lineage) = prior.lineage.clone() else {
                return Err(blocked(
                    "restore/record-cannot-be-resolved",
                    &format!("{} cannot act on this record. ", resolution.flag()),
                    &prior,
                    store_root,
                ));
            };
            if lineage.target.verb != verb {
                let other = &lineage.target.verb;
                if cfg!(target_os = "macos") && other == checkpoint_reconcile::VERB_TAKE {
                    return Err(blocked(
                        "restore/wrong-verb-for-record",
                        "",
                        &prior,
                        store_root,
                    ));
                }
                let correct = resolution.render_for(other, &prior, retry_flags, false);
                let hint = correct.describe(|code| format!("Resolve it with:\n  {code}"));
                return Err(refusal(
                    "restore/wrong-verb-for-record",
                    format!(
                        "the interrupted restore in this store was a `{other}` (into {}, moving \
                         to \"{}\"). Nothing was changed.\n{hint}",
                        root_label(&prior.root),
                        lineage.target.target_ref,
                    ),
                    JsonObject::from([
                        ("verb", JsonValue::from(other.as_str())),
                        ("recover", JsonValue::from(correct.plain())),
                    ]),
                ));
            }
            let by_hand = release_record_by_hand(&prior, &control_dir(store_root));
            Ok(OpenRestore {
                intent: *prior,
                lineage,
                by_hand,
            })
        }
    }
}

/// The directory the restore was into must still be there to act on. If it
/// was moved or deleted, `--continue` and `--abort` have nothing to stand in
/// and say so with the way out by hand (they would otherwise fail opening it
/// and leave the record blocking `save` and every restore for good).
pub fn check_root_exists(
    open: &OpenRestore,
    resolution: Resolution,
    retry_flags: &[&str],
) -> Result<(), CheckpointError> {
    let root = open.root();
    let verb = &open.lineage.target.verb;
    let command = resolution.render_for(verb, &open.intent, retry_flags, false);
    let retry = command.describe(|code| format!("Run the command again:\n  {code}"));
    let problem = match std::fs::metadata(&root) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => "is not a directory now",
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "does not exist now",
        // Anything else (no permission, a broken mount) is the open's to
        // report, with its own words.
        Err(_) => return Ok(()),
    };
    Err(refusal(
        "restore/root-missing",
        format!(
            "The directory the interrupted restore was into, {}, {problem} (it was moved, \
             renamed or deleted). If it was moved, put it back at that path.\n\
             {retry}\n\
             If it is gone for good, the record cannot be resolved and keeps blocking saves and \
             every restore until it is moved aside. {}. Nothing was changed",
            root_label(&open.intent.root),
            open.by_hand,
        ),
        JsonObject::from([
            ("root", root_detail(&open.intent.root)),
            ("recover", JsonValue::from(open.by_hand.as_str())),
        ]),
    ))
}

/// `lineage.rescue_id` is what `--abort` puts the tree back to. The record
/// also names the rescue HEAD (`rescue_head`), which is where the rescue was
/// made; the id is trusted only if that head leads to it: it is the head's tip
/// or one of the tip's ancestors. A record whose id is some other checkpoint
/// (damaged, edited, or from another store) would put the wrong tree back over
/// the person's files, so it is refused with the way out by hand rather than
/// believed.
fn confirm_rescue_is_on_its_head(
    store: &StorePaths,
    open: &OpenRestore,
    id: &str,
) -> Result<(), CheckpointError> {
    const MAX_STEPS: usize = 1_000_000;
    let unverified = |why: String| {
        refusal(
            "restore/rescue-unverified",
            format!(
                "this record says the tree to go back to is checkpoint {}, but {why}, so ckpt \
                 will not put that checkpoint over your files on the record's word alone. {}. \
                 Nothing was changed",
                short(id),
                open.by_hand,
            ),
            JsonObject::from([
                ("rescue_id", JsonValue::from(id)),
                (
                    "rescue_head",
                    open.intent
                        .rescue_head
                        .as_deref()
                        .map_or(JsonValue::Null, JsonValue::from),
                ),
                ("recover", JsonValue::from(open.by_hand.as_str())),
            ]),
        )
    };
    // The short id the rescue reference carries (`pre-load-1022@1a2b3c4d`) is
    // a second witness of which checkpoint it is.
    if let Some((_, short_id)) = open.intent.rescue_ref.rsplit_once('@') {
        if !short_id.is_empty() && !id.starts_with(short_id) {
            return Err(unverified(format!(
                "the rescue reference in the same record is {}, which is a different checkpoint",
                open.intent.rescue_ref
            )));
        }
    }
    let Some(head) = open.intent.rescue_head.as_deref().filter(|h| !h.is_empty()) else {
        return Err(unverified(
            "the record names no rescue head to check it against".to_string(),
        ));
    };
    let reader = HeadStoreReader::new(&store.heads_dir, &store.current_file);
    if !reader.exists(head).map_err(flatten)? {
        return Err(unverified(format!("head \"{head}\" no longer exists")));
    }
    let head_json = reader.read(head).map_err(flatten)?;
    let tip = head_json
        .as_object()
        .and_then(|o| o.get("checkpoint_id"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .unwrap_or_default();
    // The head's own history starts where it was forked: the checkpoint it was
    // forked FROM is the tree the restore was moving away from and the first
    // thing a rescue is a child of, not a rescue. The walk does not cross it.
    let forked_from = head_json
        .as_object()
        .and_then(|o| o.get("forked_from"))
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    if forked_from.as_deref() == Some(id) {
        return Err(unverified(format!(
            "head \"{head}\" was forked from it, which makes it the checkpoint the rescue was              taken OF and not the rescue"
        )));
    }
    // Walk back from the tip through the parents until the id is found.
    let mut seen: std::collections::HashSet<String> = forked_from.into_iter().collect();
    let mut queue = std::collections::VecDeque::from([tip.clone()]);
    while let Some(next) = queue.pop_front() {
        if next == id {
            return Ok(());
        }
        if next.is_empty() || !seen.insert(next.clone()) || seen.len() > MAX_STEPS {
            continue;
        }
        let Ok(Some(record)) = record_present(store, &next) else {
            continue;
        };
        for parent in record.parents().unwrap_or_default() {
            if let Some(parent) = parent.as_str() {
                queue.push_back(parent.to_string());
            }
        }
    }
    Err(unverified(format!(
        "head \"{head}\" (now at {}) does not lead to it",
        if tip.is_empty() {
            "nothing".to_string()
        } else {
            short(&tip)
        }
    )))
}

fn record_present(
    store: &StorePaths,
    id: &str,
) -> Result<Option<checkpoint_format::records::CheckpointRecord>, CheckpointError> {
    let record_id = RecordId::new(id)?;
    let read = RecordStoreReader::new(&store.records_dir)
        .read_if_present(&record_id)
        .map_err(flatten)?;
    if read.state != EntryState::Present {
        return Ok(None);
    }
    Ok(read.record)
}

/// What `--continue` moves to. The checkpoint recorded when the restore began
/// must still exist and read; for `load`, the head it was loading must still
/// name it (loading moves the head's pointer, and a head that has moved since
/// would end with the files of one checkpoint under the pointer of another).
/// Never substitutes anything: a target that is gone or changed is refused with
/// the way out.
pub fn continue_run(
    publisher: &Publisher,
    open: &OpenRestore,
) -> Result<RestoreRun, CheckpointError> {
    continue_from_store(publisher.paths(), open)
}

/// Read the interrupted target and its sources through the store's readers.
pub fn continue_from_store(
    store: &StorePaths,
    open: &OpenRestore,
) -> Result<RestoreRun, CheckpointError> {
    let target = &open.lineage.target;
    let verb = &target.verb;
    let id = &target.target_id;
    let command = Resolution::Continue
        .render_for(verb, &open.intent, &[], false)
        .code()
        .unwrap_or_else(|| "Continuing the restore".to_owned());
    let abort = Resolution::Abort.render_for(verb, &open.intent, &[], false);
    let abort_hint = abort.describe(|code| {
        format!("{code} puts the tree back from the rescue copy without needing the target.")
    });
    let damaged = |error: &CheckpointError| {
        refusal(
            "restore/target-damaged",
            format!(
                "{command} finishes the move to checkpoint {}, whose files cannot be \
                 read ({}: {}). {abort_hint} Nothing was changed",
                short(id),
                error.code,
                error.message
            ),
            JsonObject::from([
                ("target", JsonValue::from(id.as_str())),
                ("recover", JsonValue::from(abort.plain())),
            ]),
        )
    };
    let record = match record_present(store, id) {
        Ok(Some(record)) => record,
        Ok(None) => {
            return Err(refusal(
                "restore/target-missing",
                format!(
                    "{command} finishes the move to checkpoint {}, and that \
                     checkpoint is no longer in the store. {abort_hint} Nothing was changed",
                    short(id)
                ),
                JsonObject::from([
                    ("target", JsonValue::from(id.as_str())),
                    ("recover", JsonValue::from(abort.plain())),
                ]),
            ))
        }
        Err(error) => return Err(damaged(&error)),
    };
    // The target must READ: a lane that is damaged would fail in the middle of
    // the write pass, after the delete pass.
    let blobs = BlobReader::new(store);
    let target_payload = match read_manifest(
        &blobs,
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    ) {
        Ok(payload) => payload,
        Err(error) => return Err(damaged(&flatten(error))),
    };
    if let Some(resolved_scope) = target.resolved_scope.as_deref() {
        let manifest = checkpoint_reconcile::TreeManifest::from_payload(&target_payload)
            .map_err(|error| damaged(&error))?;
        let base_scope = target.scope.as_deref().unwrap_or(&[]);
        let supported = crate::plan::scope::include_rescued_spellings(&manifest, base_scope);
        crate::plan::scope::validate_recorded_resolved_scope(
            resolved_scope,
            &supported,
            Some(&open.by_hand),
        )?;
    }
    if verb == checkpoint_reconcile::VERB_LOAD {
        let head = target.target_head.as_deref().unwrap_or_default();
        let reader = HeadStoreReader::new(&store.heads_dir, &store.current_file);
        let now = match reader.exists(head).map_err(flatten)? {
            false => None,
            true => reader
                .read(head)
                .map_err(flatten)?
                .as_object()
                .and_then(|o| o.get("checkpoint_id"))
                .and_then(JsonValue::as_str)
                .map(str::to_string),
        };
        if now.as_deref() != Some(id.as_str()) {
            let said = match &now {
                Some(now) => format!("now names {}", short(now)),
                None => "no longer exists".to_string(),
            };
            return Err(refusal(
                "restore/target-moved",
                format!(
                    "{command} finishes loading head \"{head}\" at {}, and \"{head}\" \
                     {said}. It will not load a different checkpoint than the one the \
                     interrupted load was moving to. {abort_hint} Nothing was changed",
                    short(id)
                ),
                JsonObject::from([
                    ("head", JsonValue::from(head)),
                    ("recorded", JsonValue::from(id.as_str())),
                    (
                        "now",
                        now.as_deref().map_or(JsonValue::Null, JsonValue::from),
                    ),
                    ("recover", JsonValue::from(abort.plain())),
                ]),
            ));
        }
    }
    Ok(RestoreRun {
        supersede: Some(open.intent.clone()),
        source_id: Some(id.clone()),
        selectors: target.scope.clone(),
        resolved_selectors: target.resolved_scope.clone(),
        by_hand: Some(open.by_hand.clone()),
        left_out: open.lineage.current_ignore.clone(),
        ..RestoreRun::default()
    })
}

/// What `--abort` goes back to: the rescue copy taken before the restore
/// began, found by its recorded id. A rescue that is missing or damaged is
/// never replaced by a guess (the head's present tip, a newer rescue, the
/// target): the person is told what is wrong and what is left to do.
///
/// A directory that held nothing when the restore began has no rescue copy;
/// going back then means removing what the restore wrote, under the ignore
/// patterns the restore used, which are the target's. That needs the target.
pub fn abort_run(publisher: &Publisher, open: &OpenRestore) -> Result<RestoreRun, CheckpointError> {
    abort_from_store(publisher.paths(), open)
}

/// Read the rescue and its lineage through the store's readers.
pub fn abort_from_store(
    store: &StorePaths,
    open: &OpenRestore,
) -> Result<RestoreRun, CheckpointError> {
    let target = &open.lineage.target;
    let verb = &target.verb;
    let blobs = BlobReader::new(store);
    let finish = Resolution::Continue.render_for(verb, &open.intent, &[], false);
    let instruction =
        finish.describe(|code| format!("Instead, look at the tree and {code} finishes the move."));
    let by_hand = format!("{instruction} {}", open.by_hand);
    // `None` when it is missing or cannot be read.
    let target_manifest = || {
        let record = record_present(store, &target.target_id).ok().flatten()?;
        let lanes = LaneRegistryReader::engine_lanes();
        let payload = read_manifest(&blobs, &lanes, &record, FILES_LANE).ok()?;
        checkpoint_reconcile::TreeManifest::from_payload(&payload).ok()
    };
    let (source_id, empty_source, source_manifest) = if open.intent.rescue_ref == NOTHING_TO_RESCUE
    {
        let id = target.target_id.clone();
        let Some(manifest) = target_manifest() else {
            let area = if target.scope.is_some() {
                "the selected paths"
            } else {
                "the directory"
            };
            return Err(refusal(
                "restore/abort-needs-target",
                format!(
                    "{area} held nothing to rescue when this restore began, so going back \
                     means removing what the restore wrote, under the ignore patterns of \
                     checkpoint {}, and that checkpoint is missing or unreadable. {by_hand}. \
                     Nothing was changed",
                    short(&id)
                ),
                JsonObject::from([("target", JsonValue::from(id.as_str()))]),
            ));
        };
        (id, true, manifest)
    } else {
        let Some(id) = open.lineage.rescue_id.clone() else {
            return Err(refusal(
                "restore/rescue-unidentified",
                format!(
                    "this record names its rescue copy as \"{}\" but not by the id `--abort` \
                     needs, so ckpt will not guess which checkpoint that is. {by_hand}. Nothing \
                     was changed",
                    open.intent.rescue_ref
                ),
                JsonObject::from([(
                    "rescue_ref",
                    JsonValue::from(open.intent.rescue_ref.as_str()),
                )]),
            ));
        };
        let damaged = |error: &CheckpointError| {
            refusal(
                "restore/rescue-damaged",
                format!(
                    "the rescue copy taken before this restore began (checkpoint {}) cannot be \
                     read ({}: {}), so it cannot be put back. {by_hand}. Nothing was changed",
                    short(&id),
                    error.code,
                    error.message
                ),
                JsonObject::from([("rescue_id", JsonValue::from(id.as_str()))]),
            )
        };
        let record = match record_present(store, &id) {
            Ok(Some(record)) => record,
            Ok(None) => {
                return Err(refusal(
                    "restore/rescue-missing",
                    format!(
                        "the rescue copy taken before this restore began (checkpoint {}{}) is no \
                     longer in the store, so there is nothing to put the tree back to. {by_hand}. \
                     Nothing was changed",
                        short(&id),
                        open.intent
                            .rescue_head
                            .as_deref()
                            .map(|h| format!(", head \"{h}\""))
                            .unwrap_or_default(),
                    ),
                    JsonObject::from([("rescue_id", JsonValue::from(id.as_str()))]),
                ))
            }
            Err(error) => return Err(damaged(&error)),
        };
        let payload = match read_manifest(
            &blobs,
            &LaneRegistryReader::engine_lanes(),
            &record,
            FILES_LANE,
        ) {
            Ok(payload) => payload,
            Err(error) => return Err(damaged(&flatten(error))),
        };
        let manifest = checkpoint_reconcile::TreeManifest::from_payload(&payload)
            .map_err(|error| damaged(&error))?;
        confirm_rescue_is_on_its_head(store, open, &id)?;
        (id, false, manifest)
    };
    let mut resolved_selectors = target.resolved_scope.clone();
    if let Some(resolved_scope) = target.resolved_scope.as_deref() {
        let base_scope = target.scope.as_deref().unwrap_or(&[]);
        let mut supported =
            crate::plan::scope::include_rescued_spellings(&source_manifest, base_scope);
        if empty_source {
            crate::plan::scope::validate_recorded_resolved_scope(
                resolved_scope,
                &supported,
                Some(&open.by_hand),
            )?;
        } else if !resolved_scope.iter().all(|path| supported.contains(path)) {
            // On a folding destination, the rescue may have resolved the target's
            // widened spellings back to the on-disk spelling (omitting them from
            // the rescue's `resolved_selectors`). Check the original target when
            // it is still present to reject tampered intents; if the target was
            // pruned or damaged, `--abort` is the recovery path and planning
            // derives its scope strictly from the content-addressed rescue.
            if let Some(target_manifest) = target_manifest() {
                supported.extend(crate::plan::scope::include_rescued_spellings(
                    &target_manifest,
                    base_scope,
                ));
                crate::plan::scope::dedup_preserve_order(&mut supported);
                crate::plan::scope::validate_recorded_resolved_scope(
                    resolved_scope,
                    &supported,
                    Some(&open.by_hand),
                )?;
            } else {
                resolved_selectors = None;
            }
        }
    }
    // Without the target nothing can be told from what somebody else put
    // there, and the abort refuses where that is in its way.
    let undo_written = match target_manifest() {
        Some(target) if !empty_source => {
            checkpoint_reconcile::ignored::written_in_place_of_a_file(&source_manifest, &target)
        }
        _ => Vec::new(),
    };
    Ok(RestoreRun {
        supersede: Some(open.intent.clone()),
        basis: Some("abort"),
        source_id: Some(source_id),
        selectors: target.scope.clone(),
        resolved_selectors,
        lenient_scope: target.scope.is_some(),
        empty_source,
        by_hand: Some(open.by_hand.clone()),
        undo_written,
        left_out: open.lineage.current_ignore.clone(),
    })
}

/// The directory the run must stand in is the one the restore was into, and
/// the very same directory (not one of the same name created since).
pub fn bind_root(
    run: &RestoreRun,
    authority: &checkpoint_reconcile::LiveTreeAuthority,
) -> Result<(), CheckpointError> {
    let Some(prior) = &run.supersede else {
        return Ok(());
    };
    let now = authority.identity_summary();
    if now != prior.root_id {
        return Err(refusal(
            "restore/root-changed",
            format!(
                "{} is not the directory the interrupted restore was into (it has been deleted \
                 and created again, or replaced); `--continue` and `--abort` act on that \
                 directory and no other. If the old directory was only moved, move it back to \
                 that path. If it is gone for good, the record keeps blocking `ckpt save` and \
                 every restore until it is moved aside. {}. Nothing was changed",
                root_label(&prior.root),
                run.by_hand.as_deref().unwrap_or(
                    "By hand: move restore/restore-intent.json in the store aside (rename it, \
                     keep it)"
                ),
            ),
            JsonObject::from([
                ("root", root_detail(&prior.root)),
                ("recorded_identity", JsonValue::from(prior.root_id.as_str())),
                ("identity", JsonValue::from(now)),
                (
                    "recover",
                    JsonValue::from(run.by_hand.as_deref().unwrap_or_default()),
                ),
            ]),
        ));
    }
    Ok(())
}

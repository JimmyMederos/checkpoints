use checkpoint_format::records::CheckpointRecord;
use checkpoint_format::{canonicalize, CheckpointError, JsonObject, JsonValue};
use checkpoint_history::lanes::LaneRegistryReader;
use checkpoint_history::records::RecordStoreReader;

use super::prefix::{carry_lanes_forward, mint_save, publish_lanes};
use crate::publish::Publisher;
use crate::record::{flatten, MintArgs};

use checkpoint_format::error::refusal;
use checkpoint_history::heads::HeadStoreReader;

use crate::heads::{CreateOptions, HeadStore, DEFAULT_HEAD_NAME};
use crate::journal::CommandJournal;
use crate::verbs::{
    crash_point, displaced_tip, head_state, lock_notice_rows, rescue_head_name, VerbClock,
    REWIND_CONFIRM_LIMIT,
};

#[path = "checkpoint/journal_intent.rs"]
mod journal_intent;

/// Arguments of [`checkpoint`]: `{lanes, head, parent, promote, ts}`.
pub struct CheckpointArgs<'a> {
    pub lanes: Vec<(String, JsonValue)>,
    pub producer_app: &'a str,
    pub producer_version: &'a str,
    pub ts: &'a str,
    /// Explicit parent id; `None` derives from the head's current tip (an
    /// explicit "no parent" is not expressible here).
    pub parent: Option<&'a str>,
    /// Target head name; `None` = current head or the default `"main"`.
    pub head: Option<&'a str>,
    pub promote: bool,
    /// The directory the `files` lane was captured from, when the caller
    /// captured one before this call. The save re-checks under the lock that
    /// every object that lane names is still in the store and republishes
    /// from this tree any a collection swept in between (see
    /// `Publisher::ensure_referenced_objects`). `None` only for callers whose
    /// lanes were not captured from a tree.
    pub source_tree: Option<&'a std::path::Path>,
    /// An optional human note stored on the record (`ckpt save -m`). It is
    /// part of the record's content, so it is covered by the record's id.
    pub message: Option<&'a str>,
}

impl<'a> CheckpointArgs<'a> {
    /// A plain save of `lanes` at `ts` on the caller's current head.
    pub fn new(lanes: Vec<(String, JsonValue)>, ts: &'a str) -> Self {
        CheckpointArgs {
            lanes,
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
            head: None,
            promote: false,
            source_tree: None,
            message: None,
        }
    }
}

/// The full-checkpoint receipt:
/// `{record, head, rescue_head, displaced_tip, notices}`. Notices carry the
/// held-lock rows plus the loud rewound-save notice when one fired
/// (capture-provenance reuse notices are not wired in here).
#[derive(Debug, Clone)]
pub struct CheckpointReceipt {
    pub record: CheckpointRecord,
    pub head: JsonObject,
    pub rescue_head: Option<String>,
    pub displaced_tip: Option<String>,
    pub notices: Vec<JsonObject>,
    /// [`checkpoint_if_changed`] only: the lanes were identical to the
    /// head's tip. The existing record and head are returned. A pending
    /// journal entry for that tip may have been repaired.
    pub unchanged: bool,
}

/// The FULL `checkpoint` verb under the real store
/// lock (`command: "checkpoint"`).
///
/// Order is the safety property and is pinned:
/// 1. resolve + name-gate the target head; read its prior state;
/// 2. detect a displaced tip (`displaced_tip`) and mint the rescue NAME;
/// 3. snapshot BOTH heads BEFORE anything moves;
/// 4. manifests → record (the hardened prefix above, same seams);
/// 5. create the rescue HEAD at the displaced tip — before the move;
/// 6. stage the journal intent, publish the head with any promotion,
///    and set the current-head fallback;
/// 7. seam, then the journal command row carrying both snapshots.
pub fn checkpoint<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
) -> Result<CheckpointReceipt, CheckpointError> {
    checkpoint_with_capture_source(publisher, project_id, root_id, now, args, None)
}

/// Save captured files whose source authority is already held. The lock-time
/// CAS repair reads back through that authority if collection swept an object.
pub fn checkpoint_with_source_reader<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
    source_reader: &super::CaptureSourceReader<'_>,
) -> Result<CheckpointReceipt, CheckpointError> {
    checkpoint_with_capture_source(
        publisher,
        project_id,
        root_id,
        now,
        args,
        Some(source_reader),
    )
}

fn checkpoint_with_capture_source<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
    source_reader: Option<&super::CaptureSourceReader<'_>>,
) -> Result<CheckpointReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    crate::seam::pause_point("save:captured-before-lock");
    crate::lock::with_lock(&root, "checkpoint", |lock| {
        // Lock notices lead the receipt's notice list, then reuse notices,
        // then displaced-line notices.
        let mut receipt = checkpoint_locked(
            publisher,
            lock,
            project_id,
            root_id,
            now.clone(),
            args,
            false,
            None,
            source_reader,
        )?;
        // Housekeeping after the record and head are safely published, while
        // the lock is still ours; it must never fail the save.
        publisher.consolidate_after_save(lock);
        let mut notices = lock_notice_rows(lock);
        notices.append(&mut receipt.notices);
        receipt.notices = notices;
        Ok(receipt)
    })
}

/// [`checkpoint`], except that a save whose lanes are byte-identical to the
/// target head's tip writes NOTHING (no record, no head move, no journal
/// row) and answers `unchanged: true` with that tip. Decided under the same
/// lock as the save, so it can never skip over a concurrent save. A save
/// with an explicit `parent` is always written.
///
/// This is `git commit` refusing an empty commit: an agent saving on a timer
/// does not mint (and fsync) a record per tick while nothing changes.
pub fn checkpoint_if_changed<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
) -> Result<CheckpointReceipt, CheckpointError> {
    checkpoint_if_changed_then(publisher, project_id, root_id, now, args, None, || Ok(()))
}

/// [`checkpoint`] (or, with `skip_unchanged`, [`checkpoint_if_changed`])
/// onto the explicit `args.head`, which must STILL EXIST once the store lock
/// is held. For a caller that judged that head before taking the lock (`ckpt
/// save` beside an interrupted restore, HAZARDS H135): a head deleted in
/// between is refused `save/head-vanished`, never silently created again.
pub fn checkpoint_onto_existing_head<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
    skip_unchanged: bool,
) -> Result<CheckpointReceipt, CheckpointError> {
    let Some(head) = args.head else {
        return Err(refusal(
            "save/head-required",
            "checkpoint_onto_existing_head needs an explicit head",
            JsonObject::new(),
        ));
    };
    let root = publisher.paths().root.clone();
    crate::seam::pause_point("save:captured-before-lock");
    crate::lock::with_lock(&root, "checkpoint", |lock| {
        if !HeadStore::new(publisher).exists(head)? {
            return Err(refusal(
                "save/head-vanished",
                format!(
                    "head \"{head}\" was deleted while this save was being prepared, so nothing \
                     was saved (it is not created again behind your back); save again to save \
                     onto the current head as it is now"
                ),
                JsonObject::from([("head", JsonValue::from(head))]),
            ));
        }
        let mut receipt = checkpoint_locked(
            publisher,
            lock,
            project_id,
            root_id,
            now.clone(),
            args,
            skip_unchanged,
            None,
            None,
        )?;
        publisher.consolidate_after_save(lock);
        let mut notices = lock_notice_rows(lock);
        notices.append(&mut receipt.notices);
        receipt.notices = notices;
        Ok(receipt)
    })
}

/// A save of a workspace, for [`checkpoint_if_changed_and_tag_workspace`].
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct WorkspaceSave<'a> {
    pub workspace_id: &'a str,
    /// Not asked for by a person: no journal row says it, so that `undo` stays
    /// about what a person did. The head has its mark from the first write on.
    pub automatic: bool,
    /// The checkpoint that the head was at before the files were read. If it is at
    /// another one now, that can have newer files: `head/moved`, nothing is saved.
    pub from: Option<&'a str>,
    /// Asked under the store lock, before anything is saved: may it still be?
    pub still: &'a dyn Fn() -> Result<(), CheckpointError>,
}

/// Save and freshly tag an explicit workspace head under one store lock.
///
/// This composition retains the ordinary checkpoint acquisition policy and
/// all remaining claim/release barriers. The untagged crash seam runs while
/// the lock is still held; tagging may persist before a final release error.
/// A tag error takes precedence over a release error. Other writers cannot
/// enter between checkpoint publication and the fresh tag read.
///
/// `args.head` must be explicit. The returned receipt, including its `head`,
/// remains the checkpoint's pre-tag snapshot. Registry updates stay outside
/// this operation.
#[doc(hidden)]
pub fn checkpoint_if_changed_and_tag_workspace<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
    workspace: &WorkspaceSave<'_>,
) -> Result<CheckpointReceipt, CheckpointError> {
    let head = args.head.ok_or_else(|| {
        refusal(
            "ws/head-required",
            "a workspace save requires an explicit head",
            JsonObject::new(),
        )
    })?;
    let id = workspace.workspace_id;
    let workspace = Some(workspace);
    checkpoint_if_changed_then(publisher, project_id, root_id, now, args, workspace, || {
        tag_workspace_after_checkpoint(publisher, head, id)
    })
}

fn tag_workspace_after_checkpoint(
    publisher: &Publisher,
    head: &str,
    workspace_id: &str,
) -> Result<(), CheckpointError> {
    crash_point("ws-save:saved-head-untagged");
    // Reads use the held authority, but an already-matching tag does not
    // enter publication's binding check. Validate even that no-write case.
    publisher.rooted().revalidate_binding()?;
    HeadStore::new(publisher).set_workspace(head, workspace_id)?;
    Ok(())
}

fn checkpoint_if_changed_then<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
    workspace: Option<&WorkspaceSave<'_>>,
    after_publication: impl FnOnce() -> Result<(), CheckpointError>,
) -> Result<CheckpointReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    crate::seam::pause_point("save:captured-before-lock");
    crate::lock::with_lock(&root, "checkpoint", |lock| {
        let mut receipt = checkpoint_locked(
            publisher,
            lock,
            project_id,
            root_id,
            now.clone(),
            args,
            true,
            workspace,
            None,
        )?;
        publisher.consolidate_after_save(lock);
        let mut notices = lock_notice_rows(lock);
        notices.append(&mut receipt.notices);
        receipt.notices = notices;
        after_publication()?;
        Ok(receipt)
    })
}

#[cfg(test)]
#[path = "checkpoint/tests.rs"]
mod tests;

/// Whether a save of `lanes` (published already) onto `tip` would record
/// nothing new: the record would have exactly the lanes the tip has. Equal
/// lanes have equal ids, so no list is read for this. Omitted known lanes are
/// dropped by a save, and unknown or newer ones are carried forward.
fn is_unchanged(tip: &CheckpointRecord, lanes: &JsonObject) -> Result<bool, CheckpointError> {
    let Some(stored) = tip.lanes() else {
        return Ok(false);
    };
    let registry = LaneRegistryReader::engine_lanes();
    let next = carry_lanes_forward(Some(stored), lanes, &registry);
    let text = |lanes: &JsonObject| canonicalize(&JsonValue::Object(lanes.clone()));
    Ok(text(&next)? == text(stored)?)
}

/// Identify the save inputs independently of generated timestamps and the
/// implicitly derived parent, which is the newly published tip on a retry.
fn save_request(
    project_id: &str,
    root_id: &str,
    args: &CheckpointArgs<'_>,
    lanes: &JsonObject,
    skip_unchanged: bool,
) -> Result<JsonValue, CheckpointError> {
    use checkpoint_format::{canonical_bytes, sha256_hex};

    let request = JsonValue::Object(JsonObject::from([
        ("project", JsonValue::from(project_id)),
        ("root", JsonValue::from(root_id)),
        (
            "source",
            args.source_tree.map_or(JsonValue::Null, |path| {
                JsonValue::from(sha256_hex(path.as_os_str().as_encoded_bytes()))
            }),
        ),
        ("app", JsonValue::from(args.producer_app)),
        ("version", JsonValue::from(args.producer_version)),
        ("head", args.head.map_or(JsonValue::Null, JsonValue::from)),
        (
            "parent",
            args.parent.map_or(JsonValue::Null, JsonValue::from),
        ),
        (
            "message",
            args.message.map_or(JsonValue::Null, JsonValue::from),
        ),
        ("promote", JsonValue::from(args.promote)),
        ("skip_unchanged", JsonValue::from(skip_unchanged)),
        ("lanes", JsonValue::Object(lanes.clone())),
    ]));
    Ok(JsonValue::from(sha256_hex(&canonical_bytes(&request)?)))
}

#[allow(clippy::too_many_arguments)]
fn checkpoint_locked<F: VerbClock>(
    publisher: &Publisher,
    lock: &crate::lock::StoreLock,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
    skip_unchanged: bool,
    workspace: Option<&WorkspaceSave<'_>>,
    source_reader: Option<&super::CaptureSourceReader<'_>>,
) -> Result<CheckpointReceipt, CheckpointError> {
    let paths = publisher.paths();
    let heads = HeadStore::new(publisher).with_now_epoch_ms(now.clone());
    let heads_reader = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    let records = RecordStoreReader::new(&paths.records_dir);

    // assertHeadName(head ?? (await heads.current()) ?? DEFAULT_HEAD)
    let chosen = match args.head {
        Some(explicit) => explicit.to_string(),
        None => match heads.current()? {
            Some(current) => current,
            None => DEFAULT_HEAD_NAME.to_string(),
        },
    };
    // The name gate runs here even though every head-store entry re-gates:
    // an invalid name refuses before ANY read or write.
    let intent = journal_intent::path(&chosen)?;
    // Old undo/redo can rewind an automatic save (H219). Guard the write
    // even for callers outside the CLI, before publishing any lanes.
    if workspace.is_some_and(|w| w.automatic) {
        publisher.require_protection()?;
    }
    let journal = CommandJournal::with_publisher(publisher, lock, now.clone())?;

    let head_exists = heads.exists(&chosen)?;
    let head_before: Option<JsonObject> = if head_exists {
        let value = heads_reader.read(&chosen).map_err(flatten)?;
        Some(value.as_object().cloned().ok_or_else(|| {
            refusal(
                "head/bad-shape",
                "a head file must be a JSON object",
                JsonObject::new(),
            )
        })?)
    } else {
        None
    };

    // The tip is this save's parent, unless the caller names one. A parent
    // that cannot be read refuses here, before anything is written; for the
    // tip, with the commands that save the files.
    let tip = head_before
        .as_ref()
        .and_then(|head| head.get("checkpoint_id"))
        .and_then(JsonValue::as_str);
    workspace.map_or(Ok(()), |workspace| (workspace.still)())?;
    if workspace.is_some_and(|workspace| workspace.from != tip) {
        return Err(refusal(
            "head/moved",
            format!(
                "head {chosen} got another save while the files for this one were read, so \
                 nothing was saved: run it again"
            ),
            JsonObject::from([("name", JsonValue::from(chosen.as_str()))]),
        ));
    }
    let automatic_of = workspace.filter(|w| w.automatic).map(|w| w.workspace_id);
    let parent = match args.parent.or(tip) {
        Some(id) => {
            let read = records.read(&checkpoint_format::RecordId::new(id)?);
            Some(read.map_err(|error| match args.parent {
                Some(_) => flatten(error),
                None => super::unreadable_tip(&heads_reader, &records, &chosen, error),
            })?)
        }
        None => None,
    };

    // The lanes first, and then "unchanged" by their ids: so a save repairs
    // what the store has damaged of this very list, also when it is unchanged.
    let published = publish_lanes(publisher, &args.lanes, args.source_tree, source_reader)?;
    let request = save_request(
        project_id,
        root_id,
        args,
        &published.entries,
        skip_unchanged,
    )?;
    let mut notices = Vec::new();
    if let Some(head) = &head_before {
        // A pending intent is completed before ANY save onto this head,
        // whether forced, unchanged-only, with an explicit parent or with
        // changed files; otherwise its journal row would be overwritten.
        let pending = publisher.rooted().metadata(&intent)?.is_some();
        let may_skip = skip_unchanged && args.parent.is_none();
        if let Some(tip) = tip.filter(|_| pending || may_skip) {
            let id = checkpoint_format::RecordId::new(tip)?;
            let record = records.read(&id).map_err(flatten)?;
            let identical = is_unchanged(&record, &published.entries)?.then_some(record);
            let skip = may_skip && identical.is_some();
            if pending || skip {
                // The interrupted head publication may still need its directory barrier.
                #[cfg(unix)]
                publisher.rooted().sync_directory("heads")?;
                if let Some(recovery) = journal_intent::recover(
                    publisher, &intent, &journal, &heads, &chosen, head, skip,
                )? {
                    notices = recovery.notices;
                    if let Some(record) =
                        identical.filter(|_| skip || recovery.request.as_ref() == Some(&request))
                    {
                        let mut head = head.clone();
                        head.set("name", JsonValue::from(chosen.as_str()));
                        return Ok(CheckpointReceipt {
                            record,
                            head,
                            rescue_head: None,
                            displaced_tip: None,
                            notices,
                            unchanged: true,
                        });
                    }
                }
            }
        }
    }

    // SAVING ON A REWOUND HEAD IS AN OVERWRITE: same act
    // as the explicit verb, so the same rescue name from the same rules.
    let displaced = match &head_before {
        Some(before) => displaced_tip(&chosen, before, &records, &heads_reader)?,
        None => None,
    };
    let rescue = match &displaced {
        Some(_) => Some(rescue_head_name(&heads, &chosen, now.clone())?),
        None => None,
    };

    // The snapshot must carry BOTH effects — rescue mint AND move — or undo
    // restores half of them.
    let mut snapshot_names: Vec<&str> = vec![&chosen];
    let rescue_slot = rescue.as_deref();
    if let Some(rescue_name) = rescue_slot {
        snapshot_names.push(rescue_name);
    }
    let before = head_state(&heads_reader, &snapshot_names)?;

    // The record, through the hardened prefix (identical seams).
    let save = mint_save(
        publisher,
        parent.as_ref(),
        published,
        MintArgs {
            project_id,
            root_id,
            producer_app: args.producer_app,
            producer_version: args.producer_version,
            ts: args.ts,
            parents: args.parent.or(tip).iter().map(|p| p.to_string()).collect(),
            timeline_id: None,
            message: args.message,
            lanes: JsonObject::new(),
        },
    )?;
    let record = save.record;
    let record_id = record.id().as_str().to_string();

    // Mint the rescue BEFORE the head moves: a crash in
    // the window between them leaves the displaced line NAMED and the save
    // simply not taken — the safe direction.
    if save.republished > 0 {
        let mut notice = JsonObject::new();
        notice.set("level", JsonValue::from("notice"));
        notice.set("code", JsonValue::from("save/objects-republished"));
        notice.set(
            "message",
            JsonValue::from(format!(
                "{} object(s) this save relied on were collected while it ran; they were read \
                 again from the tree, checked against their hashes and stored again",
                save.republished
            )),
        );
        notices.push(notice);
    }
    if let (Some(displaced_id), Some(rescue_name)) = (&displaced, &rescue) {
        // Counted as far as it can be read; the tip itself is always one.
        let (losing, _) = records
            .traverse_to_damage(displaced_id, Some(REWIND_CONFIRM_LIMIT))
            .map_err(flatten)?;
        heads.create(
            rescue_name,
            displaced_id,
            &CreateOptions {
                promoted: false,
                forked_from: Some(&chosen),
                rescue: true,
            },
        )?;
        crash_point("rewound-save:rescue-created-head-unmoved");

        let preserved = losing.entries.len().max(1);
        let plural = if preserved == 1 { "" } else { "s" };
        let serial = record.short_serial().unwrap_or_default();
        let mut notice = JsonObject::new();
        notice.set("level", JsonValue::from("loud"));
        notice.set("code", JsonValue::from("head/rewound-save-overwrites"));
        notice.set(
            "message",
            JsonValue::from(format!(
                "Saving on a rewound {} is an OVERWRITE: the displaced line's {} checkpoint{} \
                 stay reachable via fork \"{}\", kept until you delete that head. {} now points \
                 at {}. Fork the earlier checkpoint first if you meant to keep both lines.",
                chosen, preserved, plural, rescue_name, chosen, serial
            )),
        );
        notices.push(notice);
    }

    let mut entry = JsonObject::from([
        ("kind", JsonValue::from("command")),
        ("command", JsonValue::from("checkpoint")),
        (
            "summary",
            JsonValue::from(format!(
                "checkpoint {} on \"{}\"",
                record.short_serial().unwrap_or_default(),
                chosen,
            )),
        ),
        ("inverse", JsonValue::Object(before)),
    ]);
    let head_json = heads.publish_checkpoint(
        &chosen,
        &record_id,
        head_before.as_ref(),
        args.promote,
        automatic_of,
        |head| {
            if automatic_of.is_some() {
                return Ok(());
            }
            let mut forward = head_state(&heads_reader, &snapshot_names)?;
            let mut named = forward
                .get("heads")
                .and_then(JsonValue::as_object)
                .cloned()
                .expect("head_state builds a heads object");
            named.set(&chosen, JsonValue::Object(head.clone()));
            forward.set("heads", JsonValue::Object(named));
            if heads.current()?.is_none() {
                forward.set("current", JsonValue::from(chosen.as_str()));
            }
            entry.set("forward", JsonValue::Object(forward));
            journal_intent::stage(publisher.rooted(), &intent, &journal, &entry, &request)
        },
    )?;
    if heads.current()?.is_none() {
        crash_point("save:head-moved-current-unwritten");
        heads.set_current(&chosen)?;
    }

    crash_point("save:head-moved-journal-unwritten");

    entry.set(
        "forward",
        JsonValue::Object(head_state(&heads_reader, &snapshot_names)?),
    );
    let damage = if automatic_of.is_some() {
        // One that is still there could not be finished, and is overtaken now.
        let _ = publisher.rooted().remove_entry(&intent);
        None
    } else {
        journal_intent::finish(
            publisher.rooted(),
            &intent,
            &journal,
            &entry,
            &chosen,
            &record_id,
        )?
    };
    if let Some(damage) = damage {
        // A pending save finished above may have said it already.
        notices.retain(|notice| notice.get("code") != damage.get("code"));
        notices.push(damage);
    }

    Ok(CheckpointReceipt {
        record,
        head: head_json,
        rescue_head: rescue,
        displaced_tip: displaced,
        notices,
        unchanged: false,
    })
}

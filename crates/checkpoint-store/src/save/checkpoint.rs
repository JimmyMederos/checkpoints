use checkpoint_format::records::CheckpointRecord;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_history::records::RecordStoreReader;

use super::prefix::{save_prefix_locked, SaveArgs};
use crate::publish::Publisher;
use crate::record::flatten;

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
            project_id,
            root_id,
            now.clone(),
            args,
            false,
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
    checkpoint_if_changed_then(publisher, project_id, root_id, now, args, || Ok(()))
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
            project_id,
            root_id,
            now.clone(),
            args,
            skip_unchanged,
            None,
        )?;
        publisher.consolidate_after_save(lock);
        let mut notices = lock_notice_rows(lock);
        notices.append(&mut receipt.notices);
        receipt.notices = notices;
        Ok(receipt)
    })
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
    workspace_id: &str,
) -> Result<CheckpointReceipt, CheckpointError> {
    let head = args.head.ok_or_else(|| {
        refusal(
            "ws/head-required",
            "a workspace save requires an explicit head",
            JsonObject::new(),
        )
    })?;
    checkpoint_if_changed_then(publisher, project_id, root_id, now, args, || {
        tag_workspace_after_checkpoint(publisher, head, workspace_id)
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
    after_publication: impl FnOnce() -> Result<(), CheckpointError>,
) -> Result<CheckpointReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    crate::seam::pause_point("save:captured-before-lock");
    crate::lock::with_lock(&root, "checkpoint", |lock| {
        let mut receipt = checkpoint_locked(
            publisher,
            project_id,
            root_id,
            now.clone(),
            args,
            true,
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

/// The tip's record when saving `lanes` onto it would record nothing new:
/// every given lane is already on the tip under the codec this engine writes,
/// and its manifest payload is byte-identical to the new one apart from
/// `captured_at` (the capture time, which differs on every save by
/// construction). The resulting lane membership must also match: omitted
/// known lanes are dropped by normal publication, while unknown/newer lanes
/// carry forward. Anything unreadable or different answers `None`.
fn identical_tip(
    publisher: &Publisher,
    records: &RecordStoreReader,
    tip: &str,
    lanes: &[(String, JsonValue)],
) -> Result<Option<CheckpointRecord>, CheckpointError> {
    let id = checkpoint_format::RecordId::new(tip)?;
    let record = records.read(&id).map_err(flatten)?;
    let Some(stored) = record.lanes() else {
        return Ok(None);
    };
    let registry = checkpoint_history::lanes::LaneRegistryReader::engine_lanes();
    let blobs = publisher.blob_reader()?;
    let mut captured = JsonObject::new();
    for (name, payload) in lanes {
        let Ok(lane) = registry.get(name) else {
            return Ok(None);
        };
        let Some(entry) = stored.get(name).and_then(JsonValue::as_object) else {
            return Ok(None);
        };
        if entry.get("codec_version").and_then(JsonValue::as_int) != Some(lane.codec_version) {
            return Ok(None);
        }
        let Some(hash) = entry.get("manifest_hash").and_then(JsonValue::as_str) else {
            return Ok(None);
        };
        let Ok(hash) = checkpoint_format::ContentHash::new(hash.to_string()) else {
            return Ok(None);
        };
        let Ok(bytes) = blobs.read_bytes(&hash) else {
            return Ok(None);
        };
        let Ok(manifest) = checkpoint_format::parse_json_bytes(&bytes) else {
            return Ok(None);
        };
        let Some(theirs) = manifest
            .as_object()
            .and_then(|manifest| manifest.get("payload"))
        else {
            return Ok(None);
        };
        if comparable(theirs)? != comparable(payload)? {
            return Ok(None);
        }
        captured.set(name, JsonValue::Object(entry.clone()));
    }
    // Every supplied entry above is exactly one of the stored entries. The
    // shared publication rule can only drop omitted known lanes; comparing
    // cardinality therefore checks the full prospective membership without
    // making a second, divergent copy of the carry-forward predicate.
    if super::prefix::carry_lanes_forward(Some(stored), &captured, &registry).len() != stored.len()
    {
        return Ok(None);
    }
    Ok(Some(record))
}

/// Canonical bytes of a lane payload without its `captured_at`.
fn comparable(payload: &JsonValue) -> Result<Vec<u8>, CheckpointError> {
    match payload.as_object() {
        Some(object) if object.get("captured_at").is_some() => {
            let mut trimmed = JsonObject::new();
            for (key, value) in object.iter() {
                if key != "captured_at" {
                    trimmed.set(key, value.clone());
                }
            }
            checkpoint_format::canonical_bytes(&JsonValue::Object(trimmed))
        }
        _ => checkpoint_format::canonical_bytes(payload),
    }
}

/// Identify the save inputs independently of generated timestamps and the
/// implicitly derived parent, which is the newly published tip on a retry.
fn save_request(
    project_id: &str,
    root_id: &str,
    args: &CheckpointArgs<'_>,
    skip_unchanged: bool,
) -> Result<JsonValue, CheckpointError> {
    use checkpoint_format::{canonical_bytes, sha256_hex};

    let lanes = args
        .lanes
        .iter()
        .map(|(name, value)| {
            Ok(JsonValue::Array(vec![
                JsonValue::from(name.as_str()),
                JsonValue::from(sha256_hex(&comparable(value)?)),
            ]))
        })
        .collect::<Result<Vec<_>, CheckpointError>>()?;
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
        ("lanes", JsonValue::Array(lanes)),
    ]));
    Ok(JsonValue::from(sha256_hex(&canonical_bytes(&request)?)))
}

fn checkpoint_locked<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
    skip_unchanged: bool,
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
    let journal = CommandJournal::with_publisher(publisher, now.clone())?;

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

    // The tip is this save's parent. One that cannot be read refuses here,
    // before anything is written, with the commands that save the files.
    if let (Some(head), None) = (&head_before, args.parent) {
        if let Some(tip) = head.get("checkpoint_id").and_then(JsonValue::as_str) {
            let id = checkpoint_format::RecordId::new(tip)?;
            if let Err(error) = records.read(&id) {
                return Err(super::unreadable_tip(
                    &heads_reader,
                    &records,
                    &chosen,
                    error,
                ));
            }
        }
    }

    let request = save_request(project_id, root_id, args, skip_unchanged)?;
    let mut notices = Vec::new();
    if let Some(head) = &head_before {
        // A pending intent is completed before ANY save onto this head,
        // whether forced, unchanged-only, with an explicit parent or with
        // changed files; otherwise its journal row would be overwritten.
        let pending = publisher.rooted().metadata(&intent)?.is_some();
        let may_skip = skip_unchanged && args.parent.is_none();
        let tip = head.get("checkpoint_id").and_then(JsonValue::as_str);
        if let Some(tip) = tip.filter(|_| pending || may_skip) {
            let identical = identical_tip(publisher, &records, tip, &args.lanes)?;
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

    // Parent: explicit argument wins, else the existing head's tip, else a
    // root save.
    let parent_id: Option<String> = match args.parent {
        Some(parent) => Some(parent.to_string()),
        None => head_before
            .as_ref()
            .and_then(|head| head.get("checkpoint_id"))
            .and_then(JsonValue::as_str)
            .map(str::to_string),
    };

    // Manifests → record through the hardened prefix (identical seams).
    let save = save_prefix_locked(
        publisher,
        project_id,
        root_id,
        &SaveArgs {
            lanes: args.lanes.clone(),
            producer_app: args.producer_app,
            producer_version: args.producer_version,
            ts: args.ts,
            parent: parent_id.as_deref(),
            source_tree: args.source_tree,
            message: args.message,
        },
        source_reader,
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
        |head| {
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
    let damage = journal_intent::finish(
        publisher.rooted(),
        &intent,
        &journal,
        &entry,
        &chosen,
        &record_id,
    )?;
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

use checkpoint_format::records::CheckpointRecord;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::lanes::LaneRegistryReader;
use checkpoint_history::records::RecordStoreReader;

// `crash_point` delegates to the exhaustive shared seam authority.

use crate::manifest::{write_manifest, LaneSpec};
use crate::publish::Publisher;
use crate::record::{flatten, MintArgs, RecordWriter};
use crate::verbs::crash_point;

/// Everything `checkpoint({lanes, ts, parent})` carries in the save prefix.
/// `parent` is an explicit id: head lookup belongs to the caller, so the
/// caller names the parent directly (None = root save).
pub struct SaveArgs<'a> {
    pub lanes: Vec<(String, JsonValue)>,
    pub producer_app: &'a str,
    pub producer_version: &'a str,
    pub ts: &'a str,
    pub parent: Option<&'a str>,
    /// The directory the `files` lane was captured from. When set, the save
    /// re-checks under the lock that every object that lane names is still
    /// in the store and republishes any that vanished from this tree (see
    /// `Publisher::ensure_referenced_objects`). Every caller that captured a
    /// tree before taking the lock must pass it.
    pub source_tree: Option<&'a std::path::Path>,
    /// An optional note stored on the record.
    pub message: Option<&'a str>,
}

impl<'a> SaveArgs<'a> {
    /// A root save of `lanes` at `ts` by the default producer.
    pub fn new(lanes: Vec<(String, JsonValue)>, ts: &'a str) -> Self {
        SaveArgs {
            lanes,
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
            source_tree: None,
            message: None,
        }
    }
}

/// The save-prefix receipt: `{record, entries}`.
#[derive(Debug, Clone)]
pub struct SaveReceipt {
    /// The minted record as stored (verified decode of the written bytes).
    pub record: CheckpointRecord,
    /// Whether THIS call wrote the record (`false` = identical content was
    /// already stored; the existing read came back).
    pub created: bool,
    /// Objects the lock-time recheck found missing and republished from the
    /// source tree (almost always 0).
    pub republished: usize,
    /// Lane name → `{codec_version, manifest_hash}`, insertion order.
    pub entries: JsonObject,
}

/// Publish lane manifests then mint the record (
/// minus everything past the record write).
///
/// THE SAVE IS A WRITE: it runs under the real cross-platform store lock
/// ([`crate::lock`]).
/// The lock wraps the whole prefix and releases through inner
/// refusals.
pub fn save_prefix(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    args: &SaveArgs<'_>,
) -> Result<SaveReceipt, CheckpointError> {
    crate::lock::with_lock(publisher.paths().root.as_path(), "checkpoint", |lock| {
        let receipt = save_prefix_locked(publisher, project_id, root_id, args, None)?;
        // Housekeeping once the record is published, under the same lock.
        publisher.consolidate_after_save(lock);
        Ok(receipt)
    })
}

/// [`save_prefix`] onto a head a tool keeps for itself, under ONE store
/// lock: the record is minted as the child of `head`'s tip (a root save when
/// the head does not exist), then `head` is created or moved onto it. No
/// journal row is written and the current head is never set or changed, so
/// `undo`, `log` of the current head and the next `ckpt save` never see it.
/// `args.parent` must be `None` (the head's tip is the parent). `then` runs
/// last, still under the lock, with the new record's id (a caller that must
/// record something of its own in the same turn; its error is returned, the
/// record and head stay). For `ws new`'s `git-imports` head.
pub fn save_onto_internal_head(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    args: &SaveArgs<'_>,
    head: &str,
    reason: &str,
    then: &mut dyn FnMut(&str) -> Result<(), CheckpointError>,
) -> Result<SaveReceipt, CheckpointError> {
    use crate::heads::{CreateOptions, HeadStore, MoveOptions};
    if args.parent.is_some() {
        return Err(checkpoint_format::error::refusal(
            "save/parent-not-allowed",
            "a save onto an internal head takes its parent from the head",
            JsonObject::new(),
        ));
    }
    checkpoint_format::heads::head_filename(head)?;
    crate::lock::with_lock(publisher.paths().root.as_path(), "checkpoint", |lock| {
        let heads = HeadStore::new(publisher);
        let tip = if heads.exists(head)? {
            let reader = checkpoint_history::heads::HeadStoreReader::new(
                &publisher.paths().heads_dir,
                &publisher.paths().current_file,
            );
            reader
                .read(head)
                .map_err(flatten)?
                .as_object()
                .and_then(|h| h.get("checkpoint_id"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        } else {
            None
        };
        let receipt = save_prefix_locked(
            publisher,
            project_id,
            root_id,
            &SaveArgs {
                lanes: args.lanes.clone(),
                producer_app: args.producer_app,
                producer_version: args.producer_version,
                ts: args.ts,
                parent: tip.as_deref(),
                source_tree: args.source_tree,
                message: args.message,
            },
            None,
        )?;
        let id = receipt.record.id().to_string();
        if tip.is_some() {
            heads.move_head(head, &id, &MoveOptions { reason })?;
        } else {
            heads.create(
                head,
                &id,
                &CreateOptions {
                    promoted: false,
                    forked_from: None,
                    rescue: false,
                },
            )?;
        }
        publisher.consolidate_after_save(lock);
        then(&id)?;
        Ok(receipt)
    })
}

pub(super) fn save_prefix_locked(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    args: &SaveArgs<'_>,
    source_reader: Option<&super::CaptureSourceReader<'_>>,
) -> Result<SaveReceipt, CheckpointError> {
    let registry = LaneRegistryReader::engine_lanes();
    let reader = RecordStoreReader::new(&publisher.paths().records_dir);

    // The parent record is read BEFORE anything is published:
    // a bad parent refuses before the first manifest lands.
    let parent_record = match args.parent {
        Some(parent) => {
            let parent_id = RecordId::new(parent)?;
            Some(reader.read(&parent_id).map_err(flatten)?)
        }
        None => None,
    };

    // Capture and its dedup decisions ran before the lock; a collection can
    // have swept an object they relied on. Check, and repair from the tree,
    // BEFORE anything below names it.
    let mut republished = 0;
    for (name, payload) in &args.lanes {
        if name != "files" {
            continue;
        }
        if let Some(read_source) = source_reader {
            republished += publisher.ensure_referenced_objects_from(payload, read_source)?;
        } else if let Some(tree) = args.source_tree {
            republished += publisher.ensure_referenced_objects(payload, tree)?;
        }
    }

    let mut captured = JsonObject::new();
    for (name, payload) in &args.lanes {
        // writeManifest resolves the lane through the registry: an unknown
        // name refuses `lane/unknown`, and the codec version is the
        // REGISTERED one — callers never supply it.
        let lane = registry.get(name).map_err(flatten)?;
        let spec = LaneSpec {
            name: lane.name.to_string(),
            codec_version: lane.codec_version,
        };
        let publication = write_manifest(publisher, &spec, payload)?;
        captured.set(name, JsonValue::Object(publication.entry));
    }

    crash_point("save:manifests-written-record-unwritten");

    // carryLanesForward: unknown or newer-codec parent
    // lanes ride along verbatim; captured entries overlay them.
    let lanes = carry_lanes_forward(
        parent_record.as_ref().and_then(|record| record.lanes()),
        &captured,
        &registry,
    );

    let writer = RecordWriter::new(publisher);
    let minted = writer.mint(&MintArgs {
        project_id,
        root_id,
        producer_app: args.producer_app,
        producer_version: args.producer_version,
        ts: args.ts,
        parents: args.parent.iter().map(|p| p.to_string()).collect(),
        timeline_id: None,
        message: args.message,
        lanes,
    })?;

    crash_point("save:record-written-head-unmoved");

    Ok(SaveReceipt {
        record: minted.record,
        created: minted.created,
        republished,
        entries: captured,
    })
}

/// Parent lane carry-forward. A parent lane entry is
/// preserved iff this engine does not know the lane OR its codec_version is
/// newer than the registered one. Comparison is the Int-only fast path of
/// the ECMAScript `>` (entries written by engines always carry integer versions; a
/// non-integer version compares false there and is not preserved here).
pub(super) fn carry_lanes_forward(
    parent_lanes: Option<&JsonObject>,
    captured: &JsonObject,
    registry: &LaneRegistryReader,
) -> JsonObject {
    let mut carried = JsonObject::new();
    if let Some(parent_lanes) = parent_lanes {
        for (name, entry) in parent_lanes.iter() {
            let speaks = registry.get(name).ok().map(|lane| lane.codec_version);
            let preserve = match speaks {
                None => true, // unknown lane: preserved untouched
                Some(speaks) => {
                    // entry.codec_version > registry.get(name).codec_version
                    matches!(
                        entry
                            .as_object()
                            .and_then(|entry| entry.get("codec_version"))
                            .and_then(JsonValue::as_int),
                        Some(wrote) if wrote > speaks
                    )
                }
            };
            if preserve {
                carried.set(name, entry.clone());
            }
        }
    }
    for (name, entry) in captured.iter() {
        carried.set(name, entry.clone());
    }
    carried
}

#[cfg(test)]
#[path = "prefix/tests.rs"]
mod tests;

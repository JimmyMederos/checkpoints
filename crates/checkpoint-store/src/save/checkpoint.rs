use checkpoint_format::records::CheckpointRecord;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_history::records::RecordStoreReader;

use super::prefix::{save_prefix_locked, SaveArgs};
use crate::publish::Publisher;
use crate::record::flatten;

use checkpoint_format::error::refusal;
use checkpoint_history::heads::HeadStoreReader;

use crate::heads::{CreateOptions, HeadStore, MoveOptions, DEFAULT_HEAD_NAME};
use crate::journal::CommandJournal;
use crate::verbs::{
    append_command, crash_point, displaced_tip, head_state, lock_notice_rows, rescue_head_name,
    VerbClock, REWIND_CONFIRM_LIMIT,
};

/// Arguments of [`checkpoint`] — the destructured JS
/// `checkpoint({lanes, head, parent, promote, ts})`.
pub struct CheckpointArgs<'a> {
    pub lanes: Vec<(String, JsonValue)>,
    pub producer_app: &'a str,
    pub producer_version: &'a str,
    pub ts: &'a str,
    /// Explicit parent id; `None` derives from the head's current tip (the
    /// JS distinguishes `undefined` from `null`; this port treats `None` as
    /// `undefined` — divergence noted in the module doc).
    pub parent: Option<&'a str>,
    /// Target head name; `None` = current head or the default `"main"`.
    pub head: Option<&'a str>,
    pub promote: bool,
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
        }
    }
}

/// The full-checkpoint receipt — exactly the JS return shape (:240):
/// `{record, head, rescue_head, displaced_tip, notices}`. Notices carry the
/// held-lock rows plus the loud rewound-save notice when one fired (the JS
/// `captureProvenance` reuse notices are unwired in this slice).
#[derive(Debug, Clone)]
pub struct CheckpointReceipt {
    pub record: CheckpointRecord,
    pub head: JsonObject,
    pub rescue_head: Option<String>,
    pub displaced_tip: Option<String>,
    pub notices: Vec<JsonObject>,
}

/// The FULL `checkpoint` verb (`store.mjs:162-242`) under the real store
/// lock (`command: "checkpoint"`).
///
/// Order is the safety property and is pinned:
/// 1. resolve + name-gate the target head; read its prior state;
/// 2. detect a displaced tip (`displaced_tip`) and mint the rescue NAME;
/// 3. snapshot BOTH heads BEFORE anything moves;
/// 4. manifests → record (the hardened prefix above, same seams);
/// 5. create the rescue HEAD at the displaced tip — before the move;
/// 6. create-or-move the head, optional promotion, setCurrent fallback;
/// 7. seam, then the journal command row carrying both snapshots.
pub fn checkpoint<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
) -> Result<CheckpointReceipt, CheckpointError> {
    let root = publisher.paths().root.clone();
    crate::lock::with_lock(&root, "checkpoint", |lock| {
        // Lock notices lead the receipt's notice list, exactly like the JS
        // `[...lock.notices, ...reuseNotices, ...displacedNotices]`.
        let mut receipt = checkpoint_locked(publisher, project_id, root_id, now.clone(), args)?;
        let mut notices = lock_notice_rows(lock);
        notices.append(&mut receipt.notices);
        receipt.notices = notices;
        Ok(receipt)
    })
}

fn checkpoint_locked<F: VerbClock>(
    publisher: &Publisher,
    project_id: &str,
    root_id: &str,
    now: F,
    args: &CheckpointArgs<'_>,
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
    // an invalid name refuses before ANY read or write (store.mjs:163).
    checkpoint_format::heads::head_filename(&chosen)?;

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

    // SAVING ON A REWOUND HEAD IS AN OVERWRITE (Jimmy, ratified): same act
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
    // restores half of them (store.mjs:173-176).
    let mut snapshot_names: Vec<&str> = vec![&chosen];
    let rescue_slot = rescue.as_deref();
    if let Some(rescue_name) = rescue_slot {
        snapshot_names.push(rescue_name);
    }
    let before = head_state(&heads_reader, &snapshot_names)?;

    // Parent: explicit argument wins, else the existing head's tip, else a
    // root save (store.mjs:177).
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
        },
    )?;
    let record = save.record;
    let record_id = record.id().as_str().to_string();

    // Mint the rescue BEFORE the head moves (store.mjs:203-221): a crash in
    // the window between them leaves the displaced line NAMED and the save
    // simply not taken — the safe direction.
    let mut notices = Vec::new();
    if let (Some(displaced_id), Some(rescue_name)) = (&displaced, &rescue) {
        let losing = records
            .traverse(displaced_id, Some(REWIND_CONFIRM_LIMIT))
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

        let preserved = losing.entries.len();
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

    // Head create-or-move, optional promotion, current-head fallback.
    let head_json = if head_exists {
        heads.move_head(
            &chosen,
            &record_id,
            &MoveOptions {
                reason: "checkpoint",
            },
        )?
    } else {
        heads.create(&chosen, &record_id, &CreateOptions::default())?
    };
    if args.promote {
        heads.set_promoted(&chosen, true)?;
    }
    if heads.current()?.is_none() {
        heads.set_current(&chosen)?;
    }

    crash_point("save:head-moved-journal-unwritten");

    let forward = head_state(&heads_reader, &snapshot_names)?;
    let summary = format!(
        "checkpoint {} on \"{}\"",
        record.short_serial().unwrap_or_default(),
        chosen
    );
    append_command(
        &CommandJournal::new(&paths.root).with_now_epoch_ms(now),
        "checkpoint",
        summary,
        before,
        forward,
    )?;

    Ok(CheckpointReceipt {
        record,
        head: head_json,
        rescue_head: rescue,
        displaced_tip: displaced,
        notices,
    })
}
